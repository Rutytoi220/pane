//! pane-host — the headless remote agent.
//!
//! Launched by the client as `ssh -T user@host pane-host` (or locally via
//! `pane --demo`). It speaks the pane binary protocol over stdin/stdout:
//!
//! * **stdout is sacred**: only binary `HostMsg` frames are ever written to it.
//! * every diagnostic goes to **stderr** via the [`log!`] macro.
//!
//! There is no daemon: the process lives exactly as long as the SSH session.

/// Log to stderr. Never use `println!` in this crate: stdout carries frames.
macro_rules! log {
    ($($arg:tt)*) => {
        eprintln!("[pane-host] {}", format_args!($($arg)*))
    };
}

mod files;
mod gui_bridge;
mod outbox;
mod processes;
mod services;
mod sysinfo;
mod telemetry;
mod terminal;
mod wayland_bridge;

use std::io::{self, BufReader};

use pane_proto::msg::{CAP_ALL, negotiate_caps};
use pane_proto::{ClientMsg, FrameError, HostMsg, PROTOCOL_VERSION, read_frame};

use crate::outbox::Outbox;
use crate::terminal::TerminalManager;

fn main() {
    let mut max_width: u16 = 1280;
    let mut max_height: u16 = 720;
    let mut keep_border_anim = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--version" | "-V" => {
                eprintln!("pane-host {} (protocol v{PROTOCOL_VERSION})", env!("CARGO_PKG_VERSION"));
                return;
            }
            "--help" | "-h" => {
                eprintln!(
                    "pane-host {}\n\nHeadless pane agent. Speaks the pane binary protocol on stdin/stdout.\n\
                     Options:\n  --max-width <PX>    Max Live Desktop stream width (default: 1280)\n  \
                     --max-height <PX>   Max Live Desktop stream height (default: 720)\n  \
                     --keep-border-anim  Keep Hyprland's `borderangle` animation while attached\n\
                     \x20                     (default: paused to cut idle bandwidth)",
                    env!("CARGO_PKG_VERSION")
                );
                return;
            }
            "--max-width" => {
                if let Some(v) = args.next().and_then(|s| s.parse::<u16>().ok()) {
                    max_width = v.max(160);
                }
            }
            "--max-height" => {
                if let Some(v) = args.next().and_then(|s| s.parse::<u16>().ok()) {
                    max_height = v.max(120);
                }
            }
            "--keep-border-anim" => keep_border_anim = true,
            other => log!("ignoring unknown argument {other:?}"),
        }
    }

    log!("starting (pid {}, protocol v{PROTOCOL_VERSION})", std::process::id());

    // Pause Hyprland's chronic `borderangle` gradient for this session; the
    // guard restores the exact saved rule when the session exits or disconnects.
    let _border_angle_guard = if keep_border_anim {
        wayland_bridge::BorderAngleGuard::inactive()
    } else {
        wayland_bridge::pause_borderangle_animation()
    };

    let outbox = Outbox::spawn(io::stdout());
    outbox.send(HostMsg::Hello {
        proto_version: PROTOCOL_VERSION,
        caps: CAP_ALL,
        host_version: env!("CARGO_PKG_VERSION").to_owned(),
    });
    let terminals = TerminalManager::spawn(outbox.clone());
    let frame_ack = wayland_bridge::new_frame_ack();
    let gui = gui_bridge::GuiBridge::spawn(outbox.clone(), max_width, max_height, frame_ack.clone());
    let mut proc_mon = processes::ProcessMonitor::new();
    let mut telemetry_started = false;

    let mut stdin = BufReader::with_capacity(64 * 1024, io::stdin().lock());
    loop {
        let msg = match read_frame::<_, ClientMsg>(&mut stdin) {
            Ok(Some((msg, _))) => msg,
            Ok(None) => {
                log!("stdin closed, shutting down");
                break;
            }
            Err(FrameError::Io(e)) => {
                log!("stdin error: {e}");
                break;
            }
            Err(FrameError::Truncated) => {
                log!("stdin closed mid-frame, shutting down");
                break;
            }
            Err(FrameError::TooLarge(n)) => {
                log!("fatal: incoming frame claims {n} bytes; stream is corrupt");
                break;
            }
            Err(e) => {
                // The frame was fully consumed; skip it and keep the session alive.
                log!("dropping undecodable client frame: {e}");
                continue;
            }
        };

        match msg {
            ClientMsg::Hello { proto_version, caps, client_version } => {
                let effective = negotiate_caps(caps);
                wayland_bridge::set_effective_caps(effective);
                log!(
                    "handshake: client v{client_version}, proto v{proto_version}, caps {caps:#x} \
                     (effective {effective:#x}); host v{} proto v{PROTOCOL_VERSION}",
                    env!("CARGO_PKG_VERSION")
                );
                let info = sysinfo::collect();
                log!("host: {} ({}), {} cores", info.hostname, info.os_info, info.cpu_cores);
                outbox.send(HostMsg::Welcome {
                    protocol_version: u32::from(PROTOCOL_VERSION),
                    hostname: info.hostname,
                    os_info: info.os_info,
                    cpu_cores: info.cpu_cores,
                    total_mem_mb: info.total_mem_mb,
                    home_dir: files::home_dir().to_string_lossy().into_owned(),
                });
                if !telemetry_started {
                    telemetry::spawn(outbox.clone());
                    telemetry_started = true;
                }
            }
            ClientMsg::Ping { timestamp_micros } => outbox.send(HostMsg::Pong { timestamp_micros }),
            ClientMsg::OpenTerminal { term_id, cols, rows } => terminals.open(term_id, cols, rows),
            ClientMsg::TermInput { term_id, data } => terminals.input(term_id, &data),
            ClientMsg::TermResize { term_id, cols, rows } => terminals.resize(term_id, cols, rows),
            ClientMsg::TermScroll { term_id, delta } => terminals.scroll(term_id, delta),
            ClientMsg::CloseTerminal { term_id } => terminals.close(term_id),
            ClientMsg::ListDir { req_id, path } => {
                let reply = match files::list_dir(&path) {
                    Ok((path, entries)) => HostMsg::DirListing { req_id, path, entries },
                    Err(message) => HostMsg::Error { req_id: Some(req_id), message },
                };
                outbox.send(reply);
            }
            ClientMsg::DownloadFile { req_id, path } => files::spawn_download(req_id, path, outbox.clone()),
            ClientMsg::ReadTextFile { req_id, path } => {
                let reply = match files::read_text_file(&path) {
                    Ok((path, content, truncated)) => HostMsg::TextFileContent { req_id, path, content, truncated },
                    Err(message) => HostMsg::Error { req_id: Some(req_id), message },
                };
                outbox.send(reply);
            }
            ClientMsg::WriteTextFile { req_id, path, content } => {
                let reply = match files::write_text_file(&path, &content) {
                    Ok(saved_path) => HostMsg::WriteFileResult { req_id, path: saved_path, ok: true, error: None },
                    Err(err) => HostMsg::WriteFileResult { req_id, path, ok: false, error: Some(err) },
                };
                outbox.send(reply);
            }
            ClientMsg::ListProcesses { req_id } => {
                let processes = proc_mon.snapshot();
                outbox.send(HostMsg::ProcessList { req_id, processes });
            }
            ClientMsg::KillProcess { req_id, pid, signal } => match processes::kill_process(pid, signal) {
                Ok(()) => {
                    let processes = proc_mon.snapshot();
                    outbox.send(HostMsg::ProcessList { req_id, processes });
                }
                Err(message) => outbox.send(HostMsg::Error { req_id: Some(req_id), message }),
            },
            ClientMsg::ListServices { req_id } => services::spawn_list(req_id, outbox.clone()),
            ClientMsg::ControlService { req_id, name, action } => {
                services::spawn_control_service(req_id, name, action, outbox.clone());
            }
            ClientMsg::ControlContainer { req_id, id, action } => {
                services::spawn_control_container(req_id, id, action, outbox.clone());
            }
            ClientMsg::LaunchGuiApp { req_id, command } => gui.launch(req_id, command),
            ClientMsg::GuiMouseMove { win_id, x, y } => gui.mouse_move(win_id, x, y),
            ClientMsg::GuiMouseButton { win_id, button, pressed, x, y } => {
                gui.mouse_button(win_id, button, pressed, x, y);
            }
            ClientMsg::GuiScroll { win_id, delta_y, x, y } => gui.scroll(win_id, delta_y, x, y),
            ClientMsg::GuiKey { win_id, keysym, pressed, super_mod, hyper_mod } => {
                gui.key(win_id, keysym, pressed, super_mod, hyper_mod)
            }
            ClientMsg::CloseGuiWindow { win_id } => gui.close_window(win_id),
            ClientMsg::SetGuiWindowActive { win_id, active } => gui.set_active(win_id, active),
            ClientMsg::ListMonitors { req_id } => {
                outbox.send(pane_proto::msg::HostMsg::MonitorList {
                    req_id,
                    monitors: wayland_bridge::list_monitors(),
                });
            }
            ClientMsg::AttachDesktop { req_id, monitor_index, monitor_name } => {
                gui.attach_desktop(req_id, monitor_index, monitor_name)
            }
            ClientMsg::ResizeDesktopView { win_id, width, height } => gui.resize_desktop_view(win_id, width, height),
            ClientMsg::FrameAck { frame_id } => frame_ack.ack(frame_id),
            ClientMsg::SetActiveMonitor(name) => gui.set_active_monitor(name),
            ClientMsg::TileCacheMiss { tiles } => gui.invalidate_tiles(tiles),
            ClientMsg::RequestKeyframe => wayland_bridge::request_keyframe(),
        }
    }

    gui.shutdown();
    terminals.shutdown();
    outbox.shutdown();
}
