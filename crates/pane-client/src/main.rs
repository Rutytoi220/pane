//! `pane` — native GPU-accelerated remote workspace over SSH stdio.

mod app;
mod files_view;
mod gui_window_view;
mod launcher;
mod metrics;
mod monitor_view;
mod processes_view;
mod recent_hosts;
mod services_view;
mod terminal_view;
mod theme;
mod transport;
mod viewer_view;

use std::fs::OpenOptions;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use anyhow::{Context, Result};
use clap::Parser;

const DETACH_ENV: &str = "PANE_DETACHED";

/// Which local key (if any) aliases to remote `Super` (`KEY_LEFTMETA`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum SuperAlias {
    /// Do not alias any key to `Super`.
    None,
    /// Map Right Alt (`AltGr`) to `Super` (recommended on Chromebook Crostini).
    RightAlt,
}

impl SuperAlias {
    /// Default to `RightAlt` on `aarch64` / Chromebook Crostini (`$SOMMELIER_VERSION`
    /// or Crostini container), and `None` on standard x86_64 desktops.
    pub fn default_for_env() -> Self {
        let in_crostini = std::env::var_os("SOMMELIER_VERSION").is_some()
            || std::env::var("WAYLAND_DISPLAY").is_ok_and(|v| v.contains("sommelier"))
            || std::path::Path::new("/dev/.cros_milestone").exists();
        if cfg!(target_arch = "aarch64") || in_crostini {
            Self::RightAlt
        } else {
            Self::None
        }
    }
}
#[derive(Debug, Parser)]
#[command(name = "pane", version, about)]
struct Args {
    /// SSH destination (e.g. `user@host` or an `~/.ssh/config` host alias).
    /// When omitted (and `--demo` is not passed), opens the Recent Hosts launcher.
    target: Option<String>,

    /// Path to `pane-host` on the remote machine.
    #[arg(long, default_value = "pane-host")]
    host_bin: String,

    /// Extra `-o` option passed through to `ssh` (repeatable).
    #[arg(long = "ssh-opt", value_name = "KEY=VAL")]
    ssh_opts: Vec<String>,

    /// Run a local `pane-host` child process over stdio pipes (100% offline demo).
    #[arg(long)]
    demo: bool,

    /// Stay attached to the launching terminal and stream logs to stderr.
    #[arg(long, short = 'f')]
    foreground: bool,

    /// Terminal-only mode (no live desktop stream).
    #[arg(long)]
    shell: bool,

    /// Auto-open a terminal tab on connect (GUI desktop mode opens the Live
    /// Desktop stream unobstructed by default).
    #[arg(long)]
    terminal: bool,

    /// Automatically reset a changed remote host key (`ssh-keygen -R`) and retry
    /// instead of prompting in the GUI.
    #[arg(long)]
    trust_new_host: bool,

    /// Alias a local key to remote `Super` (`KEY_LEFTMETA`). Defaults to
    /// `right-alt` on `aarch64` / Chromebook Crostini, `none` on x86_64.
    #[arg(long, value_enum)]
    super_alias: Option<SuperAlias>,

    /// Show live network ping (RTT) and bandwidth rate HUD (default: off).
    #[arg(long)]
    show_stats: bool,

    /// Preferred remote monitor connector name (e.g. `eDP-1` or `HDMI-A-1`).
    #[arg(long)]
    monitor: Option<String>,

    /// Remap CapsLock to Hyper (`Mod3` / `KEY_HYPER = 194`, default: true).
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    caps_to_hyper: bool,

    /// Which local key (if any) aliases to remote `Hyper` (`Mod3`).
    #[arg(long, value_enum)]
    hyper_alias: Option<gui_window_view::HyperAlias>,
}

fn main() -> Result<()> {
    let args = Args::parse();

    let mode = if args.demo {
        Some(transport::LaunchMode::Demo {
            host_bin_override: (args.host_bin != "pane-host").then(|| args.host_bin.clone()),
        })
    } else {
        args.target.clone().map(|target| transport::LaunchMode::Ssh {
            target,
            host_bin: args.host_bin.clone(),
            ssh_opts: args.ssh_opts.clone(),
        })
    };

    let gui = !args.shell;
    let already_detached = std::env::var_os(DETACH_ENV).is_some();

    if gui && !already_detached {
        // Foreground onboarding: ensure a key, verify connectivity, and (when a
        // terminal is available) prompt for a password to install the key. Runs
        // before the GUI starts so the terminal prompt works in both `--foreground`
        // and default (detached) modes.
        if let Some(ref launch_mode) = mode {
            transport::preflight(launch_mode, args.trust_new_host);
        }
        if !args.foreground {
            // Detach the GUI into its own session so the shell prompt returns
            // immediately (no tiling alongside the GUI on Hyprland).
            spawn_detached()?;
            return Ok(());
        }
    }

    let shell = args.shell;
    let terminal = args.terminal;
    let trust_new_host = args.trust_new_host;
    let super_alias = args.super_alias.unwrap_or_else(SuperAlias::default_for_env);
    let show_stats = args.show_stats;
    let monitor_name = args.monitor.clone();
    let ssh_host_bin = args.host_bin.clone();
    let ssh_opts = args.ssh_opts.clone();
    let hyper_alias = args.hyper_alias.unwrap_or(if args.caps_to_hyper {
        gui_window_view::HyperAlias::CapsLock
    } else {
        gui_window_view::HyperAlias::None
    });
    let title = match &mode {
        Some(m) => format!("pane - {}", m.label()),
        None => "pane - Recent Hosts".to_owned(),
    };
    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(&title)
            .with_inner_size([1440.0, 900.0])
            .with_min_inner_size([960.0, 600.0]),
        // Disable egui-winit's local clipboard interception so Ctrl+V/C/X always
        // arrive as raw Event::Key events (even when the client clipboard is
        // empty) and never swallow Ctrl+V or clobber host-side image/png data.
        clipboard_shortcuts: false,
        ..Default::default()
    };

    eframe::run_native(
        "pane",
        native_options,
        Box::new(move |cc| {
            theme::install(&cc.egui_ctx);
            Ok(Box::new(app::PaneApp::new(
                cc.egui_ctx.clone(),
                mode,
                ssh_host_bin,
                ssh_opts,
                !shell,
                terminal,
                trust_new_host,
                super_alias == SuperAlias::RightAlt,
                hyper_alias,
                show_stats,
                monitor_name,
            )))
        }),
    )
    .map_err(|e| anyhow::anyhow!("eframe error: {e}"))
    .context("failed to start native GPU workspace")
}

/// Directory for the detached GUI log (`~/.local/state/pane` on Unix,
/// `%LOCALAPPDATA%\pane` on Windows).
fn pane_log_dir() -> PathBuf {
    dirs::state_dir()
        .or_else(dirs::data_local_dir)
        .or_else(|| dirs::home_dir().map(|h| h.join(".local/state")))
        .unwrap_or_else(std::env::temp_dir)
        .join("pane")
}

/// Re-exec `pane` in a new session with stdio detached from the launching
/// terminal so the shell prompt returns immediately and doesn't stay open with
/// remote logs. Logs go to `~/.local/state/pane/pane.log`.
#[cfg(unix)]
fn spawn_detached() -> Result<()> {
    use std::os::unix::process::CommandExt;

    let exe = std::env::current_exe().context("locate current pane executable")?;
    let log_dir = pane_log_dir();
    let _ = std::fs::create_dir_all(&log_dir);
    let log_path: PathBuf = log_dir.join("pane.log");
    let stderr_target = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map(Stdio::from)
        .unwrap_or_else(|_| Stdio::null());

    let mut cmd = Command::new(exe);
    cmd.args(std::env::args_os().skip(1))
        .env(DETACH_ENV, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr_target);
    // SAFETY: `setsid` is async-signal-safe and detaches the GUI child from the terminal session.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    cmd.spawn().context("detach pane GUI process")?;
    Ok(())
}

/// Windows: re-exec `pane` with `DETACHED_PROCESS` so it is not tied to the
/// invoking console, then let the parent return.
#[cfg(windows)]
fn spawn_detached() -> Result<()> {
    use std::os::windows::process::CommandExt;

    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

    let exe = std::env::current_exe().context("locate current pane executable")?;
    let log_dir = pane_log_dir();
    let _ = std::fs::create_dir_all(&log_dir);
    let log_path: PathBuf = log_dir.join("pane.log");
    let stderr_target = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .map(Stdio::from)
        .unwrap_or_else(|_| Stdio::null());

    let mut cmd = Command::new(exe);
    cmd.args(std::env::args_os().skip(1))
        .env(DETACH_ENV, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr_target)
        .creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    cmd.spawn().context("detach pane GUI process")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_defaults_to_none_target_for_recent_hosts_picker() {
        let a = Args::try_parse_from(["pane"]).unwrap();
        assert!(!a.demo);
        assert!(!a.foreground);
        assert!(!a.terminal);
        assert!(!a.trust_new_host);
        assert_eq!(a.target, None);
        assert_eq!(a.host_bin, "pane-host");
    }

    #[test]
    fn cli_allows_demo_foreground_and_custom_target_override() {
        let demo = Args::try_parse_from(["pane", "--demo", "-f"]).unwrap();
        assert!(demo.demo);
        assert!(demo.foreground);

        let custom = Args::try_parse_from(["pane", "otheruser@otherhost", "--host-bin", "/opt/pane-host"]).unwrap();
        assert!(!custom.demo);
        assert_eq!(custom.target.as_deref(), Some("otheruser@otherhost"));
        assert_eq!(custom.host_bin, "/opt/pane-host");
    }

    #[test]
    fn cli_parses_trust_new_host_and_terminal() {
        let a = Args::try_parse_from(["pane", "--trust-new-host", "--terminal"]).unwrap();
        assert!(a.trust_new_host);
        assert!(a.terminal);
    }

    #[test]
    fn cli_parses_super_alias_flag() {
        let ra = Args::try_parse_from(["pane", "--super-alias", "right-alt"]).unwrap();
        assert_eq!(ra.super_alias, Some(SuperAlias::RightAlt));
        let none = Args::try_parse_from(["pane", "--super-alias", "none"]).unwrap();
        assert_eq!(none.super_alias, Some(SuperAlias::None));

        let stats = Args::try_parse_from(["pane", "--show-stats", "--monitor", "eDP-1"]).unwrap();
        assert!(stats.show_stats);
        assert_eq!(stats.monitor.as_deref(), Some("eDP-1"));

        let def_caps = Args::try_parse_from(["pane"]).unwrap();
        assert!(def_caps.caps_to_hyper);
        let hyper_alt = Args::try_parse_from(["pane", "--hyper-alias", "left-alt"]).unwrap();
        assert_eq!(hyper_alt.hyper_alias, Some(gui_window_view::HyperAlias::LeftAlt));
    }
}
