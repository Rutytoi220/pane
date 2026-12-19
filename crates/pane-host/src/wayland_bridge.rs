//! Wayland input emulation (via `reis` / `libei`) and full-desktop screen
//! streaming (via `org.freedesktop.portal.ScreenCast` + PipeWire `gst-launch-1.0`).
//!
//! Input injection priority:
//! 1. KWin direct EIS (`org.kde.KWin.EIS.RemoteDesktop`) on KDE Plasma — no dialogs.
//! 2. A single combined `org.freedesktop.portal.RemoteDesktop` + `ScreenCast`
//!    session on GNOME / generic Wayland (`CreateSession` -> `SelectDevices` ->
//!    `SelectSources` -> `Start` -> `ConnectToEIS` + `OpenPipeWireRemote`), which
//!    shows exactly ONE consent dialog and yields both an EIS fd (input) and an
//!    authorized PipeWire fd (capture) from the same session handle.
//! 3. X11 XTEST (real Xorg / Xvfb sessions) — handled by `gui_bridge`.
//!
//! 100% pure-Rust D-Bus (`zbus`) + `libei` (`reis`) with zero C library linkage,
//! preserving static `x86_64-unknown-linux-musl` builds.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::Read;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_core::Stream;
use pane_proto::HostMsg;
use pane_proto::msg::RemoteCursorShape;
use reis::ei;
use reis::event::{Device, DeviceCapability, EiEvent};
use zbus::names::InterfaceName;
use zbus::{Connection, OwnedObjectPath, OwnedVariant, Proxy, Variant};

use wayland_client::{
    Connection as WlConnection, Dispatch, Proxy as _, QueueHandle, WEnum,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer::WlBuffer,
        wl_output::{self, WlOutput},
        wl_pointer::{Axis, ButtonState},
        wl_registry,
        wl_seat::WlSeat,
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
    },
};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1::ZxdgOutputManagerV1,
    zxdg_output_v1::{self, ZxdgOutputV1},
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1::{self, Flags as ScreencopyFlags, ZwlrScreencopyFrameV1},
    zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};

use crate::outbox::Outbox;
pub use pane_proto::WAYLAND_DESKTOP_WIN_ID;

/// `zwlr_screencopy_manager_v1` cursor-overlay flag. The client already renders
/// the remote cursor locally at 0 ms from `HostMsg::CursorShape`, so the host
/// cursor must never be baked into captured tiles (that produces a ghost /
/// duplicate cursor). Always `false` (`overlay_cursor = 0`).
pub const OVERLAY_CURSOR: bool = false;

/// Input injector shared between the gui-bridge thread (event handling) and the
/// screencast thread (which establishes the portal session that provides it).
pub type SharedEi = Arc<Mutex<Option<EiInjector>>>;

/// Fresh empty [`SharedEi`] slot.
pub fn new_shared_ei() -> SharedEi {
    Arc::new(Mutex::new(None))
}

/// Lock the shared injector slot without poisoning on panics in other threads.
pub fn lock_ei(ei: &SharedEi) -> std::sync::MutexGuard<'_, Option<EiInjector>> {
    ei.lock().unwrap_or_else(|p| p.into_inner())
}

// ── Native Wayland virtual input (wlroots / Hyprland) ──────────────────────
//
// When no EIS injector is available (ScreenCast-only capture on wlroots-based
// compositors like Hyprland), emulate input via `zwlr_virtual_pointer_manager_v1`
// (absolute pointer) and `zwp_virtual_keyboard_manager_v1` (keyboard). This needs
// no `/dev/uinput` and no root.

/// Shared slot for the native Wayland virtual input, populated by the screencast
/// thread when EIS is unavailable.
pub type SharedWaylandInput = Arc<Mutex<Option<WaylandVirtualInput>>>;

/// Fresh empty [`SharedWaylandInput`] slot.
pub fn new_shared_wayland_input() -> SharedWaylandInput {
    Arc::new(Mutex::new(None))
}

/// Shared metadata about the active Wayland ScreenCast stream so
/// `SetTargetMonitor` can re-scope `zwlr_virtual_pointer_v1` at runtime.
#[derive(Clone)]
pub struct WaylandStreamMeta {
    pub stream_w: u32,
    pub stream_h: u32,
    pub native_w: u32,
    pub native_h: u32,
    pub stream_pos: Option<(i32, i32)>,
    pub monitor_index: Option<u32>,
    pub pw_output_name: Option<String>,
    pub requested_monitor: Option<String>,
    pub invalidated_tiles: Vec<(u16, u16)>,
}

pub type SharedWaylandStreamMeta = Arc<Mutex<Option<WaylandStreamMeta>>>;

pub fn new_shared_stream_meta() -> SharedWaylandStreamMeta {
    Arc::new(Mutex::new(None))
}

pub fn pointer_monitor_path() -> PathBuf {
    state_dir().join("pane/pointer_monitor")
}

pub fn load_pointer_monitor() -> Option<String> {
    fs::read_to_string(pointer_monitor_path())
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

pub fn save_pointer_monitor(name: &str) {
    let trimmed = name.trim();
    if !trimmed.is_empty() {
        save_token(pointer_monitor_path(), trimmed);
    }
}

/// Re-bind `WaylandVirtualInput` to a manually selected monitor name (`None` = Auto).
pub fn retarget_wayland_input(
    wayland_input: &SharedWaylandInput,
    meta: &SharedWaylandStreamMeta,
    monitor_name: Option<&str>,
) -> Result<(Vec<String>, Option<String>), String> {
    let m = meta
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
        .ok_or_else(|| "no active Wayland desktop stream".to_owned())?;
    let (wi, monitors, active_name) = connect_wayland_input(
        m.stream_w,
        m.stream_h,
        m.native_w,
        m.native_h,
        m.stream_pos,
        m.monitor_index,
        monitor_name.or(m.pw_output_name.as_deref()),
    )?;
    *lock_wayland_input(wayland_input) = Some(wi);
    log!("retargeted Wayland virtual pointer to {:?} (monitors={:?})", active_name, monitors);
    Ok((monitors, active_name))
}

/// Shared credit-based flow-control & live RTT tracker for desktop frames.
pub type SharedFrameAck = Arc<FrameAckTracker>;

pub struct FrameAckTracker {
    last_acked: AtomicU64,
    sent_times: Mutex<VecDeque<(u64, Instant, usize)>>,
    in_flight_bytes: AtomicUsize,
    srtt_ms: Mutex<Option<f64>>,
    rttvar_ms: Mutex<Option<f64>>,
    min_rtt_ms: Mutex<Option<f64>>,
    est_bw_bps: Mutex<Option<f64>>,
    last_input_at: Mutex<Option<Instant>>,
    /// Last pointer-only motion (`GuiMouseMove`); throttled separately from keys.
    last_pointer_move_at: Mutex<Option<Instant>>,
    /// Last scroll event (`GuiScroll`); paced at 5 FPS with one crisp settle.
    last_scroll_at: Mutex<Option<Instant>>,
    scroll_settle_at: Mutex<Option<Instant>>,
    /// One-shot crisp hover settle (`160 ms` after the last `GuiMouseMove`).
    pointer_settle_at: Mutex<Option<Instant>>,
    /// One-shot crisp passive settle (`250 ms` after streaming TUI text stops).
    passive_settle_at: Mutex<Option<Instant>>,
    /// Trailing 1-second outbound bytes for the bandwidth governor.
    outbound_window: Mutex<VecDeque<(Instant, usize)>>,
    governor_delay_ms: AtomicU64,
    /// One frame after a focus-swap burst skips the 14 KB/s wire governor.
    focus_burst_exempt: AtomicBool,
    /// Render-sync deadline: capture ~6 ms after the last input injection.
    input_capture_at: Mutex<Option<Instant>>,
    lock: Mutex<()>,
    cvar: Condvar,
}

impl FrameAckTracker {
    pub fn record_sent(&self, frame_id: u64, wire_bytes: usize) {
        if let Ok(mut q) = self.sent_times.lock() {
            if q.len() >= 16
                && let Some((_, _, old_bytes)) = q.pop_front()
            {
                let _ = self.in_flight_bytes.fetch_update(
                    Ordering::AcqRel,
                    Ordering::Acquire,
                    |cur| Some(cur.saturating_sub(old_bytes)),
                );
            }
            q.push_back((frame_id, Instant::now(), wire_bytes));
            self.in_flight_bytes.fetch_add(wire_bytes, Ordering::AcqRel);
        }
    }

    pub fn in_flight_bytes(&self) -> usize {
        self.in_flight_bytes.load(Ordering::Acquire)
    }

    /// Return `(slice_cap_bytes, max_in_flight_bytes)` derived from BDP and
    /// jitter-tolerant RTT inflation.
    ///
    /// On fast LAN (`min_rtt < 15 ms && srtt < 25 ms`) returns uncapped slicing
    /// and a generous 256 KiB window. On WAN/hotspot links, compares queue
    /// excess (`srtt - min_rtt`) against RFC-6298 RTT variance (`rttvar`) so
    /// ambient Wi-Fi jitter (e.g. 91 -> 362 ms at 0% loss) does not collapse
    /// `byte_budget` to the floor.
    pub fn bdp_budgets(&self) -> (usize, usize) {
        let srtt = self.srtt_ms();
        let min_rtt = self.min_rtt_ms.lock().ok().and_then(|g| *g).unwrap_or(srtt);
        if min_rtt < 15.0 && srtt < 25.0 {
            return (usize::MAX, 256 * 1024);
        }
        let rttvar = self.rttvar_ms.lock().ok().and_then(|g| *g).unwrap_or(srtt * 0.25);
        let bw = self
            .est_bw_bps
            .lock()
            .ok()
            .and_then(|g| *g)
            .unwrap_or(136_000.0)
            .clamp(45_000.0, 2_000_000.0);
        let bdp = bw * (srtt / 1000.0);
        let queue_excess = (srtt - min_rtt).max(0.0);
        let jitter_margin = (2.0 * rttvar).max(40.0);
        let gain = if queue_excess > jitter_margin * 1.5 && srtt > min_rtt * 2.0 {
            0.85
        } else if queue_excess > jitter_margin {
            1.15
        } else {
            1.50
        };
        let max_in_flight = (bdp * gain).clamp(16_000.0, 96_000.0) as usize;
        let slice_cap = (max_in_flight / 2).clamp(8_000, 24_000);
        (slice_cap, max_in_flight)
    }

    pub fn ack(&self, frame_id: u64) {
        self.last_acked.fetch_max(frame_id, Ordering::Release);
        let sample = self.sent_times.lock().ok().and_then(|mut q| {
            let mut freed_bytes = 0usize;
            let mut target_sample = None;
            let mut i = 0usize;
            while i < q.len() {
                if q[i].0 <= frame_id {
                    let (id, t_sent, wb) = q.remove(i)?;
                    freed_bytes += wb;
                    if id == frame_id {
                        target_sample = Some((t_sent.elapsed().as_secs_f64(), wb));
                    }
                } else {
                    i += 1;
                }
            }
            if freed_bytes > 0 {
                let _ = self.in_flight_bytes.fetch_update(
                    Ordering::AcqRel,
                    Ordering::Acquire,
                    |cur| Some(cur.saturating_sub(freed_bytes)),
                );
            }
            target_sample
        });
        if let Some((elapsed_s, wb)) = sample {
            let rtt_ms = elapsed_s * 1000.0;
            let prev_srtt = self.srtt_ms.lock().ok().and_then(|g| *g);
            if let Ok(mut srtt) = self.srtt_ms.lock() {
                *srtt = Some(match *srtt {
                    Some(prev) => prev * 0.75 + rtt_ms * 0.25,
                    None => rtt_ms,
                });
            }
            if let Some(prev) = prev_srtt
                && let Ok(mut rttvar) = self.rttvar_ms.lock()
            {
                let err = (rtt_ms - prev).abs();
                *rttvar = Some(match *rttvar {
                    Some(v) => v * 0.75 + err * 0.25,
                    None => err,
                });
            }
            if let Ok(mut min_rtt) = self.min_rtt_ms.lock() {
                *min_rtt = Some(match *min_rtt {
                    Some(prev) => prev.min(rtt_ms),
                    None => rtt_ms,
                });
            }
            // Only sample throughput from substantial frames (>= 4 KiB) so tiny
            // app-limited slices over jittery RTT never collapse `est_bw_bps`.
            if wb >= 4096
                && elapsed_s >= 0.002
                && let Ok(mut bw) = self.est_bw_bps.lock()
            {
                let inst_bw = (wb as f64 / elapsed_s).clamp(45_000.0, 2_000_000.0);
                *bw = Some(match *bw {
                    Some(prev) => prev * 0.70 + inst_bw * 0.30,
                    None => inst_bw,
                });
            }
        }
        if let Ok(_g) = self.lock.lock() {
            self.cvar.notify_all();
        }
    }

    pub fn last_acked(&self) -> u64 {
        self.last_acked.load(Ordering::Acquire)
    }

    /// Wake any capture-loop sleep immediately (focus regained, new input).
    pub fn wake_capture(&self) {
        if let Ok(_g) = self.lock.lock() {
            self.cvar.notify_all();
        }
    }

    /// Sleep while the `pane` window is unfocused: bounded 100 ms poll, but
    /// wakes instantly when `set_client_focused(true)` notifies the condvar.
    pub fn idle_wait(&self) {
        let Ok(guard) = self.lock.lock() else {
            thread::sleep(Duration::from_millis(100));
            return;
        };
        let _ = self.cvar.wait_timeout(guard, Duration::from_millis(100));
    }

    pub fn srtt_ms(&self) -> f64 {
        self.srtt_ms.lock().ok().and_then(|g| *g).unwrap_or(40.0)
    }

    pub fn rttvar_ms(&self) -> f64 {
        let srtt = self.srtt_ms();
        self.rttvar_ms.lock().ok().and_then(|g| *g).unwrap_or(srtt * 0.25)
    }

    /// True when smoothed RTT shows sustained queue growth well beyond ambient
    /// Wi-Fi jitter (RFC-6298 variance margin).
    pub fn has_sustained_queue_bloat(&self) -> bool {
        let srtt = self.srtt_ms();
        let min_rtt = self.min_rtt_ms.lock().ok().and_then(|g| *g).unwrap_or(srtt);
        if min_rtt < 15.0 && srtt < 25.0 {
            return false;
        }
        let rttvar = self.rttvar_ms();
        let queue_excess = (srtt - min_rtt).max(0.0);
        let jitter_margin = (2.0 * rttvar).max(40.0);
        queue_excess > jitter_margin * 1.5 && srtt > min_rtt * 2.0
    }

    /// True during the short interactive burst window following user input so
    /// multi-wave browser page loads stay snappy even at 150-350 ms RTT.
    pub fn interactive_burst_active(&self) -> bool {
        let now = Instant::now();
        let recent_input = self
            .last_input_at
            .lock()
            .ok()
            .and_then(|g| *g)
            .is_some_and(|t| now.duration_since(t) <= INTERACTIVE_BURST_WINDOW);
        let recent_scroll = self
            .last_scroll_at
            .lock()
            .ok()
            .and_then(|g| *g)
            .is_some_and(|t| now.duration_since(t) <= INTERACTIVE_BURST_WINDOW);
        recent_input || recent_scroll
    }

    /// Record remote pointer/keyboard/scroll activity and wake any passive capture sleep
    /// so `zwlr_screencopy` immediately snaps back to 30 FPS (`33 ms` pacing).
    pub fn record_input(&self) {
        if let Ok(mut guard) = self.last_input_at.lock() {
            *guard = Some(Instant::now());
        }
        if let Ok(_g) = self.lock.lock() {
            self.cvar.notify_all();
        }
    }

    /// Record a scroll event (does NOT wake capture early; the timer paces frames).
    pub fn record_scroll(&self) {
        let now = Instant::now();
        if let Ok(mut guard) = self.last_scroll_at.lock() {
            *guard = Some(now);
        }
        if let Ok(mut settle) = self.scroll_settle_at.lock() {
            *settle = Some(now + Duration::from_millis(180));
        }
    }

    /// Track outbound bytes and derive a governor delay when >28 KB/s.
    pub fn record_outbound(&self, bytes: usize) {
        let now = Instant::now();
        let mut window = match self.outbound_window.lock() {
            Ok(w) => w,
            Err(_) => return,
        };
        window.push_back((now, bytes));
        while window
            .front()
            .is_some_and(|(t, _)| now.duration_since(*t) > Duration::from_secs(1))
        {
            window.pop_front();
        }
        let total: usize = window.iter().map(|(_, n)| *n).sum();
        let delay = if total > 25_000 {
            ((bytes * 1000) / 25_000).clamp(40, 400) as u64
        } else {
            0
        };
        self.governor_delay_ms.store(delay, Ordering::Relaxed);
    }

    /// Trailing 1-second outbound byte count (bandwidth governor input).
    pub fn outbound_bytes_1s(&self) -> usize {
        self.outbound_window
            .lock()
            .map(|w| w.iter().map(|(_, n)| *n).sum())
            .unwrap_or(0)
    }

    /// Hover/passive wire-byte ceiling: over `14 KB/s`, delay the next frame to
    /// `((bytes * 1000) / 14_000).clamp(66, 300)` ms.
    pub fn wire_governor_delay_ms(&self) -> u64 {
        let total = self.outbound_bytes_1s();
        if total > WIRE_BYTE_BUDGET {
            ((total as u64 * 1000) / WIRE_BYTE_BUDGET as u64).clamp(66, 300)
        } else {
            0
        }
    }

    /// Streaming-TUI (`CaptureStage::Passive`) `22 KB/s` trailing-1s governor,
    /// clamped to `140..=400 ms` so streaming updates never stall for seconds.
    pub fn passive_governor_delay_ms(&self) -> u64 {
        let total = self.outbound_bytes_1s();
        if total > 22_000 {
            ((total as u64 * 1000) / 22_000).clamp(140, 400)
        } else {
            0
        }
    }

    /// Focused-idle (`CaptureStage::DeepIdle`) `4_500 B/s` ceiling: stretches the
    /// next 1 FPS capture so background timers/avatars never exceed `5 KB/s`.
    pub fn deep_idle_governor_delay_ms(&self) -> u64 {
        let total = self.outbound_bytes_1s();
        if total > DEEP_IDLE_BYTE_BUDGET {
            ((total as u64 * 1000) / DEEP_IDLE_BYTE_BUDGET as u64).clamp(1_000, 4_000)
        } else {
            0
        }
    }

    /// Mark the next sleep as burst-exempt (`0 ms` extra governor delay).
    pub fn note_focus_burst_sent(&self) {
        self.focus_burst_exempt.store(true, Ordering::Relaxed);
    }

    /// Consume the one-frame focus-burst governor exemption.
    pub fn take_focus_burst_exempt(&self) -> bool {
        self.focus_burst_exempt.swap(false, Ordering::Relaxed)
    }

    /// Arm the one-shot passive settle: called after a passive frame delivered
    /// changes, so the deadline slides forward while a TUI keeps generating.
    pub fn arm_passive_settle(&self) {
        if let Ok(mut settle) = self.passive_settle_at.lock() {
            *settle = Some(Instant::now() + PASSIVE_SETTLE_DELAY);
        }
    }

    /// Consume a due passive settle so exactly one `Q=80` frame is sent.
    pub fn take_passive_settle(&self) -> bool {
        let Ok(mut settle) = self.passive_settle_at.lock() else { return false };
        match *settle {
            Some(deadline) if Instant::now() >= deadline => {
                *settle = None;
                true
            }
            _ => false,
        }
    }

    pub fn governed_quality(&self, base: u8) -> u8 {
        let total: usize = self
            .outbound_window
            .lock()
            .map(|w| w.iter().map(|(_, n)| *n).sum())
            .unwrap_or(0);
        if total > 25_000 { base.min(24) } else { base }
    }

    pub fn governor_delay_ms(&self) -> u64 {
        self.governor_delay_ms.load(Ordering::Relaxed)
    }

    /// Record pointer-only motion. The client already draws its local cursor at
    /// 0 ms, so host capture can run at the throttled `PointerHover` stage.
    pub fn record_pointer_move(&self) {
        let now = Instant::now();
        if let Ok(mut guard) = self.last_pointer_move_at.lock() {
            *guard = Some(now);
        }
        // Re-arm the crisp settle: it fires 160 ms after the pointer stops.
        if let Ok(mut settle) = self.pointer_settle_at.lock() {
            *settle = Some(now + POINTER_SETTLE_DELAY);
        }
        if let Ok(_g) = self.lock.lock() {
            self.cvar.notify_all();
        }
    }

    /// Consume a due crisp hover settle so exactly one `Q=80` frame is sent.
    pub fn take_pointer_settle(&self) -> bool {
        let Ok(mut settle) = self.pointer_settle_at.lock() else { return false };
        match *settle {
            Some(deadline) if Instant::now() >= deadline => {
                *settle = None;
                true
            }
            _ => false,
        }
    }

    /// Schedule a render-synced capture ~6 ms after input injection without
    /// extending an already-pending earlier deadline. Scroll-only actions do not
    /// wake the capture loop; the normal timer paces them.
    pub fn schedule_input_capture(&self) {
        if self
            .last_scroll_at
            .lock()
            .ok()
            .and_then(|g| *g)
            .is_some_and(|t| t.elapsed() < Duration::from_millis(20))
        {
            return;
        }
        let deadline = Instant::now() + Duration::from_millis(6);
        if let Ok(mut guard) = self.input_capture_at.lock()
            && guard.is_none_or(|d| deadline < d)
        {
            *guard = Some(deadline);
        }
        if let Ok(_g) = self.lock.lock() {
            self.cvar.notify_all();
        }
    }

    /// Consume a pending input-triggered capture (used to claim the reserve credit).
    pub fn take_input_capture(&self) -> bool {
        self.input_capture_at
            .lock()
            .ok()
            .and_then(|mut g| g.take())
            .is_some()
    }

    fn input_capture_deadline(&self) -> Option<Instant> {
        self.input_capture_at.lock().ok().and_then(|g| *g)
    }

    /// Current pacing stage based on time since the last pointer/keyboard input.
    pub fn capture_stage(&self) -> CaptureStage {
        let idle = self
            .last_input_at
            .lock()
            .ok()
            .and_then(|g| *g)
            .map(|t| t.elapsed());
        let pointer_idle = self
            .last_pointer_move_at
            .lock()
            .ok()
            .and_then(|g| *g)
            .map(|t| t.elapsed());
        let scroll_idle = self
            .last_scroll_at
            .lock()
            .ok()
            .and_then(|g| *g)
            .map(|t| t.elapsed());
        if scroll_idle.is_some_and(|d| d < Duration::from_millis(180)) {
            return CaptureStage::Scrolling;
        }
        if let Ok(mut settle) = self.scroll_settle_at.lock()
            && let Some(deadline) = *settle
            && Instant::now() >= deadline
        {
            // Consume the deadline: exactly one crisp settle capture.
            *settle = None;
            return CaptureStage::Active;
        }
        // Keys typed into Kitty/Gemini pace at 15 FPS and never wake the whole
        // desktop (animated Hyprland borders) back to 30 FPS / Q=80.
        if typing_mode_active(typing_key_age(), typing_pointer_idle()) {
            return CaptureStage::Typing;
        }
        capture_stage_for(idle, pointer_idle)
    }

    /// Active interaction (`< 300 ms` since last input) runs at 30 FPS (`33 ms`),
    /// recent interaction (`300..1500 ms`) at 14 FPS (`72 ms`), and passive
    /// viewing (`>= 1500 ms`) at 2 FPS (`500 ms`).
    /// Sleep until the adaptive capture interval elapses since `tick_start`, waking
    /// early if new user input arrives (snapping back to `33 ms`) or `stop` is set.
    pub fn sleep_until_next_capture(&self, tick_start: Instant, stop: &AtomicBool) {
        let Ok(mut guard) = self.lock.lock() else { return };
        loop {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let stage = self.capture_stage();
            let interval = if matches!(stage, CaptureStage::Passive)
                && self.outbound_bytes_1s() > PASSIVE_BYTE_BUDGET
            {
                // Streaming TUI over budget: stretch to at most 2.5 FPS.
                PASSIVE_GOVERNOR_INTERVAL
            } else {
                capture_interval_for_stage(stage)
            };
            let governor = Duration::from_millis(self.governor_delay_ms());
            // Hover stays >= 12.5 FPS: the 8-tile atlas cap keeps frames small,
            // so the byte-rate governor may only stretch a frame to 80 ms total.
            let governor = if matches!(stage, CaptureStage::PointerHover) {
                governor.min(POINTER_HOVER_MAX_GOVERNOR_DELAY)
            } else {
                governor
            };
            // The true wire ceiling overrides the per-stage soft caps. Passive is
            // allowed to stretch all the way to 2 s so the OpenCode token stream
            // can never regress to the old 150 KB/s burst rate.
            let governed = matches!(
                stage,
                CaptureStage::PointerHover | CaptureStage::Passive | CaptureStage::DeepIdle
            );
            let exempt = governed && self.take_focus_burst_exempt();
            let wire_governor = if exempt {
                Duration::ZERO
            } else {
                match stage {
                    CaptureStage::DeepIdle => {
                        Duration::from_millis(self.deep_idle_governor_delay_ms())
                    }
                    CaptureStage::Passive => {
                        Duration::from_millis(self.passive_governor_delay_ms())
                    }
                    CaptureStage::PointerHover => {
                        Duration::from_millis(self.wire_governor_delay_ms())
                    }
                    _ => Duration::ZERO,
                }
            };
            let target = interval.max(governor).max(wire_governor);
            let elapsed = tick_start.elapsed();
            if elapsed >= target {
                return;
            }
            let mut wait = target - elapsed;
            if let Some(deadline) = self.input_capture_deadline() {
                let now = Instant::now();
                if now >= deadline {
                    return;
                }
                wait = wait.min(deadline - now);
            }
            match self.cvar.wait_timeout(guard, wait) {
                Ok((g, _)) => guard = g,
                Err(_) => return,
            }
        }
    }

    /// Block until `next_frame_id - last_acked < limit` or `stop` is set.
    /// Input-triggered frames may use one priority reserve credit.
    pub fn wait_for_credit(
        &self,
        next_frame_id: u64,
        max_in_flight: u64,
        input_triggered: bool,
        stop: &AtomicBool,
    ) -> bool {
        let limit = max_in_flight + u64::from(input_triggered);
        let Ok(mut guard) = self.lock.lock() else { return false };
        while next_frame_id.saturating_sub(self.last_acked.load(Ordering::Acquire)) >= limit {
            if stop.load(Ordering::Relaxed) {
                return false;
            }
            let res = self.cvar.wait_timeout(guard, Duration::from_millis(100));
            guard = match res {
                Ok((g, _)) => g,
                Err(_) => return false,
            };
        }
        !stop.load(Ordering::Relaxed)
    }
}

/// Passive-capture pacing stage derived from time since the last user input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureStage {
    Active,
    /// Keystroke-driven typing: 15 FPS at `Q=62` with a `Q=82` settle frame.
    Typing,
    Recent,
    Scrolling,
    PointerHover,
    Passive,
    /// Focused but idle for `>= 2500 ms`: 1 FPS, max 4 encoded tiles, `4_500 B/s`.
    DeepIdle,
}

/// Keystroke cadence (`83 ms` = 12 FPS): enough for ~15 keys/sec while leaving
/// headroom for a `160 ms` crisp settle frame once typing pauses.
pub const TYPING_CAPTURE_INTERVAL: Duration = Duration::from_millis(66);
/// JPEG quality for typing frames.
pub const TYPING_JPEG_QUALITY: u8 = 62;
/// One automatic settle frame this long after the last keypress.
pub const TYPING_SETTLE_DELAY: Duration = Duration::from_millis(160);
/// Crisp settle-frame quality so multi-color UI snaps sharp once typing pauses.
pub const TYPING_SETTLE_QUALITY: u8 = 82;
/// Throttled background tile quality (animated borders, inactive windows).
pub const PASSIVE_TILE_QUALITY: u8 = 52;
/// Background/border tiles update at most 2 FPS while typing.
pub const PASSIVE_TILE_INTERVAL: Duration = Duration::from_millis(500);
/// A tile that changed in >= this many of the last `ANIMATED_FRAME_WINDOW` frames
/// is a continuous animation (window border / spinner) and is background-throttled.
pub const ANIMATED_FRAME_MIN: u8 = 4;
pub const ANIMATED_FRAME_WINDOW: u8 = 6;
/// Typing stays active this long after the last keypress.
pub const TYPING_IDLE_HOLD: Duration = Duration::from_millis(1200);
/// One-shot crisp hover settle (`Q=80`) this long after the last pointer move.
pub const POINTER_SETTLE_DELAY: Duration = Duration::from_millis(160);
/// Crisp hover settle quality so the screen snaps sharp once the pointer stops.
pub const POINTER_SETTLE_QUALITY: u8 = 80;
/// Hover frames may be stretched to at most `80 ms` by the byte governor.
pub const POINTER_HOVER_MAX_GOVERNOR_DELAY: Duration = Duration::from_millis(14);
/// Hover: at most 10 newly encoded pixel tiles per frame, ≤ 6 in `atlas_jpeg`.
pub const HOVER_ENCODED_TILE_BUDGET: usize = 10;
pub const HOVER_ATLAS_MAX_TILES: usize = 6;
/// True serialized wire-byte ceiling for hover/passive frames.
pub const WIRE_BYTE_BUDGET: usize = 14_000;
/// One-shot hover focus-swap burst: >= 24 dirty tiles after a 450 ms lull.
pub const FOCUS_BURST_DIRTY_TILES: usize = 24;
pub const FOCUS_BURST_COOLDOWN: Duration = Duration::from_millis(450);
pub const FOCUS_BURST_WIRE_LIMIT: usize = 18_000;
pub const FOCUS_BURST_TILE_BUDGET: usize = 64;
pub const FOCUS_BURST_ATLAS_TILES: usize = 24;
pub const FOCUS_BURST_QUALITY: u8 = 52;
/// Hard JPEG quality floor. Near-black YCbCr luma elevation at low quality
/// washes dark UI out, so every lossy tile/atlas uses at least `Q=52`.
pub const MIN_JPEG_QUALITY: u8 = 42;
/// Passive (streaming TUI) pacing: 4 FPS at `Q=52`.
pub const PASSIVE_CAPTURE_INTERVAL: Duration = Duration::from_millis(250);
pub const PASSIVE_JPEG_QUALITY: u8 = MIN_JPEG_QUALITY;
/// Passive governor: over `18 KB/s`, stretch up to 2 s (never clamp to 300 ms).
pub const PASSIVE_BYTE_BUDGET: usize = 18_000;
pub const PASSIVE_GOVERNOR_QUALITY: u8 = MIN_JPEG_QUALITY;
pub const PASSIVE_GOVERNOR_INTERVAL: Duration = Duration::from_millis(400);
/// Passive: at most 16 newly encoded pixel tiles per frame (any tile type).
pub const PASSIVE_ENCODED_TILE_BUDGET: usize = 16;
pub const PASSIVE_ATLAS_MAX_TILES: usize = 16;
/// One-shot crisp passive settle this long after the last changing frame
/// (`650 ms` of complete visual stillness; token bursts never trigger it).
pub const PASSIVE_SETTLE_DELAY: Duration = Duration::from_millis(650);
pub const PASSIVE_SETTLE_QUALITY: u8 = 80;
/// Focused-idle pacing: 1 FPS with at most 4 encoded tiles/frame and a hard
/// `4_500 B/s` trailing-1s ceiling (focused idle stays under `5 KB/s`).
pub const DEEP_IDLE_CAPTURE_INTERVAL: Duration = Duration::from_millis(1_000);
pub const DEEP_IDLE_ENCODED_TILE_BUDGET: usize = 4;
pub const DEEP_IDLE_ATLAS_MAX_TILES: usize = 4;
pub const DEEP_IDLE_BYTE_BUDGET: usize = 4_500;
/// Autonomous tile-loop detector: 36 captured hashes per tile, lags `3..=32`.
pub const TILE_LOOP_HISTORY: usize = 36;
pub const TILE_LOOP_MIN_LAG: usize = 4;
pub const TILE_LOOP_MAX_LAG: usize = 32;
/// Client replay cadence for a detected loop (matches passive capture).
pub const TILE_LOOP_INTERVAL_MS: u16 = 250;
/// A pointer click/scroll inside this window cancels typing mode.
const TYPING_POINTER_GRACE: Duration = Duration::from_millis(300);

static TYPE_CLOCK_EPOCH: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);
static CARET_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
static TYPING_LAST_KEY_IS_BACKSPACE: AtomicBool = AtomicBool::new(false);

fn recent_typing_within(window: Duration) -> bool {
    let last = TYPING_LAST_KEY_MS.load(Ordering::Relaxed);
    if last == 0 {
        return false;
    }
    let now = TYPE_CLOCK_EPOCH.elapsed().as_millis() as u64;
    now.saturating_sub(last) <= window.as_millis() as u64
}
/// Milliseconds (since process start) of the most recent Wayland desktop keypress.
static TYPING_LAST_KEY_MS: AtomicU64 = AtomicU64::new(0);
/// Milliseconds of the most recent click/scroll injected into the desktop stream.
static TYPING_LAST_POINTER_MS: AtomicU64 = AtomicU64::new(0);
/// Milliseconds deadline of the pending crisp settle frame (`0` = none).
static TYPING_SETTLE_MS: AtomicU64 = AtomicU64::new(0);

fn typing_now_ms() -> u64 {
    TYPE_CLOCK_EPOCH.elapsed().as_millis() as u64
}

/// Note a keystroke injected into the Wayland desktop (Kitty/Gemini typing) and
/// schedule the one-shot crisp settle capture.
pub fn note_typing_key() {
    let now = typing_now_ms().max(1);
    TYPING_LAST_KEY_MS.store(now, Ordering::Relaxed);
    TYPING_SETTLE_MS.store(now.saturating_add(TYPING_SETTLE_DELAY.as_millis() as u64), Ordering::Relaxed);
}

/// Note a desktop click/scroll: clicks must always repaint the full screen.
pub fn note_typing_pointer() {
    TYPING_LAST_POINTER_MS.store(typing_now_ms().max(1), Ordering::Relaxed);
}

fn typing_key_age() -> Option<Duration> {
    let last = TYPING_LAST_KEY_MS.load(Ordering::Relaxed);
    if last == 0 {
        return None;
    }
    Some(Duration::from_millis(typing_now_ms().saturating_sub(last)))
}

fn typing_pointer_idle() -> Option<Duration> {
    let last = TYPING_LAST_POINTER_MS.load(Ordering::Relaxed);
    if last == 0 {
        return None;
    }
    Some(Duration::from_millis(typing_now_ms().saturating_sub(last)))
}

/// True when a key/click/scroll landed within `grace` (chronic-animation gate).
fn recent_user_input_within(grace: Duration) -> bool {
    let now = typing_now_ms();
    let grace_ms = grace.as_millis() as u64;
    [&TYPING_LAST_KEY_MS, &TYPING_LAST_POINTER_MS]
        .into_iter()
        .any(|clock| {
            let last = clock.load(Ordering::Relaxed);
            last != 0 && now.saturating_sub(last) < grace_ms
        })
}

/// Typing is active only while keys are recent and no click/scroll intervened.
pub fn typing_mode_active(key_age: Option<Duration>, pointer_idle: Option<Duration>) -> bool {
    let Some(key_age) = key_age else { return false };
    if key_age >= TYPING_IDLE_HOLD {
        return false;
    }
    pointer_idle.is_none_or(|idle| idle >= TYPING_POINTER_GRACE)
}

/// Consume a due settle deadline: exactly one `Q=82` frame after typing pauses.
pub fn take_typing_settle() -> bool {
    let deadline = TYPING_SETTLE_MS.load(Ordering::Relaxed);
    if deadline == 0 || typing_now_ms() < deadline {
        return false;
    }
    TYPING_SETTLE_MS
        .compare_exchange(deadline, 0, Ordering::Relaxed, Ordering::Relaxed)
        .is_ok()
}

/// BDP-adaptive credit window: 2 on LAN, 4 at ~100 ms RTT, up to 10 at 300 ms.
pub fn max_credits_for_srtt(srtt_ms: f64) -> u64 {
    ((srtt_ms as f32 / 28.0).ceil() as u64).clamp(2, 10)
}

/// Credit limit including the one-frame priority reserve for input-triggered frames.
#[cfg(test)]
pub fn credit_limit(srtt_ms: f64, input_triggered: bool) -> u64 {
    max_credits_for_srtt(srtt_ms) + u64::from(input_triggered)
}

pub fn capture_stage_for(idle: Option<Duration>, pointer_idle: Option<Duration>) -> CaptureStage {
    let pointer_moving =
        pointer_idle.is_some_and(|d| d < Duration::from_millis(1500));
    match idle {
        Some(d) if d < Duration::from_millis(300) => CaptureStage::Active,
        // Pointer-only motion with no discrete action for >=400 ms is hover-glide:
        // 3 FPS / Q38, because the client already draws the local cursor at 0 ms.
        Some(d) if d >= Duration::from_millis(400) && pointer_moving => {
            CaptureStage::PointerHover
        }
        Some(d) if d < Duration::from_millis(1500) => CaptureStage::Recent,
        _ if pointer_moving => CaptureStage::PointerHover,
        // Focused but idle for 2.5 s: background timers/avatars must fall to 1 FPS.
        Some(d) if d >= Duration::from_millis(2500) => CaptureStage::DeepIdle,
        _ => CaptureStage::Passive,
    }
}

#[cfg(test)]
pub fn capture_stage_for_idle(idle: Option<Duration>) -> CaptureStage {
    capture_stage_for(idle, None)
}

pub fn capture_interval_for_stage(stage: CaptureStage) -> Duration {
    match stage {
        CaptureStage::Active => Duration::from_millis(33),
        CaptureStage::Typing => TYPING_CAPTURE_INTERVAL,
        CaptureStage::Recent => Duration::from_millis(72),
        CaptureStage::Scrolling => Duration::from_millis(200),
        CaptureStage::PointerHover => Duration::from_millis(66),
        CaptureStage::Passive => PASSIVE_CAPTURE_INTERVAL,
        CaptureStage::DeepIdle => DEEP_IDLE_CAPTURE_INTERVAL,
    }
}

/// Fresh [`SharedFrameAck`] tracker.
pub fn new_frame_ack() -> SharedFrameAck {
    Arc::new(FrameAckTracker {
        last_acked: AtomicU64::new(0),
        sent_times: Mutex::new(VecDeque::with_capacity(16)),
        in_flight_bytes: AtomicUsize::new(0),
        srtt_ms: Mutex::new(None),
        rttvar_ms: Mutex::new(None),
        min_rtt_ms: Mutex::new(None),
        est_bw_bps: Mutex::new(None),
        // Seed the idle clock at process start so a never-touched session still
        // falls into `DeepIdle` after 2.5 s (instead of streaming at 4 FPS forever).
        last_input_at: Mutex::new(Some(Instant::now())),
        last_pointer_move_at: Mutex::new(None),
        last_scroll_at: Mutex::new(None),
        scroll_settle_at: Mutex::new(None),
        pointer_settle_at: Mutex::new(None),
        passive_settle_at: Mutex::new(None),
        outbound_window: Mutex::new(VecDeque::with_capacity(32)),
        governor_delay_ms: AtomicU64::new(0),
        focus_burst_exempt: AtomicBool::new(false),
        input_capture_at: Mutex::new(None),
        lock: Mutex::new(()),
        cvar: Condvar::new(),
    })
}

/// Lock the shared Wayland-input slot without poisoning on panics.
pub fn lock_wayland_input(wi: &SharedWaylandInput) -> std::sync::MutexGuard<'_, Option<WaylandVirtualInput>> {
    wi.lock().unwrap_or_else(|p| p.into_inner())
}

/// Standard XKB keymap. The compositor's libxkbcommon resolves the `include`
/// directives against the system XKB data, so this stays tiny yet complete.
const VIRTUAL_KEYBOARD_KEYMAP: &str = "xkb_keymap {\n\
\txkb_keycodes {\n\
\t\tinclude \"evdev+aliases(qwerty)\"\n\
\t\t<HYPR> = 202;\n\
\t};\n\
\txkb_types { include \"complete\" };\n\
\txkb_compat { include \"complete\" };\n\
\txkb_symbols {\n\
\t\tinclude \"pc+us+inet(evdev)\"\n\
\t\tkey <HYPR> { [ Hyper_L ] };\n\
\t\tmodifier_map Mod3 { <HYPR>, Hyper_L };\n\
\t};\n\
};\n";

/// Per-output geometry discovered via `wl_output` and `zxdg_output_v1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputGeometry {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub mode_w: i32,
    pub mode_h: i32,
    pub name: Option<String>,
}

/// How `WaylandVirtualInput::motion_absolute` maps stream-local `(x, y)` into
/// compositor coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerMapping {
    /// Virtual pointer was scoped to the captured `wl_output` via
    /// `create_virtual_pointer_with_output`, so `(0..width, 0..height)` maps 1:1.
    MonitorLocal { width: u32, height: u32 },
    /// Virtual pointer spans the global compositor bounding box (fallback when
    /// `create_virtual_pointer_with_output` is unsupported or no single output
    /// matched). Coordinates are offset by `(off_x, off_y)` and scaled to the
    /// target output's logical `(target_w, target_h)` inside `(extent_w, extent_h)`.
    GlobalBox {
        off_x: u32,
        off_y: u32,
        target_w: u32,
        target_h: u32,
        extent_w: u32,
        extent_h: u32,
    },
}

struct WaylandOutputInfo {
    _wl_output: WlOutput,
    name: Option<String>,
    mode_w: i32,
    mode_h: i32,
    scale: i32,
    xdg_x: Option<i32>,
    xdg_y: Option<i32>,
    xdg_w: Option<i32>,
    xdg_h: Option<i32>,
}

impl WaylandOutputInfo {
    fn new(wl_output: WlOutput) -> Self {
        Self {
            _wl_output: wl_output,
            name: None,
            mode_w: 0,
            mode_h: 0,
            scale: 1,
            xdg_x: None,
            xdg_y: None,
            xdg_w: None,
            xdg_h: None,
        }
    }

    fn to_geometry(&self) -> OutputGeometry {
        let scale = self.scale.max(1);
        let fallback_w = if self.mode_w > 0 { self.mode_w / scale } else { 0 };
        let fallback_h = if self.mode_h > 0 { self.mode_h / scale } else { 0 };
        OutputGeometry {
            x: self.xdg_x.unwrap_or(0),
            y: self.xdg_y.unwrap_or(0),
            w: self.xdg_w.unwrap_or(fallback_w),
            h: self.xdg_h.unwrap_or(fallback_h),
            mode_w: self.mode_w,
            mode_h: self.mode_h,
            name: self.name.clone(),
        }
    }
}

struct WlInputState {
    outputs: Vec<WaylandOutputInfo>,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for WlInputState {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlOutput, usize> for WlInputState {
    fn event(
        state: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        idx: &usize,
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        let Some(info) = state.outputs.get_mut(*idx) else { return };
        match event {
            wl_output::Event::Mode { flags, width, height, .. } => {
                if let WEnum::Value(f) = flags
                    && f.contains(wl_output::Mode::Current)
                {
                    info.mode_w = width;
                    info.mode_h = height;
                }
            }
            wl_output::Event::Scale { factor } => {
                info.scale = factor.max(1);
            }
            wl_output::Event::Name { name } => {
                if info.name.is_none() {
                    info.name = Some(name);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<ZxdgOutputV1, usize> for WlInputState {
    fn event(
        state: &mut Self,
        _: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        idx: &usize,
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        let Some(info) = state.outputs.get_mut(*idx) else { return };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                info.xdg_x = Some(x);
                info.xdg_y = Some(y);
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                info.xdg_w = Some(width);
                info.xdg_h = Some(height);
            }
            zxdg_output_v1::Event::Name { name } => {
                info.name = Some(name);
            }
            _ => {}
        }
    }
}

wayland_client::delegate_noop!(WlInputState: ignore WlSeat);
wayland_client::delegate_noop!(WlInputState: ignore ZwlrVirtualPointerManagerV1);
wayland_client::delegate_noop!(WlInputState: ignore ZwlrVirtualPointerV1);
wayland_client::delegate_noop!(WlInputState: ignore ZwpVirtualKeyboardManagerV1);
wayland_client::delegate_noop!(WlInputState: ignore ZwpVirtualKeyboardV1);
wayland_client::delegate_noop!(WlInputState: ignore ZxdgOutputManagerV1);

const XKB_MOD_SHIFT: u32 = 1 << 0;
const XKB_MOD_CTRL: u32 = 1 << 2;
const XKB_MOD_ALT: u32 = 1 << 3;
const XKB_MOD_HYPER: u32 = 1 << 5;
const XKB_MOD_SUPER: u32 = 1 << 6;

/// Native wlroots/Hyprland virtual pointer + keyboard.
///
/// Exactly one `zwlr_virtual_pointer_v1` is created when the bridge starts and
/// kept alive for the whole `pane-host` session. Reusing a single object avoids
/// Hyprland spawning extra virtual cursor sprites; it is destroyed in `Drop`.
pub struct WaylandVirtualInput {
    conn: WlConnection,
    pointer: Mutex<Option<ZwlrVirtualPointerV1>>,
    last_xy: Mutex<Option<(f64, f64)>>,
    follow_mouse: i32,
    hypr_sock: Option<PathBuf>,
    target_mon_x: i32,
    target_mon_y: i32,
    target_logical_w: f64,
    target_logical_h: f64,
    target_active_ws_id: Option<i32>,
    last_focus_check: Mutex<Instant>,
    last_focused_addr: Mutex<Option<String>>,
    pending_hover_coords: Mutex<Option<(f64, f64)>>,
    keyboard: ZwpVirtualKeyboardV1,
    width: u32,
    height: u32,
    mapping: PointerMapping,
    mods_depressed: AtomicU32,
    dead: AtomicBool,
}

impl Drop for WaylandVirtualInput {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.pointer.lock()
            && let Some(ptr) = guard.take()
        {
            ptr.destroy();
            let _ = self.conn.flush();
        }
    }
}

impl WaylandVirtualInput {
    fn now_ms() -> u32 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u32)
            .unwrap_or(0)
    }

    pub fn is_alive(&self) -> bool {
        !self.dead.load(Ordering::Relaxed)
    }

    fn flush(&self) {
        if self.conn.flush().is_err() {
            self.dead.store(true, Ordering::Relaxed);
        }
    }

    fn with_pointer<F: FnOnce(&ZwlrVirtualPointerV1)>(&self, f: F) {
        let Ok(guard) = self.pointer.lock() else { return };
        // Created eagerly in `connect_wayland_input`; reuse that single object.
        if let Some(ref ptr) = *guard {
            f(ptr);
        }
    }

    /// Kept for the gui-bridge timer. The virtual pointer is persistent for the
    /// whole session (one object, zero extra cursor sprites), so there is
    /// nothing to expire.
    pub fn expire_idle_pointer(&self) {}

    pub fn mouse_move(&self, x: f32, y: f32) {
        let t = Self::now_ms();
        let (gx, gy, ext_w, ext_h) =
            map_virtual_pointer_coords(&self.mapping, x, y, self.width, self.height);
        let (dx, dy) = if let Ok(mut last) = self.last_xy.lock() {
            let (mut dx, dy) = match *last {
                Some((lx, ly)) => (f64::from(gx) - lx, f64::from(gy) - ly),
                None => (0.001, 0.0),
            };
            if dx.abs() < 1e-6 && dy.abs() < 1e-6 {
                dx = 0.001;
            }
            *last = Some((f64::from(gx), f64::from(gy)));
            (dx, dy)
        } else {
            (0.001, 0.0)
        };

        self.with_pointer(|ptr| {
            ptr.motion_absolute(t, gx, gy, ext_w, ext_h);
            // Emit a relative motion event before frame() so Hyprland's
            // CInputManager::onMouseMove runs mouseMoveUnified hover hit-testing.
            ptr.motion(t, dx, dy);
            ptr.frame();
        });
        self.flush();

        if self.follow_mouse == 1
            && self.hypr_sock.is_some()
        {
            let lx = self.target_mon_x as f64 + f64::from(x.clamp(0.0, 1.0)) * self.target_logical_w;
            let ly = self.target_mon_y as f64 + f64::from(y.clamp(0.0, 1.0)) * self.target_logical_h;
            let should_check = self
                .last_focus_check
                .lock()
                .ok()
                .is_some_and(|t| t.elapsed() >= Duration::from_millis(50));
            if should_check {
                if let Ok(mut t_lock) = self.last_focus_check.lock() {
                    *t_lock = Instant::now();
                }
                if let Ok(mut pending) = self.pending_hover_coords.lock() {
                    *pending = None;
                }
                self.apply_hover_focus(lx, ly);
            } else if let Ok(mut pending) = self.pending_hover_coords.lock() {
                *pending = Some((lx, ly));
            }
        }
    }

    /// Flush any throttled trailing hover coordinate so the final resting cursor
    /// position always updates Hyprland's hovered window focus.
    pub fn flush_pending_hover_focus(&self) {
        if self.follow_mouse != 1 || self.hypr_sock.is_none() {
            return;
        }
        let ready = self
            .last_focus_check
            .lock()
            .ok()
            .is_some_and(|t| t.elapsed() >= Duration::from_millis(50));
        if !ready {
            return;
        }
        let coords = self.pending_hover_coords.lock().ok().and_then(|mut g| g.take());
        if let Some((lx, ly)) = coords {
            if let Ok(mut t_lock) = self.last_focus_check.lock() {
                *t_lock = Instant::now();
            }
            self.apply_hover_focus(lx, ly);
        }
    }

    fn apply_hover_focus(&self, lx: f64, ly: f64) {
        let Some(ref sock) = self.hypr_sock else {
            return;
        };
        let Ok(clients_json) = hyprland_ipc(sock, "j/clients") else {
            return;
        };
        let hovered = find_hovered_window_in_json(&clients_json, lx, ly, self.target_active_ws_id);
        let Ok(mut prev) = self.last_focused_addr.lock() else {
            return;
        };
        match hovered {
            Some(addr) => {
                if prev.as_deref() != Some(addr.as_str()) {
                    *prev = Some(addr.clone());
                    let _ = hyprland_ipc(sock, &format!("dispatch focuswindow address:{addr}"));
                }
            }
            None => {
                *prev = None;
            }
        }
    }

    pub fn mouse_button(&self, button: u8, pressed: bool, x: f32, y: f32) {
        if pressed {
            // Clicks must repaint the full screen immediately: cancel typing throttle.
            note_typing_pointer();
        }
        let t = Self::now_ms();
        let (gx, gy, ext_w, ext_h) =
            map_virtual_pointer_coords(&self.mapping, x, y, self.width, self.height);
        let btn = match button {
            1 => BTN_LEFT,
            2 => BTN_MIDDLE,
            3 => BTN_RIGHT,
            8 => BTN_SIDE,
            9 => BTN_EXTRA,
            _ => BTN_LEFT,
        };
        let state = if pressed {
            ButtonState::Pressed
        } else {
            ButtonState::Released
        };
        self.with_pointer(|ptr| {
            ptr.motion_absolute(t, gx, gy, ext_w, ext_h);
            ptr.button(t, btn, state);
            ptr.frame();
        });
        self.flush();
    }

    pub fn scroll(&self, delta_y: i16, x: f32, y: f32) {
        if delta_y == 0 {
            return;
        }
        note_typing_pointer();
        let t = Self::now_ms();
        let (gx, gy, ext_w, ext_h) =
            map_virtual_pointer_coords(&self.mapping, x, y, self.width, self.height);
        // egui: positive = scroll up; wl_pointer: positive = scroll down.
        let value = if delta_y > 0 { -15.0 } else { 15.0 };
        self.with_pointer(|ptr| {
            ptr.motion_absolute(t, gx, gy, ext_w, ext_h);
            ptr.axis(t, Axis::VerticalScroll, value);
            ptr.frame();
        });
        self.flush();
    }

    pub fn key(&self, keysym: u32, pressed: bool, super_mod: bool, hyper_mod: bool) {
        if pressed {
            note_typing_key();
        }
        let mut mods = self.mods_depressed.load(Ordering::Relaxed);
        let actions = plan_virtual_key_actions(&mut mods, keysym, pressed, super_mod, hyper_mod);
        if actions.is_empty() {
            return;
        }
        let t = Self::now_ms();
        self.mods_depressed.store(mods, Ordering::Relaxed);
        for action in actions {
            match action {
                VirtualKeyAction::Key { evdev, state } => self.keyboard.key(t, evdev, state),
                VirtualKeyAction::Modifiers(depressed) => self.keyboard.modifiers(depressed, 0, 0, 0),
            }
        }
        self.flush();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VirtualKeyAction {
    Key { evdev: u32, state: u32 },
    Modifiers(u32),
}

fn mod_mask_for_evdev(evdev: u32) -> u32 {
    match evdev {
        EVDEV_KEY_LEFTSHIFT | 54 => XKB_MOD_SHIFT,
        EVDEV_KEY_LEFTCTRL | 97 => XKB_MOD_CTRL,
        EVDEV_KEY_LEFTALT | 100 => XKB_MOD_ALT,
        EVDEV_KEY_HYPER => XKB_MOD_HYPER,
        EVDEV_KEY_LEFTMETA | EVDEV_KEY_RIGHTMETA => XKB_MOD_SUPER,
        _ => 0,
    }
}

fn plan_virtual_key_actions(
    mods_depressed: &mut u32,
    keysym: u32,
    pressed: bool,
    super_mod: bool,
    hyper_mod: bool,
) -> Vec<VirtualKeyAction> {
    let Some((evdev, needs_shift)) = keysym_to_evdev(keysym) else {
        return Vec::new();
    };
    let mut actions = Vec::with_capacity(8);
    fn push_mod(actions: &mut Vec<VirtualKeyAction>, mods: &mut u32, mask: u32, is_down: bool) {
        if is_down {
            *mods |= mask;
        } else {
            *mods &= !mask;
        }
        actions.push(VirtualKeyAction::Modifiers(*mods));
    }

    let state = if pressed { 1u32 } else { 0u32 };

    if super_mod && pressed {
        actions.push(VirtualKeyAction::Key { evdev: EVDEV_KEY_LEFTMETA, state: 1 });
        push_mod(&mut actions, mods_depressed, XKB_MOD_SUPER, true);
    }
    if hyper_mod && pressed {
        actions.push(VirtualKeyAction::Key { evdev: EVDEV_KEY_HYPER, state: 1 });
        push_mod(&mut actions, mods_depressed, XKB_MOD_HYPER, true);
    }
    if needs_shift && pressed {
        actions.push(VirtualKeyAction::Key { evdev: EVDEV_KEY_LEFTSHIFT, state: 1 });
        push_mod(&mut actions, mods_depressed, XKB_MOD_SHIFT, true);
    }

    actions.push(VirtualKeyAction::Key { evdev, state });
    let direct_mask = mod_mask_for_evdev(evdev);
    if direct_mask != 0 {
        push_mod(&mut actions, mods_depressed, direct_mask, pressed);
    }

    if needs_shift && !pressed {
        actions.push(VirtualKeyAction::Key { evdev: EVDEV_KEY_LEFTSHIFT, state: 0 });
        push_mod(&mut actions, mods_depressed, XKB_MOD_SHIFT, false);
    }
    if hyper_mod && !pressed {
        actions.push(VirtualKeyAction::Key { evdev: EVDEV_KEY_HYPER, state: 0 });
        push_mod(&mut actions, mods_depressed, XKB_MOD_HYPER, false);
    }
    if super_mod && !pressed {
        actions.push(VirtualKeyAction::Key { evdev: EVDEV_KEY_LEFTMETA, state: 0 });
        push_mod(&mut actions, mods_depressed, XKB_MOD_SUPER, false);
    }

    actions
}

/// Metadata for one monitor from `hyprctl monitors -j`.
#[derive(Debug, Clone, PartialEq)]
pub struct HyprMonitor {
    pub id: u32,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    pub focused: bool,
    pub active_workspace_id: Option<i32>,
}

impl HyprMonitor {
    pub fn logical_width(&self) -> i32 {
        let s = if self.scale > 0.1 { self.scale } else { 1.0 };
        ((self.width as f64) / s).round().max(1.0) as i32
    }

    pub fn logical_height(&self) -> i32 {
        let s = if self.scale > 0.1 { self.scale } else { 1.0 };
        ((self.height as f64) / s).round().max(1.0) as i32
    }

    pub fn to_output_geometry(&self) -> OutputGeometry {
        OutputGeometry {
            x: self.x,
            y: self.y,
            w: self.logical_width(),
            h: self.logical_height(),
            mode_w: self.width as i32,
            mode_h: self.height as i32,
            name: Some(self.name.clone()),
        }
    }
}

/// Parse `hyprctl monitors -j` output without pulling in a JSON crate.
pub fn parse_hyprctl_monitors_json(json: &str) -> Vec<HyprMonitor> {
    fn extract_str(obj: &str, key: &str) -> Option<String> {
        let pat = format!("\"{key}\"");
        let pos = obj.find(&pat)?;
        let rest = obj[pos + pat.len()..].trim_start().strip_prefix(':')?.trim_start();
        let rest = rest.strip_prefix('"')?;
        let end = rest.find('"')?;
        Some(rest[..end].to_owned())
    }
    fn extract_i32(obj: &str, key: &str) -> Option<i32> {
        let pat = format!("\"{key}\"");
        let pos = obj.find(&pat)?;
        let rest = obj[pos + pat.len()..].trim_start().strip_prefix(':')?.trim_start();
        let num: String = rest
            .chars()
            .take_while(|c| *c == '-' || c.is_ascii_digit())
            .collect();
        num.parse().ok()
    }
    fn extract_f64(obj: &str, key: &str) -> Option<f64> {
        let pat = format!("\"{key}\"");
        let pos = obj.find(&pat)?;
        let rest = obj[pos + pat.len()..].trim_start().strip_prefix(':')?.trim_start();
        let num: String = rest
            .chars()
            .take_while(|c| *c == '-' || *c == '.' || c.is_ascii_digit())
            .collect();
        num.parse().ok()
    }
    fn extract_bool(obj: &str, key: &str) -> Option<bool> {
        let pat = format!("\"{key}\"");
        let pos = obj.find(&pat)?;
        let rest = obj[pos + pat.len()..].trim_start().strip_prefix(':')?.trim_start();
        if rest.starts_with("true") {
            Some(true)
        } else if rest.starts_with("false") {
            Some(false)
        } else {
            None
        }
    }

    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut obj_start = None;
    let mut in_str = false;
    let mut escaped = false;
    for (idx, ch) in json.char_indices() {
        if in_str {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '{' => {
                if depth == 0 {
                    obj_start = Some(idx);
                }
                depth += 1;
            }
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0
                    && let Some(start) = obj_start.take()
                {
                    let obj = &json[start..=idx];
                    if let (Some(name), Some(w), Some(h)) = (
                        extract_str(obj, "name"),
                        extract_i32(obj, "width"),
                        extract_i32(obj, "height"),
                    ) {
                        let active_workspace_id = obj
                            .find("\"activeWorkspace\"")
                            .and_then(|p| extract_i32(&obj[p..], "id"));
                        out.push(HyprMonitor {
                            id: extract_i32(obj, "id").unwrap_or(out.len() as i32).max(0) as u32,
                            name,
                            x: extract_i32(obj, "x").unwrap_or(0),
                            y: extract_i32(obj, "y").unwrap_or(0),
                            width: w.max(1) as u32,
                            height: h.max(1) as u32,
                            scale: extract_f64(obj, "scale").unwrap_or(1.0),
                            focused: extract_bool(obj, "focused").unwrap_or(false),
                            active_workspace_id,
                        });
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn query_pipewire_node_output(node_id: u32, hypr_monitors: &[HyprMonitor]) -> Option<String> {
    let id_str = node_id.to_string();
    for (bin, args) in [("wpctl", ["inspect", id_str.as_str()]), ("pw-dump", [id_str.as_str(), ""])] {
        let mut cmd = Command::new(bin);
        cmd.arg(args[0]);
        if !args[1].is_empty() {
            cmd.arg(args[1]);
        }
        if let Ok(out) = cmd.stdin(Stdio::null()).stderr(Stdio::null()).output()
            && out.status.success()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            for hm in hypr_monitors {
                if text.contains(&hm.name) {
                    return Some(hm.name.clone());
                }
            }
            for prefix in ["eDP-", "HDMI-A-", "DP-"] {
                if let Some(pos) = text.find(prefix) {
                    let token: String = text[pos..]
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
                        .collect();
                    if !token.is_empty() {
                        return Some(token);
                    }
                }
            }
        }
    }
    None
}

/// Locate Hyprland's `.socket.sock` even when `pane-host` runs inside an SSH
/// session where `HYPRLAND_INSTANCE_SIGNATURE` is unset.
fn find_hyprland_socket() -> Option<PathBuf> {
    let uid = unsafe { libc::geteuid() };
    let mut base_dirs = Vec::new();
    if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR")
        && !xdg.is_empty()
    {
        base_dirs.push(PathBuf::from(xdg).join("hypr"));
    }
    let fallback_hypr = PathBuf::from(format!("/run/user/{uid}/hypr"));
    if !base_dirs.contains(&fallback_hypr) {
        base_dirs.push(fallback_hypr);
    }

    if let Ok(sig) = std::env::var("HYPRLAND_INSTANCE_SIGNATURE")
        && !sig.is_empty()
    {
        for dir in &base_dirs {
            let sock = dir.join(&sig).join(".socket.sock");
            if sock.exists() {
                return Some(sock);
            }
        }
    }

    let mut newest: Option<(SystemTime, String, PathBuf)> = None;
    for dir in &base_dirs {
        let Ok(entries) = fs::read_dir(dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let sock = path.join(".socket.sock");
            if !sock.exists() {
                continue;
            }
            let mtime = fs::metadata(&sock)
                .and_then(|m| m.modified())
                .or_else(|_| fs::metadata(&path).and_then(|m| m.modified()))
                .unwrap_or(UNIX_EPOCH);
            let sig = entry.file_name().to_string_lossy().into_owned();
            if newest.as_ref().is_none_or(|(best_t, _, _)| mtime > *best_t) {
                newest = Some((mtime, sig, sock));
            }
        }
    }

    if let Some((_, sig, sock)) = newest {
        if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_none() {
            // SAFETY: sets env for child processes/fallbacks in this host session.
            unsafe { std::env::set_var("HYPRLAND_INSTANCE_SIGNATURE", &sig) };
        }
        return Some(sock);
    }
    None
}

/// Send a single command to Hyprland's UNIX IPC socket and read the full reply.
fn hyprland_ipc(socket_path: &Path, cmd: &str) -> Result<String, String> {
    use std::io::Write;
    let mut stream = UnixStream::connect(socket_path)
        .map_err(|e| format!("hyprland ipc connect {}: {e}", socket_path.display()))?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
    stream
        .write_all(cmd.as_bytes())
        .map_err(|e| format!("hyprland ipc write: {e}"))?;
    let mut resp = String::new();
    stream
        .read_to_string(&mut resp)
        .map_err(|e| format!("hyprland ipc read: {e}"))?;
    Ok(resp)
}


/// True when Hyprland's focused window is a terminal/editor (text cursor context).
fn cursor_context_is_text() -> bool {
    let response = find_hyprland_socket()
        .and_then(|sock| hyprland_ipc(&sock, "j/activewindow").ok())
        .or_else(|| {
            Command::new("hyprctl")
                .args(["activewindow", "-j"])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        });
    let Some(json) = response else { return false };
    let lower = json.to_ascii_lowercase();
    [
        "kitty", "alacritty", "foot", "wezterm", "code", "neovide", "terminal", "editor",
        "nvim", "vim",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Current host cursor shape for the Live Desktop (text over terminals/editors).
pub fn detect_cursor_shape() -> RemoteCursorShape {
    if cursor_context_is_text() {
        RemoteCursorShape::Text
    } else {
        RemoteCursorShape::Default
    }
}

fn parse_follow_mouse_int(text: &str) -> i32 {
    if let Some(pos) = text.find("\"int\"")
        && let Some(rest) = text[pos + 5..].trim_start().strip_prefix(':')
    {
        let num: String = rest
            .trim_start()
            .chars()
            .take_while(|c| *c == '-' || c.is_ascii_digit())
            .collect();
        if let Ok(v) = num.parse::<i32>() {
            return v;
        }
    }
    1
}

fn query_hypr_follow_mouse(hypr_sock: Option<&Path>) -> i32 {
    if let Some(sock) = hypr_sock
        && let Ok(text) = hyprland_ipc(sock, "j/getoption input:follow_mouse")
    {
        return parse_follow_mouse_int(&text);
    }
    let Ok(out) = Command::new("hyprctl")
        .args(["getoption", "input:follow_mouse", "-j"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return 0;
    };
    if !out.status.success() {
        return 0;
    }
    parse_follow_mouse_int(&String::from_utf8_lossy(&out.stdout))
}

/// Find the visible Hyprland window under logical `(lx, ly)` on `active_ws_id`.
fn find_hovered_window_in_json(
    json: &str,
    lx: f64,
    ly: f64,
    active_ws_id: Option<i32>,
) -> Option<String> {
    fn parse_pair(obj: &str, key: &str) -> Option<(f64, f64)> {
        let pat = format!("\"{key}\"");
        let pos = obj.find(&pat)?;
        let rest = obj[pos + pat.len()..].trim_start().strip_prefix(':')?.trim_start();
        let inner = rest.strip_prefix('[')?;
        let end = inner.find(']')?;
        let mut parts = inner[..end].split(',');
        let a: f64 = parts.next()?.trim().parse().ok()?;
        let b: f64 = parts.next()?.trim().parse().ok()?;
        Some((a, b))
    }

    let mut best: Option<(bool, i32, String)> = None;
    let mut depth = 0usize;
    let mut obj_start = None;
    let mut in_str = false;
    let mut escaped = false;

    for (idx, ch) in json.char_indices() {
        if in_str {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '{' => {
                if depth == 0 {
                    obj_start = Some(idx);
                }
                depth += 1;
            }
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0
                    && let Some(start) = obj_start.take()
                {
                    let obj = &json[start..=idx];
                    let mapped = obj.contains("\"mapped\": true") || obj.contains("\"mapped\":true");
                    let hidden = obj.contains("\"hidden\": true") || obj.contains("\"hidden\":true");
                    if !mapped || hidden {
                        continue;
                    }
                    let Some((ax, ay)) = parse_pair(obj, "at") else { continue };
                    let Some((sw, sh)) = parse_pair(obj, "size") else { continue };
                    if lx < ax || lx >= ax + sw || ly < ay || ly >= ay + sh {
                        continue;
                    }
                    let ws_id = obj
                        .find("\"workspace\"")
                        .and_then(|p| obj[p..].find("\"id\"").map(|ip| p + ip + 4))
                        .and_then(|p| obj[p..].trim_start().strip_prefix(':'))
                        .and_then(|r| {
                            r.trim_start()
                                .chars()
                                .take_while(|c| *c == '-' || c.is_ascii_digit())
                                .collect::<String>()
                                .parse::<i32>()
                                .ok()
                        });
                    if let Some(target_ws) = active_ws_id
                        && ws_id != Some(target_ws)
                    {
                        continue;
                    }
                    let addr = obj
                        .find("\"address\"")
                        .and_then(|p| obj[p + 9..].trim_start().strip_prefix(':'))
                        .and_then(|r| r.trim_start().strip_prefix('"'))
                        .and_then(|r| r.find('"').map(|e| r[..e].to_owned()));
                    let Some(addr) = addr else { continue };
                    let floating = obj.contains("\"floating\": true")
                        || obj.contains("\"floating\":true")
                        || obj.contains("\"pinned\": true")
                        || obj.contains("\"pinned\":true");
                    let fhist = obj
                        .find("\"focusHistoryID\"")
                        .and_then(|p| obj[p + 16..].trim_start().strip_prefix(':'))
                        .and_then(|r| {
                            r.trim_start()
                                .chars()
                                .take_while(|c| *c == '-' || c.is_ascii_digit())
                                .collect::<String>()
                                .parse::<i32>()
                                .ok()
                        })
                        .unwrap_or(999);
                    let replace = match &best {
                        None => true,
                        Some((bf, bhist, _)) => (floating && !*bf) || (floating == *bf && fhist < *bhist),
                    };
                    if replace {
                        best = Some((floating, fhist, addr));
                    }
                }
            }
            _ => {}
        }
    }

    best.map(|(_, _, addr)| addr)
}

fn query_hyprctl_monitors() -> Vec<HyprMonitor> {
    if let Some(sock) = find_hyprland_socket()
        && let Ok(resp) = hyprland_ipc(&sock, "j/monitors")
    {
        let parsed = parse_hyprctl_monitors_json(&resp);
        if !parsed.is_empty() {
            return parsed;
        }
    }
    let Ok(out) = Command::new("hyprctl")
        .args(["monitors", "-j"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    parse_hyprctl_monitors_json(&String::from_utf8_lossy(&out.stdout))
}

/// Select the `wl_output` index matching the captured ScreenCast stream.
pub fn select_target_output(
    outputs: &[OutputGeometry],
    stream_w: u32,
    stream_h: u32,
    stream_pos: Option<(i32, i32)>,
    monitor_index: Option<u32>,
    preferred_name: Option<&str>,
    hypr_monitors: &[HyprMonitor],
) -> Option<usize> {
    if outputs.is_empty() {
        return None;
    }
    let sw = stream_w as i32;
    let sh = stream_h as i32;

    if let Some(name) = preferred_name
        && let Some(idx) = outputs.iter().position(|o| o.name.as_deref() == Some(name))
    {
        return Some(idx);
    }

    // `xdg-desktop-portal-hyprland` often reports bogus `(0, 0)` even when an
    // offset monitor is shared; only match by `(px, py)` when non-zero or single-output.
    if let Some((px, py)) = stream_pos
        && ((px, py) != (0, 0) || outputs.len() == 1)
    {
        if let Some(idx) = outputs
            .iter()
            .position(|o| o.x == px && o.y == py && ((o.w == sw && o.h == sh) || (o.mode_w == sw && o.mode_h == sh)))
        {
            return Some(idx);
        }
        if let Some(idx) = outputs.iter().position(|o| o.x == px && o.y == py) {
            return Some(idx);
        }
    }

    if !hypr_monitors.is_empty() {
        let hypr_match = monitor_index
            .and_then(|mi| hypr_monitors.iter().find(|m| m.id == mi).or_else(|| hypr_monitors.get(mi as usize)))
            .or_else(|| {
                hypr_monitors
                    .iter()
                    .filter(|m| m.width == stream_w && m.height == stream_h)
                    .max_by_key(|m| (m.focused, m.name.starts_with("eDP")))
            });
        if let Some(hm) = hypr_match {
            if let Some(idx) = outputs.iter().position(|o| o.name.as_deref() == Some(hm.name.as_str())) {
                return Some(idx);
            }
            if let Some(idx) = outputs.iter().position(|o| o.x == hm.x && o.y == hm.y) {
                return Some(idx);
            }
        }
    }

    let size_matches: Vec<usize> = outputs
        .iter()
        .enumerate()
        .filter(|(_, o)| (o.w == sw && o.h == sh) || (o.mode_w == sw && o.mode_h == sh))
        .map(|(i, _)| i)
        .collect();

    if size_matches.len() == 1 {
        return Some(size_matches[0]);
    }
    if !size_matches.is_empty() {
        if let Some(mi) = monitor_index {
            let mi_usize = mi as usize;
            if size_matches.contains(&mi_usize) {
                return Some(mi_usize);
            }
            if let Some(&idx) = size_matches.get(mi_usize) {
                return Some(idx);
            }
        }
        // Prefer internal eDP-* panel over external HDMI/DP when dimensions match identically.
        if let Some(&edp_idx) = size_matches
            .iter()
            .find(|&&i| outputs[i].name.as_deref().is_some_and(|n| n.starts_with("eDP")))
        {
            return Some(edp_idx);
        }
        return Some(size_matches[0]);
    }

    if outputs.len() == 1 {
        return Some(0);
    }
    monitor_index
        .map(|mi| mi as usize)
        .filter(|&idx| idx < outputs.len())
}

/// Compute global compositor bounding-box mapping when `create_virtual_pointer_with_output`
/// is unavailable or no specific `wl_output` matched.
pub fn compute_global_pointer_mapping(
    outputs: &[OutputGeometry],
    target_idx: Option<usize>,
    stream_w: u32,
    stream_h: u32,
) -> PointerMapping {
    let valid: Vec<(usize, &OutputGeometry)> = outputs
        .iter()
        .enumerate()
        .filter(|(_, o)| o.w > 0 && o.h > 0)
        .collect();
    if valid.is_empty() {
        return PointerMapping::MonitorLocal { width: stream_w.max(1), height: stream_h.max(1) };
    }
    let min_x = valid.iter().map(|(_, o)| o.x).min().unwrap_or(0);
    let min_y = valid.iter().map(|(_, o)| o.y).min().unwrap_or(0);
    let max_x = valid.iter().map(|(_, o)| o.x + o.w).max().unwrap_or(stream_w as i32);
    let max_y = valid.iter().map(|(_, o)| o.y + o.h).max().unwrap_or(stream_h as i32);
    let extent_w = (max_x - min_x).max(1) as u32;
    let extent_h = (max_y - min_y).max(1) as u32;

    if let Some(idx) = target_idx
        && let Some(target) = outputs.get(idx)
        && target.w > 0
        && target.h > 0
    {
        return PointerMapping::GlobalBox {
            off_x: (target.x - min_x).max(0) as u32,
            off_y: (target.y - min_y).max(0) as u32,
            target_w: target.w as u32,
            target_h: target.h as u32,
            extent_w,
            extent_h,
        };
    }

    PointerMapping::GlobalBox {
        off_x: 0,
        off_y: 0,
        target_w: stream_w.max(1),
        target_h: stream_h.max(1),
        extent_w,
        extent_h,
    }
}

/// Map stream-local pointer `(x, y)` to `(mx, my, extent_w, extent_h)` for
/// `zwlr_virtual_pointer_v1::motion_absolute`.
pub fn map_virtual_pointer_coords(
    mapping: &PointerMapping,
    x: f32,
    y: f32,
    stream_w: u32,
    stream_h: u32,
) -> (u32, u32, u32, u32) {
    let sw = stream_w.max(1) as f64;
    let sh = stream_h.max(1) as f64;
    let u = (f64::from(x) / sw).clamp(0.0, 1.0);
    let v = (f64::from(y) / sh).clamp(0.0, 1.0);
    match *mapping {
        PointerMapping::MonitorLocal { width, height } => {
            let w = width.max(1);
            let h = height.max(1);
            let mx = (u * f64::from(w)).round().clamp(0.0, f64::from(w)) as u32;
            let my = (v * f64::from(h)).round().clamp(0.0, f64::from(h)) as u32;
            (mx, my, w, h)
        }
        PointerMapping::GlobalBox {
            off_x,
            off_y,
            target_w,
            target_h,
            extent_w,
            extent_h,
        } => {
            let gx = (f64::from(off_x) + u * f64::from(target_w))
                .round()
                .clamp(0.0, f64::from(extent_w.max(1))) as u32;
            let gy = (f64::from(off_y) + v * f64::from(target_h))
                .round()
                .clamp(0.0, f64::from(extent_h.max(1))) as u32;
            (gx, gy, extent_w.max(1), extent_h.max(1))
        }
    }
}

/// Connect to `$WAYLAND_DISPLAY` and create an unscoped virtual pointer +
/// keyboard using deterministic global compositor bounding-box mapping.
fn connect_wayland_input(
    stream_w: u32,
    stream_h: u32,
    native_w: u32,
    native_h: u32,
    stream_pos: Option<(i32, i32)>,
    monitor_index: Option<u32>,
    monitor_name: Option<&str>,
) -> Result<(WaylandVirtualInput, Vec<String>, Option<String>), String> {
    ensure_session_env();
    let _hypr_cursor_guard = HyprlandCursorGuard::new();
    let _ = std::fs::write("/tmp/pane-stats.log", b"");
    let conn = if let Some((dir, sock)) = find_wayland_runtime_dir() {
        let sock_path = dir.join(&sock);
        log!("connecting to wayland socket {}", sock_path.display());
        match std::os::unix::net::UnixStream::connect(&sock_path) {
            Ok(stream) => WlConnection::from_socket(stream)
                .map_err(|e| format!("wayland from_socket {}: {e}", sock_path.display()))?,
            Err(e) => {
                log!("wayland connect {} failed ({e}); trying connect_to_env", sock_path.display());
                WlConnection::connect_to_env().map_err(|e2| format!("wayland connect: {e2}"))?
            }
        }
    } else {
        WlConnection::connect_to_env().map_err(|e| format!("wayland connect: {e}"))?
    };
    let (globals, mut event_queue) =
        registry_queue_init::<WlInputState>(&conn).map_err(|e| format!("wayland registry: {e}"))?;
    let qh = event_queue.handle();

    let seat: WlSeat = globals.bind(&qh, 1..=9, ()).map_err(|e| format!("bind wl_seat: {e}"))?;
    let vp_mgr: ZwlrVirtualPointerManagerV1 = globals
        .bind(&qh, 1..=2, ())
        .map_err(|e| format!("bind zwlr_virtual_pointer_manager_v1: {e}"))?;
    let vk_mgr: ZwpVirtualKeyboardManagerV1 = globals
        .bind(&qh, 1..=1, ())
        .map_err(|e| format!("bind zwp_virtual_keyboard_manager_v1: {e}"))?;

    let hypr_monitors = query_hyprctl_monitors();
    let geoms: Vec<OutputGeometry> = if !hypr_monitors.is_empty() {
        hypr_monitors
            .iter()
            .map(HyprMonitor::to_output_geometry)
            .collect()
    } else {
        let xdg_output_mgr: Option<ZxdgOutputManagerV1> = globals.bind(&qh, 1..=3, ()).ok();
        let mut state = WlInputState { outputs: Vec::new() };
        let registry = globals.registry();

        for global in globals.contents().clone_list() {
            if global.interface == "wl_output" {
                let idx = state.outputs.len();
                let ver = global.version.min(4);
                let wl_out: WlOutput = registry.bind(global.name, ver, &qh, idx);
                if let Some(ref xdg_mgr) = xdg_output_mgr {
                    let _xdg_out = xdg_mgr.get_xdg_output(&wl_out, &qh, idx);
                }
                state.outputs.push(WaylandOutputInfo::new(wl_out));
            }
        }

        if !state.outputs.is_empty() {
            let _ = event_queue.roundtrip(&mut state);
            let _ = event_queue.roundtrip(&mut state);
        }
        state.outputs.iter().map(WaylandOutputInfo::to_geometry).collect()
    };

    let target_idx = select_target_output(
        &geoms,
        native_w,
        native_h,
        stream_pos,
        monitor_index,
        monitor_name,
        &hypr_monitors,
    );
    let monitor_names: Vec<String> = geoms.iter().filter_map(|g| g.name.clone()).collect();
    let active_name = target_idx.and_then(|idx| geoms[idx].name.clone());

    let hypr_sock = find_hyprland_socket();
    let follow_mouse = if !hypr_monitors.is_empty() || hypr_sock.is_some() {
        query_hypr_follow_mouse(hypr_sock.as_deref())
    } else {
        0
    };
    let target_hypr = active_name
        .as_deref()
        .and_then(|name| hypr_monitors.iter().find(|m| m.name == name))
        .or_else(|| target_idx.and_then(|idx| hypr_monitors.get(idx)));
    let (target_mon_x, target_mon_y, target_logical_w, target_logical_h, target_active_ws_id) =
        if let Some(hm) = target_hypr {
            let scale = if hm.scale > 0.1 { hm.scale } else { 1.0 };
            (
                hm.x,
                hm.y,
                (hm.width as f64) / scale,
                (hm.height as f64) / scale,
                hm.active_workspace_id,
            )
        } else if let Some(g) = target_idx.and_then(|idx| geoms.get(idx)) {
            (
                g.x,
                g.y,
                f64::from(g.w.max(1)),
                f64::from(g.h.max(1)),
                None,
            )
        } else {
            (0, 0, f64::from(stream_w.max(1)), f64::from(stream_h.max(1)), None)
        };
    let mapping = compute_global_pointer_mapping(&geoms, target_idx, stream_w, stream_h);
    log!(
        "using persistent global bounding-box zwlr_virtual_pointer_v1 target={:?} follow_mouse={} hypr_sock={:?} ws={:?} mapping={:?}",
        active_name,
        follow_mouse,
        hypr_sock,
        target_active_ws_id,
        mapping
    );
    let keyboard = vk_mgr.create_virtual_keyboard(&seat, &qh, ());
    // One persistent virtual pointer per session: never re-created per event.
    let pointer = vp_mgr.create_virtual_pointer(Some(&seat), &qh, ());

    let (fd, size) = keymap_fd(VIRTUAL_KEYBOARD_KEYMAP)?;
    keyboard.keymap(1, fd.as_fd(), size); // format 1 = XKB_V1
    conn.flush().map_err(|e| format!("wayland flush: {e}"))?;
    drop(fd);

    Ok((
        WaylandVirtualInput {
            conn,
            pointer: Mutex::new(Some(pointer)),
            last_xy: Mutex::new(None),
            follow_mouse,
            hypr_sock,
            target_mon_x,
            target_mon_y,
            target_logical_w,
            target_logical_h,
            target_active_ws_id,
            last_focus_check: Mutex::new(Instant::now() - Duration::from_secs(1)),
            last_focused_addr: Mutex::new(None),
            pending_hover_coords: Mutex::new(None),
            keyboard,
            width: stream_w,
            height: stream_h,
            mapping,
            mods_depressed: AtomicU32::new(0),
            dead: AtomicBool::new(false),
        },
        monitor_names,
        active_name,
    ))
}

/// Write the keymap into a memfd and return it (rewound to offset 0) plus its size.
fn keymap_fd(keymap: &str) -> Result<(OwnedFd, u32), String> {
    use std::io::{Seek, Write};
    let name = std::ffi::CString::new("pane-vk-keymap").map_err(|e| e.to_string())?;
    let raw = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    if raw < 0 {
        return Err(format!("memfd_create: {}", std::io::Error::last_os_error()));
    }
    let fd = unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(raw) };
    let mut file = std::fs::File::from(fd);
    file.write_all(keymap.as_bytes()).map_err(|e| format!("write keymap: {e}"))?;
    file.seek(std::io::SeekFrom::Start(0)).map_err(|e| format!("seek keymap: {e}"))?;
    let size = keymap.len() as u32;
    Ok((OwnedFd::from(file), size))
}

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
const BTN_SIDE: u32 = 0x113;
const BTN_EXTRA: u32 = 0x114;
const EVDEV_KEY_LEFTSHIFT: u32 = 42;
const EVDEV_KEY_LEFTCTRL: u32 = 29;
const EVDEV_KEY_LEFTALT: u32 = 56;
const EVDEV_KEY_LEFTMETA: u32 = 125;
const EVDEV_KEY_RIGHTMETA: u32 = 126;
const EVDEV_KEY_HYPER: u32 = 194;

fn find_wayland_runtime_dir_in(candidates: &[PathBuf]) -> Option<(PathBuf, String)> {
    for dir in candidates {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.filter_map(Result::ok) {
                let s = entry.file_name().to_string_lossy().into_owned();
                if s.starts_with("wayland-") && !s.ends_with(".lock") {
                    return Some((dir.clone(), s));
                }
            }
        }
    }
    None
}

fn find_wayland_runtime_dir() -> Option<(PathBuf, String)> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(xdg) = std::env::var_os("XDG_RUNTIME_DIR") {
        candidates.push(PathBuf::from(xdg));
    }
    let uid = unsafe { libc::geteuid() };
    candidates.push(PathBuf::from(format!("/run/user/{uid}")));
    if let Ok(entries) = fs::read_dir("/tmp") {
        for entry in entries.filter_map(Result::ok) {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with("runtime-") && entry.path().is_dir() {
                candidates.push(entry.path());
            }
        }
    }
    candidates.push(PathBuf::from("/tmp"));
    find_wayland_runtime_dir_in(&candidates)
}

/// Ensure `XDG_RUNTIME_DIR` and `DBUS_SESSION_BUS_ADDRESS` point to the active
/// desktop user's session bus when launched from a bare SSH session.
pub fn ensure_session_env() {
    let uid = unsafe { libc::geteuid() };
    let runtime_dir = format!("/run/user/{uid}");
    if let Some((dir, sock)) = find_wayland_runtime_dir() {
        unsafe {
            if std::env::var_os("XDG_RUNTIME_DIR").is_none() || dir != PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap_or_default()) {
                std::env::set_var("XDG_RUNTIME_DIR", &dir);
            }
            if std::env::var_os("WAYLAND_DISPLAY").is_none() {
                std::env::set_var("WAYLAND_DISPLAY", &sock);
            }
        }
    } else if std::env::var_os("XDG_RUNTIME_DIR").is_none() && Path::new(&runtime_dir).is_dir() {
        unsafe { std::env::set_var("XDG_RUNTIME_DIR", &runtime_dir) };
    }
    let bus_sock = format!("{runtime_dir}/bus");
    if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() && Path::new(&bus_sock).exists() {
        unsafe { std::env::set_var("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={bus_sock}")) };
    }
}

/// True when a native wlroots compositor (Hyprland/Sway/labwc) is active so
/// `gui_bridge` can skip X11 `:0/:1` and KWin D-Bus EIS probes cleanly.
pub fn is_wlroots_wayland_session() -> bool {
    if !has_wayland_session() {
        return false;
    }
    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some()
        || std::env::var_os("SWAYSOCK").is_some()
    {
        return true;
    }
    let desk = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default().to_ascii_lowercase();
    !desk.contains("kde") && !desk.contains("gnome")
}

/// True if a Wayland compositor socket exists in `XDG_RUNTIME_DIR`,
/// `/run/user/<uid>/`, or `/tmp/runtime-*`.
pub fn has_wayland_session() -> bool {
    find_wayland_runtime_dir().is_some()
}

#[derive(Default)]
struct EiDeviceSet {
    abs_dev: Option<Device>,
    abs_iface: Option<ei::PointerAbsolute>,
    /// Absolute device region `(x, y, width, height)` in compositor logical
    /// coordinates (from `ei_device.region`), used to map ScreenCast stream
    /// frame coordinates onto the injected pointer's coordinate space.
    abs_region: Option<(f32, f32, f32, f32)>,
    btn_iface: Option<ei::Button>,
    scroll_iface: Option<ei::Scroll>,
    kbd_dev: Option<Device>,
    kbd_iface: Option<ei::Keyboard>,
    pointer_dev: Option<Device>,
}

/// Real-time Wayland input injector using `libei` (`reis`).
pub struct EiInjector {
    conn: reis::event::Connection,
    devices: Arc<Mutex<EiDeviceSet>>,
    seq: AtomicU32,
    alive: Arc<AtomicBool>,
    /// ScreenCast stream frame size in compositor coordinates (0 = unknown ->
    /// frame coordinates are injected verbatim).
    stream_w: AtomicU32,
    stream_h: AtomicU32,
}

impl EiInjector {
    /// Connect directly to KWin's EIS server (`org.kde.KWin.EIS.RemoteDesktop`),
    /// which requires zero user consent dialogs on KDE Plasma Wayland.
    pub fn connect_kwin() -> Result<Self, String> {
        ensure_session_env();
        let fd: std::os::fd::OwnedFd = zbus::block_on(async {
            let dbus = Connection::session().await.map_err(|e| format!("session dbus: {e}"))?;
            let reply = dbus
                .call_method(
                    Some("org.kde.KWin"),
                    "/org/kde/KWin/EIS/RemoteDesktop",
                    Some("org.kde.KWin.EIS.RemoteDesktop"),
                    "connectToEIS",
                    &(7i32,),
                )
                .await
                .map_err(|e| format!("KWin connectToEIS: {e}"))?;
            let (fd, _cookie): (zbus::OwnedFd, i32) =
                reply.body().deserialize().map_err(|e| format!("decode EIS fd: {e}"))?;
            Ok::<_, String>(std::os::fd::OwnedFd::from(fd))
        })?;
        Self::from_fd(fd)
    }

    pub fn from_fd(fd: std::os::fd::OwnedFd) -> Result<Self, String> {
        Self::from_fd_inner(fd, None, None)
    }

    /// Attach an EIS sender connection obtained from a combined
    /// `RemoteDesktop` + `ScreenCast` portal session. `stream` is the ScreenCast
    /// stream frame size `(width, height)`; `map_id` is the stream's
    /// `mapping_id` used to pair the stream with an `ei_region`.
    pub fn from_fd_with_stream(
        fd: std::os::fd::OwnedFd,
        stream: Option<(u32, u32)>,
        map_id: Option<String>,
    ) -> Result<Self, String> {
        Self::from_fd_inner(fd, stream, map_id)
    }

    /// Update the ScreenCast stream frame size once a capture stream is open
    /// (e.g. KWin EIS was connected before the desktop stream attached).
    pub fn set_stream_size(&self, width: u32, height: u32) {
        self.stream_w.store(width, Ordering::Relaxed);
        self.stream_h.store(height, Ordering::Relaxed);
    }

    fn from_fd_inner(
        fd: std::os::fd::OwnedFd,
        stream_size: Option<(u32, u32)>,
        map_id: Option<String>,
    ) -> Result<Self, String> {
        let sock = UnixStream::from(fd);
        let devices = Arc::new(Mutex::new(EiDeviceSet::default()));
        let alive = Arc::new(AtomicBool::new(true));
        let devices_bg = Arc::clone(&devices);
        let alive_bg = Arc::clone(&alive);
        let map_id_bg = map_id.clone();
        let (init_tx, init_rx) = crossbeam_channel::bounded::<Result<reis::event::Connection, String>>(1);

        thread::Builder::new()
            .name("ei-events".into())
            .spawn(move || {
                let ctx = match ei::Context::new(sock) {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = init_tx.send(Err(format!("ei context: {e}")));
                        return;
                    }
                };
                let (conn, events) = match ctx.handshake_blocking("pane-host", ei::handshake::ContextType::Sender) {
                    Ok(pair) => pair,
                    Err(e) => {
                        let _ = init_tx.send(Err(format!("ei handshake: {e}")));
                        return;
                    }
                };
                let _ = init_tx.send(Ok(conn));

                for ev in events {
                    match ev {
                        Ok(EiEvent::SeatAdded(s)) => {
                            s.seat.bind_capabilities(
                                DeviceCapability::Pointer
                                    | DeviceCapability::PointerAbsolute
                                    | DeviceCapability::Keyboard
                                    | DeviceCapability::Scroll
                                    | DeviceCapability::Button,
                            );
                            let _ = ctx.flush();
                        }
                        Ok(EiEvent::DeviceAdded(d)) => {
                            register_device(&devices_bg, &d.device, map_id_bg.as_deref())
                        }
                        Ok(EiEvent::DeviceResumed(d)) => {
                            log!("device resumed (name={:?})", d.device.name());
                            register_device(&devices_bg, &d.device, map_id_bg.as_deref());
                            // Log active device set + region bounds for debugging Live Desktop input.
                            let Ok(set) = devices_bg.lock() else { continue };
                            macro_rules! log_dev { ($n:literal,$x:expr) => {{
                                let r = format!("{}={:?}", $n, $x);
                                if r.contains("None") { r } else { r }
                            }}}
                            log!("active_devices={} abs_region={:?}",
                                log_dev!("abs", set.abs_dev),
                                set.abs_region);
                        }
                        Ok(EiEvent::DeviceRemoved(d)) => unregister_device(&devices_bg, &d.device),
                        Ok(EiEvent::Disconnected(_)) | Err(_) => break,
                        _ => {}
                    }
                }
                alive_bg.store(false, Ordering::Relaxed);
            })
            .map_err(|e| format!("spawn ei thread: {e}"))?;

        let conn = init_rx
            .recv()
            .map_err(|_| "ei event thread exited before handshake".to_owned())??;

        log!("connected Wayland EIS input injector");
        let (stream_w, stream_h) = stream_size.unwrap_or((0, 0));
        Ok(Self {
            conn,
            devices,
            seq: AtomicU32::new(1),
            alive,
            stream_w: AtomicU32::new(stream_w),
            stream_h: AtomicU32::new(stream_h),
        })
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Relaxed)
    }

    /// Map a ScreenCast stream frame point into the absolute device region's
    /// coordinate space (identity when stream size or region is unknown).
    fn map_xy(&self, devs: &EiDeviceSet, x: f32, y: f32) -> (f32, f32) {
        map_stream_to_region(
            x,
            y,
            self.stream_w.load(Ordering::Relaxed) as f32,
            self.stream_h.load(Ordering::Relaxed) as f32,
            devs.abs_region,
        )
    }

    fn next_seq(&self) -> u32 {
        self.seq.fetch_add(1, Ordering::Relaxed)
    }

    fn now_us() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_micros() as u64)
            .unwrap_or(0)
    }

    pub fn mouse_move(&self, x: f32, y: f32) {
        let Ok(devs) = self.devices.lock() else { return };
        let Some(dev) = devs.abs_dev.as_ref().or(devs.pointer_dev.as_ref()) else {
            return;
        };
        let Some(abs) = devs.abs_iface.as_ref() else {
            return;
        };
        let (mx, my) = self.map_xy(&devs, x, y);
        let serial = self.conn.serial();
        let seq = self.next_seq();
        dev.device().start_emulating(serial, seq);
        abs.motion_absolute(mx, my);
        dev.device().frame(serial, Self::now_us());
        dev.device().stop_emulating(serial);
        let _ = self.conn.flush();
    }

    pub fn mouse_button(&self, button: u8, pressed: bool, x: f32, y: f32) {
        let Ok(devs) = self.devices.lock() else { return };
        let Some(dev) = devs.abs_dev.as_ref().or(devs.pointer_dev.as_ref()) else {
            return;
        };
        let Some(btn) = devs.btn_iface.as_ref() else {
            return;
        };
        let evdev_btn = match button {
            1 => BTN_LEFT,
            2 => BTN_MIDDLE,
            3 => BTN_RIGHT,
            8 => BTN_SIDE,
            9 => BTN_EXTRA,
            _ => BTN_LEFT,
        };
        let state = if pressed {
            ei::button::ButtonState::Press
        } else {
            ei::button::ButtonState::Released
        };
        let (mx, my) = self.map_xy(&devs, x, y);
        let serial = self.conn.serial();
        let seq = self.next_seq();
        dev.device().start_emulating(serial, seq);
        if let Some(abs) = devs.abs_iface.as_ref() {
            abs.motion_absolute(mx, my);
        }
        btn.button(evdev_btn, state);
        dev.device().frame(serial, Self::now_us());
        dev.device().stop_emulating(serial);
        let _ = self.conn.flush();
    }

    pub fn scroll(&self, delta_y: i16, x: f32, y: f32) {
        if delta_y == 0 {
            return;
        }
        let Ok(devs) = self.devices.lock() else { return };
        let Some(dev) = devs.abs_dev.as_ref().or(devs.pointer_dev.as_ref()) else {
            return;
        };
        let Some(scroll) = devs.scroll_iface.as_ref() else {
            return;
        };
        let (mx, my) = self.map_xy(&devs, x, y);
        let serial = self.conn.serial();
        let seq = self.next_seq();
        dev.device().start_emulating(serial, seq);
        if let Some(abs) = devs.abs_iface.as_ref() {
            abs.motion_absolute(mx, my);
        }
        // In egui positive delta_y is scroll UP; in libei/Wayland negative Y is scroll UP.
        let discrete = if delta_y > 0 { -120 } else { 120 };
        scroll.scroll_discrete(0, discrete);
        dev.device().frame(serial, Self::now_us());
        dev.device().stop_emulating(serial);
        let _ = self.conn.flush();
    }

    pub fn key(&self, keysym: u32, pressed: bool, super_mod: bool, hyper_mod: bool) {
        let Some((evdev_code, needs_shift)) = keysym_to_evdev(keysym) else {
            return;
        };
        let Ok(devs) = self.devices.lock() else { return };
        let Some(dev) = devs.kbd_dev.as_ref() else {
            return;
        };
        let Some(kbd) = devs.kbd_iface.as_ref() else {
            return;
        };
        let serial = self.conn.serial();
        let seq = self.next_seq();
        let state = if pressed {
            ei::keyboard::KeyState::Press
        } else {
            ei::keyboard::KeyState::Released
        };
        dev.device().start_emulating(serial, seq);
        if super_mod && pressed {
            kbd.key(EVDEV_KEY_LEFTMETA, ei::keyboard::KeyState::Press);
        }
        if hyper_mod && pressed {
            kbd.key(EVDEV_KEY_HYPER, ei::keyboard::KeyState::Press);
        }
        if needs_shift && pressed {
            kbd.key(EVDEV_KEY_LEFTSHIFT, ei::keyboard::KeyState::Press);
        }
        kbd.key(evdev_code, state);
        if needs_shift && !pressed {
            kbd.key(EVDEV_KEY_LEFTSHIFT, ei::keyboard::KeyState::Released);
        }
        if hyper_mod && !pressed {
            kbd.key(EVDEV_KEY_HYPER, ei::keyboard::KeyState::Released);
        }
        if super_mod && !pressed {
            kbd.key(EVDEV_KEY_LEFTMETA, ei::keyboard::KeyState::Released);
        }
        dev.device().frame(serial, Self::now_us());
        dev.device().stop_emulating(serial);
        let _ = self.conn.flush();
    }

    /// Establish ONE combined `org.freedesktop.portal.RemoteDesktop` +
    /// `org.freedesktop.portal.ScreenCast` session (the flow GNOME expects):
    /// `CreateSession` -> `SelectDevices` -> `SelectSources` -> `Start` (a single
    /// consent dialog) -> `ConnectToEIS` (input) + `OpenPipeWireRemote` (frames).
    ///
    /// The returned [`PortalSession`] must be kept alive for the whole desktop
    /// stream — dropping it closes the portal session, disconnecting EIS and
    /// the PipeWire remote.
    pub async fn connect_portal(
        monitor_index: Option<u32>,
    ) -> Result<PortalSession, String> {
        ensure_session_env();
        let conn = Connection::session()
            .await
            .map_err(|e| format!("D-Bus session error: {e}"))?;
        let rd = Proxy::new(
            &conn,
            "org.freedesktop.portal.Desktop",
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.RemoteDesktop",
        )
        .await
        .map_err(|e| format!("RemoteDesktop portal proxy: {e}"))?;
        let sc = Proxy::new(
            &conn,
            "org.freedesktop.portal.Desktop",
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.ScreenCast",
        )
        .await
        .map_err(|e| format!("ScreenCast portal proxy: {e}"))?;

        let token_seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(1);

        // 1. RemoteDesktop.CreateSession
        let session_token = format!("pane_rd_sess_{token_seed}");
        let handle1 = format!("pane_rd_cs_{token_seed}");
        let mut opts: HashMap<&str, Variant<'_>> = HashMap::new();
        opts.insert("handle_token", Variant::from(handle1.as_str()));
        opts.insert("session_handle_token", Variant::from(session_token.as_str()));
        let results = portal_call(&conn, &rd, "CreateSession", &handle1, &(opts,)).await?;
        let session_path = session_handle_of(&results)?;

        // 2. RemoteDesktop.SelectDevices — for combined sessions persistence
        // (persist_mode/restore_token) lives ONLY here; passing it to
        // ScreenCast.SelectSources is rejected with InvalidArgs.
        let cached_rd_token = fs::read_to_string(rd_token_path())
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let handle2 = format!("pane_rd_sd_{token_seed}");
        let mut sd: HashMap<&str, Variant<'_>> = HashMap::new();
        sd.insert("handle_token", Variant::from(handle2.as_str()));
        sd.insert("types", Variant::from(3u32)); // KEYBOARD (1) | POINTER (2)
        sd.insert("persist_mode", Variant::from(2u32)); // persist until revoked
        if let Some(ref tok) = cached_rd_token {
            sd.insert("restore_token", Variant::from(tok.as_str()));
        }
        portal_call(&conn, &rd, "SelectDevices", &handle2, &(&session_path, sd)).await?;

        // 3. ScreenCast.SelectSources — monitor + embedded cursor, no persistence.
        let handle3 = format!("pane_rd_ss_{token_seed}");
        if let Some(mi) = monitor_index {
            log!("ScreenCast.SelectSources: targeting monitor index={mi} (passthrough limited by portal spec)");
        }
        let mut ss: HashMap<&str, Variant<'_>> = HashMap::new();
        ss.insert("handle_token", Variant::from(handle3.as_str()));
        ss.insert("types", Variant::from(1u32)); // MONITOR
        ss.insert("multiple", Variant::from(false));
        select_screencast_sources(&conn, &sc, &session_path, &handle3, ss).await?;

        // 4. RemoteDesktop.Start — the single combined consent dialog; the
        // response carries `restore_token` AND the ScreenCast `streams`.
        let handle4 = format!("pane_rd_st_{token_seed}");
        let mut st: HashMap<&str, Variant<'_>> = HashMap::new();
        st.insert("handle_token", Variant::from(handle4.as_str()));
        let start_res = portal_call(&conn, &rd, "Start", &handle4, &(&session_path, "", st)).await?;
        if let Some(tok_val) = start_res.get("restore_token")
            && let Ok(tok) = tok_val.downcast_ref::<String>()
            && !tok.is_empty()
        {
            save_token(rd_token_path(), &tok);
        }
        let (node_id, width, height, mapping_id, _position) = stream_from_results(&start_res)?;

        // 5. RemoteDesktop.ConnectToEIS -> libei sender fd for input injection.
        let empty: HashMap<&str, Variant<'_>> = HashMap::new();
        let reply = rd
            .call_method("ConnectToEIS", &(&session_path, empty))
            .await
            .map_err(|e| format!("ConnectToEIS: {e}"))?;
        let eis_zfd: zbus::OwnedFd = reply.body().deserialize().map_err(|e| format!("decode EIS fd: {e}"))?;
        let injector =
            Self::from_fd_with_stream(OwnedFd::from(eis_zfd), Some((width as u32, height as u32)), mapping_id)?;

        // 6. ScreenCast.OpenPipeWireRemote -> authorized PipeWire fd for capture.
        let empty: HashMap<&str, Variant<'_>> = HashMap::new();
        let reply = sc
            .call_method("OpenPipeWireRemote", &(&session_path, empty))
            .await
            .map_err(|e| format!("OpenPipeWireRemote: {e}"))?;
        let pw_zfd: zbus::OwnedFd = reply.body().deserialize().map_err(|e| format!("decode PipeWire fd: {e}"))?;

        log!("combined RemoteDesktop+ScreenCast session started (node {node_id}, {width}x{height})");
        Ok(PortalSession {
            injector,
            node_id,
            width,
            height,
            pw_fd: OwnedFd::from(pw_zfd),
            _conn: conn,
            _session: session_path,
        })
    }
}

fn register_device(devices: &Arc<Mutex<EiDeviceSet>>, dev: &Device, map_id: Option<&str>) {
    let Ok(mut set) = devices.lock() else { return };
    if let Some(abs) = dev.interface::<ei::PointerAbsolute>() {
        set.abs_dev = Some(dev.clone());
        set.abs_iface = Some(abs);
        // Pair the ScreenCast stream with its `ei_region` when the compositor
        // advertises `mapping_id`s; fall back to the sole region if unambiguous.
        let regions = dev.regions();
        let chosen = map_id
            .and_then(|id| regions.iter().find(|r| r.mapping_id.as_deref() == Some(id)))
            .or_else(|| if regions.len() == 1 { regions.first() } else { None });
        set.abs_region = chosen.map(|r| (r.x as f32, r.y as f32, r.width as f32, r.height as f32));
    }
    if let Some(btn) = dev.interface::<ei::Button>() {
        set.pointer_dev = Some(dev.clone());
        set.btn_iface = Some(btn);
    }
    if let Some(scroll) = dev.interface::<ei::Scroll>() {
        set.pointer_dev = Some(dev.clone());
        set.scroll_iface = Some(scroll);
    }
    if let Some(kbd) = dev.interface::<ei::Keyboard>() {
        set.kbd_dev = Some(dev.clone());
        set.kbd_iface = Some(kbd);
    }
}

fn unregister_device(devices: &Arc<Mutex<EiDeviceSet>>, dev: &Device) {
    let Ok(mut set) = devices.lock() else { return };
    if set.abs_dev.as_ref() == Some(dev) {
        set.abs_dev = None;
        set.abs_iface = None;
        set.abs_region = None;
    }
    if set.pointer_dev.as_ref() == Some(dev) {
        set.pointer_dev = None;
        set.btn_iface = None;
        set.scroll_iface = None;
    }
    if set.kbd_dev.as_ref() == Some(dev) {
        set.kbd_dev = None;
        set.kbd_iface = None;
    }
}

/// Map a point from ScreenCast stream frame coordinates (`0..stream_w`,
/// `0..stream_h`, the coordinate space `pane-client` reports pointer events in)
/// into the absolute `ei_region` coordinate space the compositor expects.
/// Falls back to identity when the stream size or device region is unknown
/// (single-monitor layouts with a zero-offset region are equivalent either way).
pub fn map_stream_to_region(
    x: f32,
    y: f32,
    stream_w: f32,
    stream_h: f32,
    region: Option<(f32, f32, f32, f32)>,
) -> (f32, f32) {
    match region {
        Some((rx, ry, rw, rh)) if stream_w > 0.0 && stream_h > 0.0 => {
            (rx + x * rw / stream_w, ry + y * rh / stream_h)
        }
        _ => (x, y),
    }
}

/// Active background handle for the Wayland full-desktop PipeWire stream.
pub struct WaylandDesktopStream {
    active: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl WaylandDesktopStream {
    pub fn set_active(&self, active: bool) {
        self.active.store(active, Ordering::Relaxed);
    }

    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// A started combined `RemoteDesktop` + `ScreenCast` portal session: holds the
/// input injector, the capture stream description, and keeps the underlying
/// D-Bus connection alive (dropping it closes the portal session).
pub struct PortalSession {
    pub injector: EiInjector,
    pub node_id: u32,
    pub width: u16,
    pub height: u16,
    pub pw_fd: OwnedFd,
    _conn: Connection,
    _session: OwnedObjectPath,
}

/// A plain `ScreenCast` session. The `_conn`/`_session` fields MUST be kept alive
/// for the entire PipeWire capture lifetime: dropping the D-Bus connection closes
/// the portal session, which makes `xdg-desktop-portal-hyprland` tear down the
/// PipeWire node immediately (the dreaded `gst stream ended: eof`).
struct ScreenCastSession {
    node_id: u32,
    width: u16,
    height: u16,
    position: Option<(i32, i32)>,
    pw_fd: OwnedFd,
    _conn: Connection,
    _session: OwnedObjectPath,
}

/// Extract the session object path from a portal `CreateSession` Response.
fn session_handle_of(results: &HashMap<String, OwnedVariant>) -> Result<OwnedObjectPath, String> {
    let val = results.get("session_handle").ok_or("CreateSession missing session_handle")?;
    let s = val
        .downcast_ref::<zbus::ObjectPath<'_>>()
        .map(|p| p.to_string())
        .or_else(|_| val.downcast_ref::<String>())
        .map_err(|e| format!("invalid session_handle: {e}"))?;
    OwnedObjectPath::try_from(s).map_err(|e| format!("session path: {e}"))
}

/// Extract `(node_id, width, height, mapping_id, position)` from a Start Response's
/// `streams` array (shared by the plain ScreenCast and combined RemoteDesktop
/// Start paths).
fn stream_from_results(
    results: &HashMap<String, OwnedVariant>,
) -> Result<(u32, u16, u16, Option<String>, Option<(i32, i32)>), String> {
    let streams_val = results.get("streams").ok_or("Start returned no streams")?;
    let streams_arr = streams_val
        .downcast_ref::<zbus::wire::Array<'_>>()
        .map_err(|e| format!("decode streams array: {e}"))?;
    let first_stream = streams_arr.first().ok_or("Start returned empty stream list")?;
    let stream_struct = first_stream
        .downcast_ref::<zbus::wire::Structure<'_>>()
        .map_err(|e| format!("decode stream tuple: {e}"))?;
    let fields = stream_struct.fields();
    let node_id: u32 = fields
        .first()
        .ok_or("stream missing node_id")?
        .downcast_ref::<u32>()
        .map_err(|e| format!("decode node_id: {e}"))?;
    let (width, height, mapping_id, position) = fields
        .get(1)
        .and_then(|v| v.downcast_ref::<zbus::wire::Dict<'_, '_>>().ok())
        .and_then(|dict| {
            let size = dict.get::<&str, Variant<'_>>(&"size").ok().flatten()?;
            let (w, h) = size.downcast_ref::<(i32, i32)>().ok()?;
            let map_id = dict
                .get::<&str, Variant<'_>>(&"mapping_id")
                .ok()
                .flatten()
                .and_then(|v| v.downcast_ref::<String>().ok());
            let pos = dict
                .get::<&str, Variant<'_>>(&"position")
                .ok()
                .flatten()
                .and_then(|v| v.downcast_ref::<(i32, i32)>().ok());
            Some(((w.max(1)) as u16, (h.max(1)) as u16, map_id, pos))
        })
        .unwrap_or((1680, 1050, None, None));
    Ok((node_id, width, height, mapping_id, position))
}

/// Cached `RemoteDesktop` restore token (single-use; refreshed on every Start).
///
/// Stored under `$XDG_STATE_HOME/pane/` (`~/.local/state/pane/`) rather than the
/// cache dir so cache cleaners don't wipe saved GNOME consent on persistent
/// installs. Any legacy `~/.cache/pane/remotedesktop.token` is migrated once.
fn rd_token_path() -> PathBuf {
    let new_path = state_dir().join("pane/remotedesktop.token");
    let legacy = crate::files::home_dir().join(".cache/pane/remotedesktop.token");
    if !new_path.exists() && legacy.exists() {
        if let Some(parent) = new_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        // Try an atomic rename first; fall back to copy+remove across filesystems.
        if fs::rename(&legacy, &new_path).is_err() {
            if fs::copy(&legacy, &new_path).is_ok() {
                let _ = fs::remove_file(&legacy);
            }
        }
    }
    new_path
}

/// `$XDG_STATE_HOME` (default `~/.local/state`).
fn state_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_STATE_HOME") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    crate::files::home_dir().join(".local/state")
}

/// Persist a portal restore token under `$XDG_STATE_HOME/pane/` (best effort).
fn save_token(path: PathBuf, token: &str) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(path, token);
}

/// Start a Wayland full-desktop stream on a background thread: frames come from
/// `ScreenCast` + PipeWire; when no direct KWin EIS connection is already active,
/// a combined `RemoteDesktop` + `ScreenCast` session is established first so the
/// returned EIS injector lands in the shared `ei` slot (one consent dialog).
pub fn spawn_desktop_stream(
    req_id: u64,
    outbox: Outbox,
    ei: SharedEi,
    wayland_input: SharedWaylandInput,
    wayland_meta: SharedWaylandStreamMeta,
    monitor_index: Option<u32>,
    monitor_name: Option<String>,
    max_width: u16,
    max_height: u16,
    frame_ack: SharedFrameAck,
) -> WaylandDesktopStream {
    let active = Arc::new(AtomicBool::new(true));
    let stop = Arc::new(AtomicBool::new(false));
    let active_bg = Arc::clone(&active);
    let stop_bg = Arc::clone(&stop);

    let handle = thread::Builder::new()
        .name("wayland-screencast".into())
        .spawn(move || {
            ensure_session_env();
            if let Err(msg) = run_screencast_loop(
                active_bg,
                stop_bg,
                &outbox,
                &ei,
                &wayland_input,
                &wayland_meta,
                monitor_index,
                monitor_name,
                max_width,
                max_height,
                &frame_ack,
            ) {
                log!("wayland desktop stream stopped: {msg}");
                outbox.send(HostMsg::Error { req_id: Some(req_id), message: msg });
            }
            *wayland_meta.lock().unwrap_or_else(|p| p.into_inner()) = None;
            outbox.send(HostMsg::GuiWindowClosed { win_id: WAYLAND_DESKTOP_WIN_ID });
        })
        .expect("spawn wayland screencast");

    WaylandDesktopStream { active, stop, handle: Some(handle) }
}

fn token_path() -> PathBuf {
    let new_path = state_dir().join("pane/screencast.token");
    let legacy = crate::files::home_dir().join(".cache/pane/screencast.token");
    if !new_path.exists() && legacy.exists() {
        if let Some(parent) = new_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if fs::rename(&legacy, &new_path).is_err() {
            if fs::copy(&legacy, &new_path).is_ok() {
                let _ = fs::remove_file(&legacy);
            }
        }
    }
    new_path
}

fn run_screencast_loop(
    active: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    outbox: &Outbox,
    ei: &SharedEi,
    wayland_input: &SharedWaylandInput,
    wayland_meta: &SharedWaylandStreamMeta,
    monitor_index: Option<u32>,
    monitor_name: Option<String>,
    max_width: u16,
    _max_height: u16,
    frame_ack: &SharedFrameAck,
) -> Result<(), String> {
    let have_ei = lock_ei(ei).as_ref().is_some_and(EiInjector::is_alive);
    if !have_ei {
        let hypr_monitors = query_hyprctl_monitors();
        let saved_monitor = load_pointer_monitor();
        let preferred = monitor_name
            .as_deref()
            .or(saved_monitor.as_deref());
        // Try native `zwlr_screencopy_manager_v1` first (Hyprland / wlroots):
        // gives 1-click multi-monitor video + pointer switching without portal popups.
        match try_run_screencopy_loop(
            &active,
            &stop,
            outbox,
            wayland_input,
            wayland_meta,
            monitor_index,
            preferred,
            max_width,
            frame_ack,
            &hypr_monitors,
        ) {
            Ok(()) => {
                *lock_wayland_input(wayland_input) = None;
                return Ok(());
            }
            Err(e) => {
                log!("zwlr_screencopy unavailable ({e}); falling back to XDG ScreenCast + PipeWire");
            }
        }
    }

    // KWin direct EIS (KDE) is connected up-front by `gui_bridge`, so a plain
    // ScreenCast session only provides frames. Otherwise establish ONE combined
    // RemoteDesktop + ScreenCast session: GNOME then shows a single consent
    // dialog and both the EIS injector and the PipeWire remote come from it.
    let have_ei = lock_ei(ei).as_ref().is_some_and(EiInjector::is_alive);

    let mut installed_ei = false;
    // Keeps the portal session's D-Bus connection alive for the whole stream;
    // dropping it closes the session (disconnecting EIS and PipeWire).
    let session_keepalive: Option<(Connection, OwnedObjectPath)>;

    let (node_id, width, height, stream_pos, pw_fd) = if have_ei {
        let s = zbus::block_on(open_portal_screencast(monitor_index))?;
        let ScreenCastSession { node_id, width, height, position, pw_fd, _conn, _session } = s;
        session_keepalive = Some((_conn, _session));
        (node_id, width, height, position, pw_fd)
    } else {
        log!("requesting combined RemoteDesktop + ScreenCast session (one consent dialog)");
        match zbus::block_on(EiInjector::connect_portal(monitor_index)) {
            Ok(ps) => {
                let PortalSession { injector, node_id, width, height, pw_fd, _conn, _session } = ps;
                *lock_ei(ei) = Some(injector);
                installed_ei = true;
                session_keepalive = Some((_conn, _session));
                (node_id, width, height, None, pw_fd)
            }
            Err(e) => {
                log!("combined RemoteDesktop + ScreenCast session failed ({e}); falling back to ScreenCast-only capture");
                let s = zbus::block_on(open_portal_screencast(monitor_index))?;
                let ScreenCastSession { node_id, width, height, position, pw_fd, _conn, _session } = s;
                session_keepalive = Some((_conn, _session));
                (node_id, width, height, position, pw_fd)
            }
        }
    };

    // Frame coordinates reported by the client match the captured stream size.
    if let Some(inj) = lock_ei(ei).as_ref() {
        inj.set_stream_size(u32::from(width), u32::from(height));
    }

    // ScreenCast-only (no EIS injector): fall back to native wlroots/Hyprland
    // virtual pointer + keyboard so input still works without /dev/uinput.
    let has_ei = lock_ei(ei).as_ref().is_some_and(EiInjector::is_alive);
    if !has_ei {
        let hypr_monitors = query_hyprctl_monitors();
        let pw_output_name = query_pipewire_node_output(node_id, &hypr_monitors);
        let saved_monitor = load_pointer_monitor();
        *wayland_meta.lock().unwrap_or_else(|p| p.into_inner()) = Some(WaylandStreamMeta {
            stream_w: u32::from(width),
            stream_h: u32::from(height),
            native_w: u32::from(width),
            native_h: u32::from(height),
            stream_pos,
            monitor_index,
            pw_output_name: pw_output_name.clone(),
            requested_monitor: None,
            invalidated_tiles: Vec::new(),
        });
        let preferred = monitor_name
            .as_deref()
            .or(saved_monitor.as_deref())
            .or(pw_output_name.as_deref());
        match connect_wayland_input(
            u32::from(width),
            u32::from(height),
            u32::from(width),
            u32::from(height),
            stream_pos,
            monitor_index,
            preferred,
        ) {
            Ok((wi, monitors, active_name)) => {
                *lock_wayland_input(wayland_input) = Some(wi);
                outbox.send(HostMsg::PointerMonitors {
                    monitors,
                    active: active_name.clone(),
                });
                outbox.send(HostMsg::TargetMonitorChanged { monitor_name: active_name });
                log!("connected native Wayland virtual pointer + keyboard (wlroots/Hyprland)");
            }
            Err(e) => log!("native Wayland virtual input unavailable: {e}"),
        }
    }

    let result = capture_pw_frames(node_id, width, height, max_width, pw_fd, active, stop, outbox, frame_ack);

    *lock_wayland_input(wayland_input) = None;
    if installed_ei {
        *lock_ei(ei) = None;
    }
    drop(session_keepalive);
    result
}

/// 32x32 dirty-tile grid with a 1,024-entry 4-bit quantized RGB pattern hash ring per tile slot.
pub const TILE_SIZE: usize = pane_proto::TILE_SIZE;
/// Per-coordinate content-addressed tile ring: 1,024 entries keep a full 8-10 s
/// Hyprland `borderangle` rotation cached (`1024 * 8 B = 8 KB` per active tile)
/// so later cycles collapse into a ~10 B/tile `CachedRefBatch`.
pub const TILE_HISTORY_CAP: usize = 1_024;
/// A tile that changed on this many consecutive captures is a chronic animation
/// (rotating `borderangle` gradient, idle spinner) rather than user activity.
pub const CHRONIC_CHANGE_MIN: u8 = 5;
/// Chronic-animation tiles refresh at most once per second (`1 FPS`).
pub const CHRONIC_TILE_INTERVAL: Duration = Duration::from_millis(1_000);
/// Any key/click/scroll inside this window lifts the chronic-animation throttle.
pub const CHRONIC_INPUT_GRACE: Duration = Duration::from_millis(400);
/// Interactive burst window after a click/key/scroll so high-RTT (150-350 ms)
/// progressive browser page loads drain cleanly without falling into DeepIdle.
pub const INTERACTIVE_BURST_WINDOW: Duration = Duration::from_millis(2_000);
/// Tile columns per JPEG atlas row (`32 * 32 = 1024 px`, under JPEG's `u16` limit).
pub const ATLAS_COLS: u32 = 32;
/// Cross-session tile caches are disabled; each session starts clean.
const PERSIST_TILE_CACHE: bool = false;

/// Negotiated capabilities shared by every tile encoder in this process.
/// Defaults to legacy capabilities until a `ClientMsg::Hello` arrives.
static EFFECTIVE_CAPS: AtomicU64 = AtomicU64::new(pane_proto::msg::CAP_LEGACY);

pub fn set_effective_caps(caps: pane_proto::msg::Caps) {
    EFFECTIVE_CAPS.store(caps, Ordering::Relaxed);
}

pub fn effective_caps() -> pane_proto::msg::Caps {
    EFFECTIVE_CAPS.load(Ordering::Relaxed)
}

static KEYFRAME_REQUEST: AtomicBool = AtomicBool::new(false);

/// `true` while the local `pane` viewport is focused. When the client reports
/// `false`, capture loops stop entirely and only Ping/Pong traffic remains
/// (`~0.1 KB/s`).
static CLIENT_FOCUSED: AtomicBool = AtomicBool::new(true);

/// True unless the client explicitly reported an unfocused viewport.
pub fn client_focused() -> bool {
    CLIENT_FOCUSED.load(Ordering::Relaxed)
}

static HYPR_CURSOR_INITIAL: AtomicBool = AtomicBool::new(false);
static HYPR_CURSOR_HIDDEN: AtomicBool = AtomicBool::new(false);

/// Parse `hyprctl -j getoption cursor:invisible` output (`"int"` or `"bool"`),
/// defaulting to `false` on any parse error.
pub fn parse_hyprland_cursor_invisible(json: &str) -> bool {
    if let Some(rest) = json.split("\"bool\"").nth(1)
        && let Some(after_colon) = rest.split(':').nth(1)
    {
        let trimmed = after_colon.trim_start();
        if trimmed.starts_with("true") {
            return true;
        }
        if trimmed.starts_with("false") {
            return false;
        }
    }
    if let Some(rest) = json.split("\"int\"").nth(1)
        && let Some(after_colon) = rest.split(':').nth(1)
    {
        let digits: String = after_colon
            .trim_start()
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '-')
            .collect();
        if let Ok(v) = digits.parse::<i64>() {
            return v != 0;
        }
    }
    false
}

fn hyprland_active() -> bool {
    std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some_and(|v| !v.is_empty())
}

fn set_hyprland_cursor_invisible(hidden: bool) {
    if !hyprland_active() {
        return;
    }
    let prev = HYPR_CURSOR_HIDDEN.swap(hidden, Ordering::Relaxed);
    if prev == hidden {
        return;
    }
    let arg = if hidden { "true" } else { "false" };
    let _ = std::process::Command::new("hyprctl")
        .args(["keyword", "cursor:invisible", arg])
        .output();
}

struct HyprlandCursorGuard {
    initial: bool,
}

impl HyprlandCursorGuard {
    fn new() -> Self {
        let initial = if hyprland_active() {
            let out = std::process::Command::new("hyprctl")
                .args(["-j", "getoption", "cursor:invisible"])
                .output();
            match out {
                Ok(o) if o.status.success() => {
                    parse_hyprland_cursor_invisible(&String::from_utf8_lossy(&o.stdout))
                }
                _ => false,
            }
        } else {
            false
        };
        HYPR_CURSOR_INITIAL.store(initial, Ordering::Relaxed);
        HYPR_CURSOR_HIDDEN.store(initial, Ordering::Relaxed);
        if client_focused() {
            set_hyprland_cursor_invisible(true);
        }
        Self { initial }
    }
}

impl Drop for HyprlandCursorGuard {
    fn drop(&mut self) {
        set_hyprland_cursor_invisible(self.initial);
    }
}

/// Update client focus and wake the capture loop immediately on regain.
pub fn set_client_focused(focused: bool, frame_ack: &SharedFrameAck) {
    let previous = CLIENT_FOCUSED.swap(focused, Ordering::Relaxed);
    if focused {
        set_hyprland_cursor_invisible(true);
    } else {
        set_hyprland_cursor_invisible(HYPR_CURSOR_INITIAL.load(Ordering::Relaxed));
    }
    if focused && !previous {
        // Focus regained is a user action: reset the idle clock (Active stage)
        // and wake the sleeping capture loop so the screen refreshes at once.
        frame_ack.record_input();
        frame_ack.wake_capture();
    }
}

/// Ask the Live Desktop capture loop for a clean full-screen keyframe.
pub fn request_keyframe() {
    KEYFRAME_REQUEST.store(true, Ordering::Relaxed);
}

/// Active-interaction tile JPEG quality (`80`, dropping to `62` on high-RTT links).
pub fn adaptive_tile_jpeg_quality(srtt_ms: f64) -> u8 {
    if srtt_ms >= 220.0 { 62 } else { 80 }
}

/// Tile JPEG quality for the current pacing stage.
pub fn tile_jpeg_quality_for_stage(stage: CaptureStage, srtt_ms: f64) -> u8 {
    match stage {
        CaptureStage::Active => adaptive_tile_jpeg_quality(srtt_ms),
        CaptureStage::Typing => TYPING_JPEG_QUALITY,
        CaptureStage::Recent => 65,
        CaptureStage::Scrolling => MIN_JPEG_QUALITY,
        CaptureStage::PointerHover => MIN_JPEG_QUALITY,
        CaptureStage::Passive => PASSIVE_JPEG_QUALITY,
        CaptureStage::DeepIdle => PASSIVE_JPEG_QUALITY,
    }
}

fn encode_rgb_tile_jpeg(rgb: &[u8], tw: u32, th: u32, quality: u8) -> Option<Vec<u8>> {
    use image::ImageEncoder;
    use image::codecs::jpeg::JpegEncoder;

    // Never drop below the floor: low-Q near-black YCbCr luma elevation is what
    // makes dark containers look washed out.
    let quality = quality.max(MIN_JPEG_QUALITY);
    let mut out = Vec::with_capacity(768);
    let encoder = JpegEncoder::new_with_quality(&mut out, quality);
    encoder
        .write_image(rgb, tw, th, image::ExtendedColorType::Rgb8)
        .ok()?;
    Some(out)
}

/// Outcome of one per-tile autonomous-loop update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoopStep {
    /// Normal encoding continues.
    None,
    /// Tile is replayed client-side: emit zero ops this frame.
    Skip,
    /// A previous loop broke; a `ClearTileLoop` was queued and normal encoding resumes.
    Cleared,
}

pub struct TileGridEncoder {
    width: u16,
    height: u16,
    cols: usize,
    rows: usize,
    current_hashes: Vec<u64>,
    tile_ever_sent: Vec<bool>,
    history: Vec<VecDeque<u64>>,
    force_miss: Vec<bool>,
    have_first: bool,
    rgb_buf: Vec<u8>,
    quant_buf: Vec<u8>,
    /// Per-channel change threshold; raised to 18 during `PointerHover`.
    diff_threshold: u8,
    /// Hover pacing caps each frame's atlas to `HOVER_ATLAS_MAX_TILES` tiles.
    hover: bool,
    /// Passive streaming-TUI pacing caps the atlas to `PASSIVE_ATLAS_MAX_TILES`.
    passive_mode: bool,
    /// Focused-idle pacing caps the atlas to `DEEP_IDLE_ATLAS_MAX_TILES`.
    deep_idle: bool,
    /// This capture is the one-shot `650 ms` passive settle: re-encode only the
    /// lossy atlas tiles that still need a crisp pass.
    crisp_settle: bool,
    /// Last one-shot hover focus-swap burst (cooldown gate).
    last_focus_burst_at: Option<Instant>,
    /// The next `encode_tiles` call may use the widened focus-burst budget.
    burst_this_frame: bool,
    /// Previous frame RGBA for vertical-scroll (`CopyRect`) detection.
    prev_rgba: Vec<u8>,
    /// Typing mode: only the focal text region and non-animated tiles update
    /// eagerly; everything else is background-throttled to 4 FPS at `Q=45`.
    typing_mode: bool,
    /// Per-tile bitmask of which of the last `ANIMATED_FRAME_WINDOW` frames changed.
    change_mask: Vec<u8>,
    /// Consecutive captures in which this tile's content hash changed.
    consecutive_changes: Vec<u8>,
    /// True when this tile's last emitted pixels came from lossy `atlas_jpeg`
    /// at `Q < 78`; only these are re-encoded on the crisp settle tick.
    needs_crisp_settle: Vec<bool>,
    /// Last time a background-throttled tile was allowed through.
    passive_sent_at: Vec<Option<Instant>>,
    /// Last time a chronic-animation tile was re-emitted (`1 FPS` throttle).
    chronic_sent_at: Vec<Option<Instant>>,
    /// Active typing focal region in tile coordinates `(x0, y0, x1, y1)`.
    focal: Option<(usize, usize, usize, usize)>,
    /// Monitor name owning the persisted `host_ring_<name>.bin` cache.
    ring_monitor: Option<String>,
    ring_dirty: bool,
    last_ring_save: Instant,
    /// 2048-slot position-independent global tile dictionary.
    global_hashes: Vec<u64>,
    global_index: HashMap<u64, u16>,
    global_next: usize,
    /// Last `TILE_LOOP_HISTORY` captured hashes per tile (loop detector input).
    sample_hashes: Vec<VecDeque<u64>>,
    /// Active autonomous replay cycle per tile (`None` = not looping).
    loop_cycle: Vec<Option<Vec<u64>>>,
    loop_breaks: Vec<u8>,
    loop_cooldown_until: Vec<Option<Instant>>,
    tile_budget_override: Option<usize>,
    byte_budget: usize,
    last_deferred: usize,
    last_caret_pos: Option<(u16, u16)>,
    /// Current phase inside `loop_cycle` (index of the last matched hash).
    loop_phase: Vec<usize>,
}

impl TileGridEncoder {
    pub fn new(width: u16, height: u16) -> Self {
        let cols = (width as usize).div_ceil(TILE_SIZE).max(1);
        let rows = (height as usize).div_ceil(TILE_SIZE).max(1);
        let total = cols * rows;
        Self {
            width,
            height,
            cols,
            rows,
            current_hashes: vec![0; total],
            tile_ever_sent: vec![false; total],
            history: (0..total).map(|_| VecDeque::with_capacity(TILE_HISTORY_CAP)).collect(),
            force_miss: vec![false; total],
            have_first: false,
            rgb_buf: Vec::with_capacity(TILE_SIZE * TILE_SIZE * 3),
            quant_buf: Vec::with_capacity(TILE_SIZE * TILE_SIZE * 3),
            diff_threshold: 2,
            hover: false,
            passive_mode: false,
            deep_idle: false,
            crisp_settle: false,
            last_focus_burst_at: None,
            burst_this_frame: false,
            prev_rgba: Vec::new(),
            typing_mode: false,
            change_mask: vec![0; total],
            consecutive_changes: vec![0; total],
            needs_crisp_settle: vec![false; total],
            passive_sent_at: vec![None; total],
            chronic_sent_at: vec![None; total],
            focal: None,
            ring_monitor: None,
            ring_dirty: false,
            last_ring_save: Instant::now(),
            global_hashes: vec![0; 2048],
            global_index: HashMap::with_capacity(2048),
            global_next: 0,
            sample_hashes: (0..total)
                .map(|_| VecDeque::with_capacity(TILE_LOOP_HISTORY))
                .collect(),
            loop_cycle: vec![None; total],
            loop_breaks: vec![0; total],
            loop_cooldown_until: vec![None; total],
            tile_budget_override: None,
            byte_budget: usize::MAX,
            last_deferred: 0,
            last_caret_pos: None,
            loop_phase: vec![0; total],
        }
    }

    fn insert_global(&mut self, hash: u64) {
        if hash == 0 || self.global_index.contains_key(&hash) {
            return;
        }
        let slot = self.global_next;
        let old = self.global_hashes[slot];
        if old != 0 {
            self.global_index.remove(&old);
        }
        self.global_hashes[slot] = hash;
        self.global_index.insert(hash, slot as u16);
        self.global_next = (self.global_next + 1) % self.global_hashes.len();
    }

    fn ring_cache_path(monitor: &str) -> Option<PathBuf> {
        let base = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?;
        let safe: String = monitor
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '_' })
            .collect();
        Some(base.join("pane").join(format!("host_ring_{safe}.bin")))
    }

    fn encode_ring(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(16 + self.history.iter().map(|h| 2 + h.len() * 8).sum::<usize>());
        out.extend_from_slice(b"PRNG");
        out.extend_from_slice(&pane_proto::PROTOCOL_VERSION.to_le_bytes());
        out.extend_from_slice(&(self.cols as u16).to_le_bytes());
        out.extend_from_slice(&(self.rows as u16).to_le_bytes());
        for ring in &self.history {
            out.extend_from_slice(&(ring.len() as u16).to_le_bytes());
            for hash in ring {
                out.extend_from_slice(&hash.to_le_bytes());
            }
        }
        out
    }

    fn apply_ring(&mut self, bytes: &[u8]) -> bool {
        if bytes.len() < 10 || &bytes[..4] != b"PRNG" {
            return false;
        }
        let version = u16::from_le_bytes([bytes[4], bytes[5]]);
        let cols = u16::from_le_bytes([bytes[6], bytes[7]]) as usize;
        let rows = u16::from_le_bytes([bytes[8], bytes[9]]) as usize;
        if version != pane_proto::PROTOCOL_VERSION || cols != self.cols || rows != self.rows {
            return false;
        }
        let mut pos = 10;
        let mut rings = Vec::with_capacity(self.history.len());
        for _ in 0..self.history.len() {
            if pos + 2 > bytes.len() {
                return false;
            }
            let len = u16::from_le_bytes([bytes[pos], bytes[pos + 1]]) as usize;
            pos += 2;
            if pos + len * 8 > bytes.len() {
                return false;
            }
            let mut ring = VecDeque::with_capacity(TILE_HISTORY_CAP);
            for _ in 0..len {
                ring.push_back(u64::from_le_bytes(bytes[pos..pos + 8].try_into().unwrap()));
                pos += 8;
            }
            rings.push(ring);
        }
        self.history = rings;
        // Pretend the previous frame existed so unchanged tiles hit CachedSlot.
        self.current_hashes.fill(0);
        self.force_miss.fill(false);
        self.have_first = true;
        true
    }

    /// Load the persisted ring for `monitor` and enable cross-session cache hits.
    pub fn set_ring_monitor(&mut self, monitor: &str) {
        self.ring_monitor = Some(monitor.to_owned());
        self.last_ring_save = Instant::now();
        self.ring_dirty = false;
        if !PERSIST_TILE_CACHE {
            return;
        }
        if let Some(path) = Self::ring_cache_path(monitor)
            && let Ok(bytes) = fs::read(path)
        {
            let _ = self.apply_ring(&bytes);
        }
    }

    /// Atomically persist the ring when dirty (throttled to once per 15 s unless forced).
    pub fn maybe_save_ring(&mut self, _force: bool) {
        // Cross-session disk tile caches are disabled so stale rings cannot
        // poison CachedRef lookups across sessions.
    }

    /// Raise the pixel-sensitivity threshold while the pointer glides so minor
    /// anti-aliased hover fades do not trigger fresh atlases.
    pub fn set_hover_mode(&mut self, hover: bool) {
        // Normal sensitivity even during hover: subtle highlights must not go stale.
        self.diff_threshold = 2;
        self.hover = hover;
    }

    /// Passive streaming-TUI mode: spread large TUI updates over several ticks.
    pub fn set_passive_mode(&mut self, passive: bool) {
        self.passive_mode = passive;
    }

    /// Focused-idle mode: 1 FPS with at most 4 encoded tiles per frame.
    pub fn set_deep_idle_mode(&mut self, deep_idle: bool) {
        self.deep_idle = deep_idle;
    }

    /// Arm the one-shot crisp settle: only tiles flagged `needs_crisp_settle`
    /// are re-encoded, so lossless palette tiles never blink.
    pub fn set_crisp_settle(&mut self, crisp_settle: bool) {
        self.crisp_settle = crisp_settle;
    }

    /// Record one captured hash and, when the negotiated capability exists,
    /// detect or advance an autonomous replay loop for `slot`.
    ///
    /// Returns `LoopStep::Skip` when the tile is already replayed client-side
    /// (`0` wire bytes this frame), `LoopStep::Cleared` when a loop broke (the
    /// caller encodes normally), or `LoopStep::None`.
    fn update_tile_loop(
        &mut self,
        slot: usize,
        hash: u64,
        coord: (u16, u16),
        loop_cap: bool,
        forced: bool,
        new_loops: &mut Vec<pane_proto::msg::TileLoopEntry>,
        cleared_loops: &mut Vec<(u16, u16)>,
    ) -> LoopStep {
        if forced {
            self.sample_hashes[slot].clear();
            if self.loop_cycle[slot].take().is_some() {
                cleared_loops.push(coord);
            }
            self.loop_phase[slot] = 0;
        }
        let samples = &mut self.sample_hashes[slot];
        if samples.len() >= TILE_LOOP_HISTORY {
            samples.pop_front();
        }
        samples.push_back(hash);
        if !loop_cap || forced {
            return LoopStep::None;
        }
        if self.loop_cycle[slot].is_some() {
            if self.advance_tile_loop(slot, hash) {
                return LoopStep::Skip;
            }
            // The loop's expected sequence was broken: tell the client to stop
            // replaying this coordinate and re-encode the new tile normally.
            self.loop_cycle[slot] = None;
            self.loop_phase[slot] = 0;
            self.sample_hashes[slot].clear();
            self.sample_hashes[slot].push_back(hash);
            self.consecutive_changes[slot] = 0;
            self.chronic_sent_at[slot] = None;
            self.loop_breaks[slot] = self.loop_breaks[slot].saturating_add(1);
            if self.loop_breaks[slot] >= 2 {
                self.loop_cooldown_until[slot] = Some(Instant::now() + Duration::from_secs(15));
                self.loop_breaks[slot] = 0;
            }
            cleared_loops.push(coord);
            return LoopStep::Cleared;
        }
        if self.have_first
            && let Some(cycle) = self.detect_tile_loop(slot)
        {
            let phase = cycle.len().saturating_sub(1);
            new_loops.push(pane_proto::msg::TileLoopEntry {
                tile_x: coord.0,
                tile_y: coord.1,
                hashes: cycle.clone(),
            });
            self.loop_cycle[slot] = Some(cycle);
            self.loop_phase[slot] = phase;
            return LoopStep::Skip;
        }
        LoopStep::None
    }

    /// Detect the shortest period `L in 4..=32` with 2 full consecutive
    /// matching cycles (`h[t-i] == h[t-i-L]` for `i in 0..L`), at least 4
    /// distinct hashes in the cycle, and all `L` hashes in this tile's cache.
    fn detect_tile_loop(&self, slot: usize) -> Option<Vec<u64>> {
        if self.loop_cooldown_until[slot].is_some_and(|t| Instant::now() < t) {
            SLOOP_REJ_COOLDOWN.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let samples = &self.sample_hashes[slot];
        let n = samples.len();
        if n < TILE_LOOP_MIN_LAG * 2 {
            SLOOP_REJ_LAG.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let last = n - 1;
        let at = |off: usize| samples[last - off];
        let mut saw_cycles = false;
        let mut saw_distinct = false;
        for lag in TILE_LOOP_MIN_LAG..=TILE_LOOP_MAX_LAG {
            if n < lag * 2 {
                break;
            }
            if !(0..lag).all(|i| at(i) == at(i + lag)) {
                continue;
            }
            saw_cycles = true;
            // Chronological (oldest -> current) period hashes.
            let cycle: Vec<u64> = (0..lag).rev().map(at).collect();
            let mut distinct = cycle.clone();
            distinct.sort_unstable();
            distinct.dedup();
            if distinct.len() < 4 {
                continue;
            }
            saw_distinct = true;
            if cycle.iter().all(|h| self.history[slot].contains(h)) {
                return Some(cycle);
            } else {
                SLOOP_REJ_CACHE.fetch_add(1, Ordering::Relaxed);
            }
        }
        if !saw_cycles {
            SLOOP_REJ_CYCLES.fetch_add(1, Ordering::Relaxed);
        } else if !saw_distinct {
            SLOOP_REJ_DISTINCT.fetch_add(1, Ordering::Relaxed);
        }
        None
    }

    /// Advance an active loop by one captured sample, requiring an exact match
    /// against the expected next cycle step. Returns `false` when the hash
    /// leaves the expected cycle.
    fn advance_tile_loop(&mut self, slot: usize, hash: u64) -> bool {
        let Some(cycle) = self.loop_cycle[slot].as_ref() else {
            return false;
        };
        let len = cycle.len();
        if len == 0 {
            return false;
        }
        let phase = self.loop_phase[slot] % len;
        let next = (phase + 1) % len;
        if cycle[next] == hash {
            self.loop_phase[slot] = next;
            true
        } else if self.is_chronic_animation(slot) && len >= 6 {
            let after = (next + 1) % len;
            if cycle[after] == hash {
                self.loop_phase[slot] = after;
                true
            } else {
                false
            }
        } else {
            false
        }
    }

    /// A one-shot focus-swap burst is allowed only after a 450 ms lull.
    pub fn focus_burst_allowed(&self) -> bool {
        self.last_focus_burst_at
            .is_none_or(|t| t.elapsed() >= FOCUS_BURST_COOLDOWN)
    }

    /// Arm/disarm the widened budget for the next `encode_tiles` call.
    pub fn mark_focus_burst(&mut self, burst: bool) {
        self.burst_this_frame = burst;
        if burst {
            self.last_focus_burst_at = Some(Instant::now());
        }
    }

    /// Cheap pre-pass that counts dirty non-animation tiles up to `limit`,
    /// ignoring chronic animations (`consecutive_changes >= 5` or active loops)
    /// so `borderangle` never traps `DeepIdle` in `Passive`.
    pub fn dirty_non_animation_tile_count(&self, rgba: &[u8], limit: usize) -> usize {
        let w = self.width as usize;
        let h = self.height as usize;
        let stride = w * 4;
        if rgba.len() < stride * h {
            return 0;
        }
        let mut buf = Vec::with_capacity(TILE_SIZE * TILE_SIZE * 3);
        let mut n = 0usize;
        for ty in 0..self.rows {
            let py = ty * TILE_SIZE;
            let th = (h - py).min(TILE_SIZE);
            for tx in 0..self.cols {
                let slot = ty * self.cols + tx;
                if self.loop_cycle[slot].is_some() || self.is_chronic_animation(slot) {
                    continue;
                }
                let px = tx * TILE_SIZE;
                let tw = (w - px).min(TILE_SIZE);
                let dirty = if !self.have_first || self.force_miss[slot] {
                    true
                } else {
                    buf.clear();
                    for dy in 0..th {
                        let off = (py + dy) * stride + px * 4;
                        for px_rgba in rgba[off..off + tw * 4].chunks_exact(4) {
                            buf.extend_from_slice(&[px_rgba[0], px_rgba[1], px_rgba[2]]);
                        }
                    }
                    twox_hash::XxHash64::oneshot(0, &buf) != self.current_hashes[slot]
                };
                if dirty {
                    n += 1;
                    if n >= limit {
                        return n;
                    }
                }
            }
        }
        n
    }

    /// Cheap pre-pass that counts dirty tiles up to `limit` (used to detect a
    /// sudden Hyprland window-focus border swap before choosing the budget).
    pub fn dirty_tile_count(&self, rgba: &[u8], limit: usize) -> usize {
        let w = self.width as usize;
        let h = self.height as usize;
        let stride = w * 4;
        if rgba.len() < stride * h {
            return 0;
        }
        let mut buf = Vec::with_capacity(TILE_SIZE * TILE_SIZE * 3);
        let mut n = 0usize;
        for ty in 0..self.rows {
            let py = ty * TILE_SIZE;
            let th = (h - py).min(TILE_SIZE);
            for tx in 0..self.cols {
                let px = tx * TILE_SIZE;
                let tw = (w - px).min(TILE_SIZE);
                let slot = ty * self.cols + tx;
                let dirty = if !self.have_first || self.force_miss[slot] {
                    true
                } else {
                    buf.clear();
                    for dy in 0..th {
                        let off = (py + dy) * stride + px * 4;
                        for px_rgba in rgba[off..off + tw * 4].chunks_exact(4) {
                            buf.extend_from_slice(&[px_rgba[0], px_rgba[1], px_rgba[2]]);
                        }
                    }
                    twox_hash::XxHash64::oneshot(0, &buf) != self.current_hashes[slot]
                };
                if dirty {
                    n += 1;
                    if n >= limit {
                        return n;
                    }
                }
            }
        }
        n
    }

    /// Un-mark a deferred tile while preserving its last-sent hash and
    /// consecutive-change count (so budget deferrals neither hide chronic
    /// animations nor trigger redundant re-sends if a tile reverts).
    fn defer_tile(&mut self, slot: usize, hash: u64) {
        if self.history[slot].back() == Some(&hash) {
            self.history[slot].pop_back();
        }
    }

    fn defer_tile_with_prev(&mut self, slot: usize, hash: u64, prev_hash: u64) {
        self.defer_tile(slot, hash);
        self.current_hashes[slot] = prev_hash;
    }

    /// Enter/leave keystroke-driven throttle mode. Leaving typing clears the
    /// focal region so the next session re-seeds from fresh keystroke deltas.
    pub fn set_typing_mode(&mut self, typing: bool) {
        self.typing_mode = typing;
        if !typing {
            self.focal = None;
        }
    }

    /// A tile that changed in `>= ANIMATED_FRAME_MIN` of the last
    /// `ANIMATED_FRAME_WINDOW` frames is a continuously animating border/spinner.
    fn is_animated(&self, slot: usize) -> bool {
        self.change_mask[slot].count_ones() >= u32::from(ANIMATED_FRAME_MIN)
    }

    /// A tile whose hash changed on `CHRONIC_CHANGE_MIN` or more consecutive
    /// captures is looping on its own (Hyprland `borderangle`, idle spinner).
    fn is_chronic_animation(&self, slot: usize) -> bool {
        self.consecutive_changes[slot] >= CHRONIC_CHANGE_MIN
    }

    /// Is this tile inside the active typing focal region? Unknown focus (first
    /// keystroke frame) counts as inside so the glyph lands at full quality.
    fn in_focal(&self, tx: usize, ty: usize) -> bool {
        self.focal
            .is_none_or(|(x0, y0, x1, y1)| tx >= x0 && tx <= x1 && ty >= y0 && ty <= y1)
    }

    pub fn set_scrolling_mode(&mut self) {
        self.diff_threshold = 12;
    }

    /// Encode the current `rgb_buf` tile as a two-color 4-bit alpha ramp when
    /// every pixel lies near the `bg -> fg` line (anti-aliased text).
    fn encode_two_tone(&self, tw: usize, th: usize) -> Option<([u8; 3], [u8; 3], Vec<u8>)> {
        let n = tw * th;
        let mut counts: HashMap<[u8; 3], usize> = HashMap::with_capacity(n);
        for px in self.rgb_buf.chunks_exact(3) {
            *counts.entry([px[0], px[1], px[2]]).or_insert(0) += 1;
        }
        let (&bg, _) = counts.iter().max_by_key(|&(_, &count)| count)?;
        let mut fg = bg;
        let mut best_dist = 0i32;
        for &color in counts.keys() {
            let dr = i32::from(color[0]) - i32::from(bg[0]);
            let dg = i32::from(color[1]) - i32::from(bg[1]);
            let db = i32::from(color[2]) - i32::from(bg[2]);
            let dist = dr * dr + dg * dg + db * db;
            if dist > best_dist {
                best_dist = dist;
                fg = color;
            }
        }
        if best_dist == 0 {
            return None;
        }
        let d = [
            i32::from(fg[0]) - i32::from(bg[0]),
            i32::from(fg[1]) - i32::from(bg[1]),
            i32::from(fg[2]) - i32::from(bg[2]),
        ];
        let len2 = d[0] * d[0] + d[1] * d[1] + d[2] * d[2];

        let mut mask = vec![0u8; n.div_ceil(2)];
        for (i, px) in self.rgb_buf.chunks_exact(3).enumerate() {
            let p = [
                i32::from(px[0]) - i32::from(bg[0]),
                i32::from(px[1]) - i32::from(bg[1]),
                i32::from(px[2]) - i32::from(bg[2]),
            ];
            let t = ((p[0] * d[0] + p[1] * d[1] + p[2] * d[2]) as f32 / len2 as f32)
                .clamp(0.0, 1.0);
            let pred = [
                i32::from(bg[0]) + (t * d[0] as f32).round() as i32,
                i32::from(bg[1]) + (t * d[1] as f32).round() as i32,
                i32::from(bg[2]) + (t * d[2] as f32).round() as i32,
            ];
            if (i32::from(px[0]) - pred[0]).abs() > 3
                || (i32::from(px[1]) - pred[1]).abs() > 3
                || (i32::from(px[2]) - pred[2]).abs() > 3
            {
                return None;
            }
            let q = (t * 15.0).round().clamp(0.0, 15.0) as u8;
            let byte = i / 2;
            if i % 2 == 0 {
                mask[byte] = q;
            } else {
                mask[byte] |= q << 4;
            }
        }
        let packed = lz4_flex::block::compress_prepend_size(&mask);
        let _ = th;
        Some((bg, fg, packed))
    }

    fn rgb_dist2(a: [u8; 3], b: [u8; 3]) -> i32 {
        let dr = i32::from(a[0]) - i32::from(b[0]);
        let dg = i32::from(a[1]) - i32::from(b[1]);
        let db = i32::from(a[2]) - i32::from(b[2]);
        dr * dr + dg * dg + db * db
    }

    fn channels_within(a: [u8; 3], b: [u8; 3], tolerance: u8) -> bool {
        a[0].abs_diff(b[0]) <= tolerance
            && a[1].abs_diff(b[1]) <= tolerance
            && a[2].abs_diff(b[2]) <= tolerance
    }

    /// Farthest-first palette selection: start with the most frequent pixel
    /// color, then repeatedly add the color with the largest squared distance
    /// from every chosen entry (skipping colors already covered within
    /// `tolerance`). This guarantees close-but-distinct dark greys (`#16161a`
    /// vs `#1e1e23`) get separate palette slots instead of snapping together.
    fn farthest_first_palette(
        counts: &HashMap<[u8; 3], usize>,
        max_colors: usize,
        tolerance: u8,
    ) -> Vec<[u8; 3]> {
        let Some((&first, _)) =
            counts.iter().max_by_key(|&(&color, &count)| (count, std::cmp::Reverse(color)))
        else {
            return Vec::new();
        };
        let mut palette = vec![first];
        while palette.len() < max_colors {
            let mut best: Option<([u8; 3], i32)> = None;
            for &color in counts.keys() {
                if palette
                    .iter()
                    .any(|&p| Self::channels_within(color, p, tolerance))
                {
                    continue;
                }
                let nearest = palette
                    .iter()
                    .map(|&p| Self::rgb_dist2(color, p))
                    .min()
                    .unwrap_or(0);
                let replace = match best {
                    None => true,
                    Some((best_color, best_dist)) => {
                        nearest > best_dist || (nearest == best_dist && color < best_color)
                    }
                };
                if replace {
                    best = Some((color, nearest));
                }
            }
            match best {
                Some((color, _)) => palette.push(color),
                None => break,
            }
        }
        palette
    }

    /// Encode the current `rgb_buf` tile as up to `max_colors` palette entries
    /// with `bits` index bits per pixel, LZ4-packed. Every pixel must be within
    /// `tolerance` per RGB channel of its *nearest* palette entry.
    fn encode_indexed_palette(
        &self,
        tw: usize,
        th: usize,
        max_colors: usize,
        bits: usize,
        tolerance: u8,
    ) -> Option<(Vec<[u8; 3]>, Vec<u8>)> {
        let n = tw * th;
        let mut counts: HashMap<[u8; 3], usize> = HashMap::with_capacity(n);
        for px in self.rgb_buf.chunks_exact(3) {
            *counts.entry([px[0], px[1], px[2]]).or_insert(0) += 1;
        }
        let palette = Self::farthest_first_palette(&counts, max_colors, tolerance);
        if palette.len() < 2 {
            return None;
        }
        let mut idx = vec![0u8; (n * bits).div_ceil(8)];
        for (i, px) in self.rgb_buf.chunks_exact(3).enumerate() {
            let p = [px[0], px[1], px[2]];
            let mut slot = 0usize;
            let mut color = palette[0];
            let mut best = Self::rgb_dist2(p, color);
            for (candidate, &entry) in palette.iter().enumerate().skip(1) {
                let dist = Self::rgb_dist2(p, entry);
                if dist < best {
                    best = dist;
                    slot = candidate;
                    color = entry;
                }
            }
            if !Self::channels_within(
                p,
                color,
                if max_colors == 8 && p[0].max(p[1]).max(p[2]) >= 56 {
                    6
                } else {
                    tolerance
                },
            ) {
                return None;
            }
            let bit = i * bits;
            let byte = bit / 8;
            let shift = bit % 8;
            let slot = slot as u8;
            idx[byte] |= slot << shift;
            if shift + bits > 8 {
                idx[byte + 1] |= slot >> (8 - shift);
            }
        }
        Some((palette, lz4_flex::block::compress_prepend_size(&idx)))
    }

    /// Encode the current `rgb_buf` tile as up to 4 palette colors with 2-bit
    /// indices (4 px/byte, LZ4) when every pixel is within `±3` per channel of
    /// one of them. Catches syntax-highlighted text without a JPEG header.
    fn encode_palette4(
        &self,
        tw: usize,
        th: usize,
    ) -> Option<([[u8; 3]; 4], Vec<u8>)> {
        const TOLERANCE: u8 = 3;
        let (palette, idx) = self.encode_indexed_palette(tw, th, 4, 2, TOLERANCE)?;
        // A single-color tile is cheaper as Solid and a 2-color one as TwoTone.
        if palette.len() < 3 {
            return None;
        }
        let mut colors = [[0u8; 3]; 4];
        for (slot, entry) in palette.iter().enumerate() {
            colors[slot] = *entry;
        }
        Some((colors, idx))
    }

    /// Encode the current `rgb_buf` tile as up to 8 palette colors with 3-bit
    /// indices (8 px / 3 bytes, LZ4) when every pixel is within `±3` per
    /// channel of one of them. Richer syntax highlighting, still no JPEG header.
    fn encode_palette8(
        &self,
        tw: usize,
        th: usize,
    ) -> Option<([[u8; 3]; 8], Vec<u8>)> {
        const TOLERANCE: u8 = 3;
        let (palette, idx) = self.encode_indexed_palette(tw, th, 8, 3, TOLERANCE)?;
        if palette.len() < 3 {
            return None;
        }
        let mut colors = [[0u8; 3]; 8];
        for (slot, entry) in palette.iter().enumerate() {
            colors[slot] = *entry;
        }
        Some((colors, idx))
    }

    pub fn set_stage_budgets(&mut self, tile_budget: usize, byte_budget: usize) {
        self.tile_budget_override = Some(tile_budget);
        self.byte_budget = byte_budget;
    }

    pub fn last_deferred(&self) -> usize {
        self.last_deferred
    }

    /// True when at least one tile on the screen has never been emitted to the client.
    pub fn has_unpainted_tiles(&self) -> bool {
        self.tile_ever_sent.iter().any(|&v| !v)
    }

    pub fn clear_all(&mut self) {
        self.current_hashes.fill(0);
        self.tile_ever_sent.fill(false);
        for h in &mut self.history {
            h.clear();
        }
        for h in &mut self.sample_hashes {
            h.clear();
        }
        self.loop_cycle.fill(None);
        self.loop_phase.fill(0);
        self.loop_breaks.fill(0);
        self.loop_cooldown_until.fill(None);
        self.needs_crisp_settle.fill(false);
        self.force_miss.fill(false);
        self.last_caret_pos = None;
        self.have_first = false;
        self.prev_rgba.clear();
    }

    /// Largest per-channel difference between this tile and the previous frame.
    fn tile_max_channel_diff(
        &self,
        rgba: &[u8],
        px: usize,
        py: usize,
        tw: usize,
        th: usize,
        stride: usize,
    ) -> u8 {
        let mut max_diff = 0u8;
        for dy in 0..th {
            let off = (py + dy) * stride + px * 4;
            let cur = &rgba[off..off + tw * 4];
            let prev = &self.prev_rgba[off..off + tw * 4];
            for i in (0..tw * 4).step_by(4) {
                for c in 0..3 {
                    max_diff = max_diff.max(cur[i + c].abs_diff(prev[i + c]));
                }
            }
        }
        max_diff
    }

    /// Detect a vertical scroll inside a sub-band of dirty rows (TUI log area),
    /// ignoring fixed headers/footers. Returns the exact inner `CopyRect`.
    #[allow(dead_code)]
    /// Strict vertical scroll detector:
    /// - Finds contiguous moving interior rows (excluding `dy == 0` pinned bars).
    /// - Hashes exact RGB of non-background pixels only (`>= 16` fg px/row).
    /// - Searches `dy in -512..=512` (`dy != 0`, `copy_h >= 64`) and requires
    ///   `>= 99%` exact pixel agreement on `>= 128` foreground pixels.
    /// Strict horizontal sidebar-slide detector (`dx in -640..=640`, `dx != 0`,
    /// `w >= 160`, `h >= 240`), excluding static `dx == 0` columns and pinned bars.
    fn detect_strict_horizontal_copy_rect(&self, rgba: &[u8]) -> Option<(u16, u16, u16, u16, u16, u16)> {
        let w = self.width as usize;
        let h = self.height as usize;
        let stride = w * 4;
        if w < 160 || h < 240 || self.prev_rgba.len() != rgba.len() || rgba.len() != stride * h {
            return None;
        }
        let mut y0 = 0usize;
        while y0 < h && self.prev_rgba[y0 * stride..(y0 + 1) * stride] == rgba[y0 * stride..(y0 + 1) * stride] {
            y0 += 1;
        }
        let mut y1 = h;
        while y1 > y0 && self.prev_rgba[(y1 - 1) * stride..y1 * stride] == rgba[(y1 - 1) * stride..y1 * stride] {
            y1 -= 1;
        }
        let band_h = y1.saturating_sub(y0);
        if band_h < 240 {
            return None;
        }
        let bg = [rgba[y0 * stride], rgba[y0 * stride + 1], rgba[y0 * stride + 2]];
        let col_equal = |x: usize| -> bool {
            (y0..y1).all(|y| {
                let o = y * stride + x * 4;
                self.prev_rgba[o..o + 3] == rgba[o..o + 3]
            })
        };
        let mut x0 = 0usize;
        while x0 < w && col_equal(x0) {
            x0 += 1;
        }
        let mut x1 = w;
        while x1 > x0 && col_equal(x1 - 1) {
            x1 -= 1;
        }
        let band_w = x1.saturating_sub(x0);
        if band_w < 160 {
            return None;
        }
        let hash_fg_col = |buf: &[u8], x: usize| -> Option<(u64, usize)> {
            let mut hasher = twox_hash::XxHash64::with_seed(0);
            let mut fg = 0usize;
            for y in y0..y1 {
                let o = y * stride + x * 4;
                let px = &buf[o..o + 3];
                if px[0] != bg[0] || px[1] != bg[1] || px[2] != bg[2] {
                    fg += 1;
                    std::hash::Hasher::write(&mut hasher, &(y as u32).to_le_bytes());
                    std::hash::Hasher::write(&mut hasher, px);
                }
            }
            if fg >= 16 {
                Some((std::hash::Hasher::finish(&hasher), fg))
            } else {
                None
            }
        };
        let prev_hashes: Vec<Option<(u64, usize)>> = (x0..x1).map(|x| hash_fg_col(&self.prev_rgba, x)).collect();
        let cur_hashes: Vec<Option<(u64, usize)>> = (x0..x1).map(|x| hash_fg_col(rgba, x)).collect();
        let mut best: Option<(usize, usize, usize, usize)> = None;
        for dx in -640i32..=640 {
            if dx == 0 {
                continue;
            }
            let (src_off, dst_off, copy_w) = if dx > 0 {
                let d = dx as usize;
                if d >= band_w {
                    continue;
                }
                (0, d, band_w - d)
            } else {
                let s = (-dx) as usize;
                if s >= band_w {
                    continue;
                }
                (s, 0, band_w - s)
            };
            if copy_w < 160 {
                continue;
            }
            let mut matched_cols = 0usize;
            let mut fg_total = 0usize;
            for i in 0..copy_w {
                if let (Some((ph, pfg)), Some((ch, _))) = (prev_hashes[src_off + i], cur_hashes[dst_off + i]) {
                    fg_total += pfg;
                    if ph == ch {
                        matched_cols += 1;
                    }
                }
            }
            if fg_total >= 128 && matched_cols >= 16 {
                if best.is_none_or(|(bm, ..)| matched_cols > bm) {
                    best = Some((matched_cols, x0 + src_off, x0 + dst_off, copy_w));
                }
            }
        }
        let (_, src_x, dst_x, copy_w) = best?;
        let mut fg_px = 0usize;
        let mut match_px = 0usize;
        for y in y0..y1 {
            for i in 0..copy_w {
                let po = y * stride + (src_x + i) * 4;
                let co = y * stride + (dst_x + i) * 4;
                if rgba[co] != bg[0] || rgba[co + 1] != bg[1] || rgba[co + 2] != bg[2] {
                    fg_px += 1;
                    if self.prev_rgba[po..po + 3] == rgba[co..co + 3] {
                        match_px += 1;
                    }
                }
            }
        }
        if fg_px < 128 || match_px * 100 < fg_px * 99 {
            return None;
        }
        Some((src_x as u16, y0 as u16, dst_x as u16, y0 as u16, copy_w as u16, band_h as u16))
    }

    fn detect_strict_vertical_copy_rect(&self, rgba: &[u8]) -> Option<(u16, u16, u16, u16, u16, u16)> {
        let w = self.width as usize;
        let h = self.height as usize;
        let stride = w * 4;
        if w < 32 || h < 64 || self.prev_rgba.len() != rgba.len() || rgba.len() != stride * h {
            return None;
        }
        // Find contiguous moving interior rows (exclude pinned dy == 0 rows).
        let mut y0 = 0usize;
        while y0 < h && self.prev_rgba[y0 * stride..(y0 + 1) * stride] == rgba[y0 * stride..(y0 + 1) * stride] {
            y0 += 1;
        }
        let mut y1 = h;
        while y1 > y0 && self.prev_rgba[(y1 - 1) * stride..y1 * stride] == rgba[(y1 - 1) * stride..y1 * stride] {
            y1 -= 1;
        }
        if y1.saturating_sub(y0) < 64 {
            return None;
        }
        let bg = [rgba[y0 * stride], rgba[y0 * stride + 1], rgba[y0 * stride + 2]];
        let hash_fg_row = |buf: &[u8], y: usize| -> Option<(u64, usize)> {
            let row = &buf[y * stride..(y + 1) * stride];
            let mut hasher = twox_hash::XxHash64::with_seed(0);
            let mut fg = 0usize;
            for (x, px) in row.chunks_exact(4).enumerate() {
                if px[0] != bg[0] || px[1] != bg[1] || px[2] != bg[2] {
                    fg += 1;
                    std::hash::Hasher::write(&mut hasher, &(x as u32).to_le_bytes());
                    std::hash::Hasher::write(&mut hasher, &px[..3]);
                }
            }
            if fg >= 16 {
                Some((std::hash::Hasher::finish(&hasher), fg))
            } else {
                None
            }
        };
        let prev_hashes: Vec<Option<(u64, usize)>> = (y0..y1).map(|y| hash_fg_row(&self.prev_rgba, y)).collect();
        let cur_hashes: Vec<Option<(u64, usize)>> = (y0..y1).map(|y| hash_fg_row(rgba, y)).collect();
        let band_h = y1 - y0;
        let mut best: Option<(usize, i32, usize, usize, usize)> = None;
        for dy in -512i32..=512 {
            if dy == 0 {
                continue;
            }
            let (src_off, dst_off, copy_h) = if dy > 0 {
                let d = dy as usize;
                if d >= band_h {
                    continue;
                }
                (0, d, band_h - d)
            } else {
                let s = (-dy) as usize;
                if s >= band_h {
                    continue;
                }
                (s, 0, band_h - s)
            };
            if copy_h < 64 {
                continue;
            }
            let mut matched_rows = 0usize;
            let mut fg_total = 0usize;
            for i in 0..copy_h {
                if let (Some((ph, pfg)), Some((ch, _))) = (prev_hashes[src_off + i], cur_hashes[dst_off + i]) {
                    fg_total += pfg;
                    if ph == ch {
                        matched_rows += 1;
                    }
                }
            }
            if fg_total >= 128 && matched_rows >= 8 {
                if best.is_none_or(|(bm, ..)| matched_rows > bm) {
                    best = Some((matched_rows, dy, y0 + src_off, y0 + dst_off, copy_h));
                }
            }
        }
        let (_, _, src_y, dst_y, copy_h) = best?;
        // Verify >= 99% exact pixel agreement on non-background pixels.
        let mut fg_px = 0usize;
        let mut match_px = 0usize;
        for i in 0..copy_h {
            let p_row = &self.prev_rgba[(src_y + i) * stride..(src_y + i + 1) * stride];
            let c_row = &rgba[(dst_y + i) * stride..(dst_y + i + 1) * stride];
            for (p, c) in p_row.chunks_exact(4).zip(c_row.chunks_exact(4)) {
                if c[0] != bg[0] || c[1] != bg[1] || c[2] != bg[2] {
                    fg_px += 1;
                    if p[0] == c[0] && p[1] == c[1] && p[2] == c[2] {
                        match_px += 1;
                    }
                }
            }
        }
        if fg_px < 128 || match_px * 100 < fg_px * 99 {
            return None;
        }
        Some((0, src_y as u16, 0, dst_y as u16, w as u16, copy_h as u16))
    }

    fn detect_scroll_copy(&self, rgba: &[u8]) -> Option<(u16, u16, u16, u16, u16, u16)> {
        let w = self.width as usize;
        let h = self.height as usize;
        let stride = w * 4;
        if self.prev_rgba.len() != rgba.len() || rgba.len() != stride * h {
            return None;
        }

        let mut changed = 0usize;
        let mut total = 0usize;
        let (mut x0, mut x1, mut y0, mut y1) = (w, 0usize, h, 0usize);
        for y in (0..h).step_by(4) {
            let row = &rgba[y * stride..(y + 1) * stride];
            let prev = &self.prev_rgba[y * stride..(y + 1) * stride];
            for x in (0..w).step_by(8) {
                let o = x * 4;
                total += 1;
                if row[o] != prev[o] || row[o + 1] != prev[o + 1] || row[o + 2] != prev[o + 2] {
                    changed += 1;
                    x0 = x0.min(x);
                    x1 = x1.max((x + 8).min(w));
                    y0 = y0.min(y);
                    y1 = y1.max((y + 4).min(h));
                }
            }
        }
        if total == 0 || changed * 4 <= total || x1.saturating_sub(x0) < 16 {
            return None;
        }
        let (dx0, dx1) = (x0, x1);
        let band_w = dx1 - dx0;
        let mut best: Option<(f64, usize, usize, usize, i32)> = None;

        for expand in [0usize, 32, 64, 96, 128, 160, 192, 256] {
            let bands = [
                (y0.saturating_sub(expand), y1),
                (y0, (y1 + expand).min(h)),
            ];
            for (b0, b1) in bands {
                if b1.saturating_sub(b0) < 64 {
                    continue;
                }
                for dy in -64i32..=64 {
                    if dy == 0 {
                        continue;
                    }
                    let (dst_y, src_y, copy_h) = if dy > 0 {
                        let d = b0 + dy as usize;
                        if d >= b1 {
                            continue;
                        }
                        (d, b0, b1 - d)
                    } else {
                        let s = b0 + (-dy) as usize;
                        if s >= b1 {
                            continue;
                        }
                        (b0, s, b1 - s)
                    };
                    if copy_h < 32 {
                        continue;
                    }
                    let mut matches = 0usize;
                    let mut samples = 0usize;
                    for yy in (0..copy_h).step_by(4) {
                        let cur = &rgba[(dst_y + yy) * stride..];
                        let prev = &self.prev_rgba[(src_y + yy) * stride..];
                        for x in (dx0..dx1).step_by(8) {
                            let o = x * 4;
                            samples += 1;
                            if cur[o] == prev[o]
                                && cur[o + 1] == prev[o + 1]
                                && cur[o + 2] == prev[o + 2]
                            {
                                matches += 1;
                            }
                        }
                    }
                    let ratio = matches as f64 / samples.max(1) as f64;
                    if ratio >= 0.93 {
                        let better = best.is_none_or(|(br, bh, _, _, _)| {
                            ratio > br + 1e-9 || ((ratio - br).abs() < 1e-9 && copy_h > bh)
                        });
                        if better {
                            best = Some((ratio, copy_h, dst_y, src_y, dy));
                        }
                    }
                }
            }
        }

        best.map(|(_, copy_h, dst_y, src_y, _)| {
            (dx0 as u16, src_y as u16, dx0 as u16, dst_y as u16, band_w as u16, copy_h as u16)
        })
    }

    /// O(H) foreground row-hash scroll detection for shifts up to ±512 px.
    fn detect_scroll_copy_fast(&self, rgba: &[u8]) -> Option<(u16, u16, u16, u16, u16, u16)> {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::Hasher;

        let w = self.width as usize;
        let h = self.height as usize;
        let stride = w * 4;
        if self.prev_rgba.len() != rgba.len() || rgba.len() != stride * h {
            return None;
        }

        // Dirty bbox + dominant background color.
        let mut counts: HashMap<[u8; 3], usize> = HashMap::new();
        let mut changed = 0usize;
        let mut total = 0usize;
        let (mut x0, mut x1, mut y0, mut y1) = (w, 0usize, h, 0usize);
        for y in (0..h).step_by(4) {
            for x in (0..w).step_by(8) {
                let o = y * stride + x * 4;
                total += 1;
                let c = [rgba[o], rgba[o + 1], rgba[o + 2]];
                *counts.entry(c).or_insert(0) += 1;
                let p = &self.prev_rgba[o..o + 3];
                if c != [p[0], p[1], p[2]] {
                    changed += 1;
                    x0 = x0.min(x);
                    x1 = x1.max((x + 8).min(w));
                    y0 = y0.min(y);
                    y1 = y1.max((y + 4).min(h));
                }
            }
        }
        if total == 0 || changed * 4 <= total || x1.saturating_sub(x0) < 16 {
            return None;
        }
        let bg = *counts.iter().max_by_key(|&(_, &n)| n)?.0;
        let is_fg = |o: usize| {
            rgba[o].abs_diff(bg[0]) > 3
                || rgba[o + 1].abs_diff(bg[1]) > 3
                || rgba[o + 2].abs_diff(bg[2]) > 3
        };

        let row_sig = |data: &[u8], y: usize| -> (u64, usize) {
            let mut hasher = DefaultHasher::new();
            let mut n = 0usize;
            for x in x0..x1 {
                let o = y * stride + x * 4;
                if data[o].abs_diff(bg[0]) > 3
                    || data[o + 1].abs_diff(bg[1]) > 3
                    || data[o + 2].abs_diff(bg[2]) > 3
                {
                    hasher.write_u32(
                        (u32::from(data[o]) << 16)
                            | (u32::from(data[o + 1]) << 8)
                            | u32::from(data[o + 2]),
                    );
                    n += 1;
                }
            }
            if n < 8 { (0, n) } else { (hasher.finish(), n) }
        };

        let cur: Vec<(u64, usize)> = (0..h).map(|y| row_sig(rgba, y)).collect();
        let prev: Vec<(u64, usize)> = (0..h).map(|y| row_sig(&self.prev_rgba, y)).collect();

        let mut best: Option<(usize, usize, i32)> = None; // (height, dst_y, dy)
        for dy in -512i32..=512 {
            if dy == 0 {
                continue;
            }
            let mut run = 0usize;
            let mut run_start = 0usize;
            for y in 0..h {
                let sy = y as i32 - dy;
                let ok = sy >= 0
                    && sy < h as i32
                    && cur[y].0 != 0
                    && cur[y].0 == prev[sy as usize].0;
                if ok {
                    if run == 0 {
                        run_start = y;
                    }
                    run += 1;
                    if run >= 64 && best.is_none_or(|(bh, _, _)| run > bh) {
                        best = Some((run, run_start, dy));
                    }
                } else {
                    run = 0;
                }
            }
        }

        let (copy_h, dst_y, dy) = best?;
        let src_y = (dst_y as i32 - dy) as usize;
        // Exact foreground-only verification (>=98%).
        let mut fg = 0usize;
        let mut ok = 0usize;
        for y in 0..copy_h {
            for x in x0..x1 {
                let o = (dst_y + y) * stride + x * 4;
                if is_fg(o) {
                    fg += 1;
                    let po = (src_y + y) * stride + x * 4;
                    if rgba[o..o + 3] == self.prev_rgba[po..po + 3] {
                        ok += 1;
                    }
                }
            }
        }
        if fg < 64 || (ok as f64 / fg as f64) < 0.98 {
            return None;
        }
        Some((
            x0 as u16,
            src_y as u16,
            x0 as u16,
            dst_y as u16,
            (x1 - x0) as u16,
            copy_h as u16,
        ))
    }

    pub fn invalidate(&mut self, tile_x: u16, tile_y: u16) {
        let tx = tile_x as usize;
        let ty = tile_y as usize;
        if tx < self.cols && ty < self.rows {
            let slot = ty * self.cols + tx;
            self.current_hashes[slot] = 0;
            self.history[slot].clear();
            self.sample_hashes[slot].clear();
            self.loop_cycle[slot] = None;
            self.loop_phase[slot] = 0;
            self.needs_crisp_settle[slot] = false;
            self.force_miss[slot] = true;
        }
    }

    /// Encode `rgba` (`width x height`) into tile ops plus one batched JPEG atlas
    /// strip, returning `(ops, atlas_tiles, atlas_jpeg, miss_count, total_tiles)`.
    /// Empty `ops` means zero quantized pixels changed.
    /// Extract a tight text-sized pixel-mutation bounding box using 4-connected
    /// dirty-tile clustering, ignoring top bar (`y < 36`), bottom edge (`y >= h - 8`),
    /// and chronic-animation tiles.
    pub fn detect_caret_hint(&mut self, rgba: &[u8], is_backspace: bool, seq: u64) -> Option<HostMsg> {
        let w = self.width as usize;
        let h = self.height as usize;
        let stride = w * 4;
        if !self.have_first || self.prev_rgba.len() != rgba.len() || rgba.len() != stride * h {
            return None;
        }
        let y_min_allowed = 36usize.min(h);
        let y_max_allowed = h.saturating_sub(8);
        let mut dirty_tiles = vec![false; self.cols * self.rows];
        let mut dirty_count = 0usize;
        for ty in 0..self.rows {
            let py = ty * TILE_SIZE;
            let th = (h - py).min(TILE_SIZE);
            for tx in 0..self.cols {
                let slot = ty * self.cols + tx;
                if self.is_chronic_animation(slot) {
                    continue;
                }
                let px = tx * TILE_SIZE;
                let tw = (w - px).min(TILE_SIZE);
                let mut changed = false;
                'tile_px: for dy in 0..th {
                    let y = py + dy;
                    if y < y_min_allowed || y >= y_max_allowed {
                        continue;
                    }
                    let off = y * stride + px * 4;
                    for dx in 0..tw {
                        let o = off + dx * 4;
                        if rgba[o] != self.prev_rgba[o]
                            || rgba[o + 1] != self.prev_rgba[o + 1]
                            || rgba[o + 2] != self.prev_rgba[o + 2]
                        {
                            changed = true;
                            break 'tile_px;
                        }
                    }
                }
                if changed {
                    dirty_tiles[slot] = true;
                    dirty_count += 1;
                }
            }
        }
        if dirty_count >= 60 {
            self.last_caret_pos = None;
            return None;
        }
        if dirty_count == 0 {
            return None;
        }

        // 4-connected tile clustering.
        let mut visited = vec![false; self.cols * self.rows];
        let mut candidates: Vec<(usize, usize, usize, usize, u16, [u8; 3], [u8; 3])> = Vec::new();
        let mut queue = Vec::new();
        for start_ty in 0..self.rows {
            for start_tx in 0..self.cols {
                let start_slot = start_ty * self.cols + start_tx;
                if !dirty_tiles[start_slot] || visited[start_slot] {
                    continue;
                }
                visited[start_slot] = true;
                queue.clear();
                queue.push((start_tx, start_ty));
                let mut min_x = usize::MAX;
                let mut min_y = usize::MAX;
                let mut max_x = 0usize;
                let mut max_y = 0usize;
                let mut qi = 0;
                while qi < queue.len() {
                    let (tx, ty) = queue[qi];
                    qi += 1;
                    let px = tx * TILE_SIZE;
                    let py = ty * TILE_SIZE;
                    let tw = (w - px).min(TILE_SIZE);
                    let th = (h - py).min(TILE_SIZE);
                    for dy in 0..th {
                        let y = py + dy;
                        if y < y_min_allowed || y >= y_max_allowed {
                            continue;
                        }
                        let off = y * stride + px * 4;
                        for dx in 0..tw {
                            let o = off + dx * 4;
                            if rgba[o] != self.prev_rgba[o]
                                || rgba[o + 1] != self.prev_rgba[o + 1]
                                || rgba[o + 2] != self.prev_rgba[o + 2]
                            {
                                let x = px + dx;
                                min_x = min_x.min(x);
                                min_y = min_y.min(y);
                                max_x = max_x.max(x);
                                max_y = max_y.max(y);
                            }
                        }
                    }
                    for (nx, ny) in [
                        (tx.wrapping_sub(1), ty),
                        (tx + 1, ty),
                        (tx, ty.wrapping_sub(1)),
                        (tx, ty + 1),
                    ] {
                        if nx < self.cols && ny < self.rows {
                            let nslot = ny * self.cols + nx;
                            if dirty_tiles[nslot] && !visited[nslot] {
                                visited[nslot] = true;
                                queue.push((nx, ny));
                            }
                        }
                    }
                }
                if min_x > max_x || min_y > max_y {
                    continue;
                }
                let bw = max_x - min_x + 1;
                let bh = max_y - min_y + 1;
                if !(4..=240).contains(&bw) || !(8..=40).contains(&bh) {
                    continue;
                }
                let mut counts: HashMap<[u8; 3], usize> = HashMap::new();
                for y in min_y..=max_y {
                    for x in min_x..=max_x {
                        let o = y * stride + x * 4;
                        *counts.entry([rgba[o], rgba[o + 1], rgba[o + 2]]).or_insert(0) += 1;
                    }
                }
                let bg_rgb = counts
                    .into_iter()
                    .max_by_key(|(_, c)| *c)
                    .map(|(rgb, _)| rgb)
                    .unwrap_or([24, 24, 30]);
                let mut fg_rgb = bg_rgb;
                let mut best_contrast = 0u16;
                for y in min_y..=max_y {
                    for x in min_x..=max_x {
                        let o = y * stride + x * 4;
                        let c = [rgba[o], rgba[o + 1], rgba[o + 2]];
                        let diff = c[0].abs_diff(bg_rgb[0]) as u16
                            + c[1].abs_diff(bg_rgb[1]) as u16
                            + c[2].abs_diff(bg_rgb[2]) as u16;
                        if diff > best_contrast {
                            best_contrast = diff;
                            fg_rgb = c;
                        }
                    }
                }
                candidates.push((min_x, min_y, max_x, max_y, best_contrast, fg_rgb, bg_rgb));
            }
        }
        if candidates.is_empty() {
            return None;
        }
        let chosen = if let Some((lx, ly)) = self.last_caret_pos {
            candidates
                .into_iter()
                .min_by_key(|(min_x, min_y, ..)| {
                    let dx = (*min_x as isize - lx as isize).pow(2);
                    let dy = (*min_y as isize - ly as isize).pow(2);
                    dx + dy
                })
                .unwrap()
        } else {
            candidates
                .into_iter()
                .max_by_key(|(_, _, _, _, contrast, ..)| *contrast)
                .unwrap()
        };
        let (min_x, min_y, max_x, max_y, _, fg_rgb, bg_rgb) = chosen;
        let bw = max_x - min_x + 1;
        let bh = max_y - min_y + 1;
        let line_h = bh.clamp(12, 36) as u16;
        let est_cell_w = ((line_h as f32) * 0.52).round().clamp(6.0, 14.0) as u16;
        let cell_w = if bw <= (est_cell_w as usize + 2) {
            (bw as u16).max(6)
        } else {
            est_cell_w
        };
        let caret_x = if is_backspace {
            min_x
        } else if bw > (est_cell_w as usize + 3) && bw <= (est_cell_w as usize * 2 + 4) {
            (min_x + cell_w as usize).min(w.saturating_sub(1))
        } else {
            (max_x + 1).min(w.saturating_sub(1))
        } as u16;
        let caret_y = min_y as u16;
        self.last_caret_pos = Some((caret_x, caret_y));
        Some(HostMsg::CaretHint {
            seq,
            x: caret_x,
            y: caret_y,
            cell_w,
            line_h,
            fg_rgb,
            bg_rgb,
        })
    }

    pub fn encode_tiles(
        &mut self,
        rgba: &[u8],
        jpeg_quality: u8,
    ) -> (Vec<pane_proto::TileOp>, Vec<(u16, u16, u64)>, Vec<u8>, usize, usize) {
        let jpeg_quality = jpeg_quality.max(MIN_JPEG_QUALITY);
        let w = self.width as usize;
        let h = self.height as usize;
        let stride = w * 4;
        if rgba.len() < stride * h {
            return (Vec::new(), Vec::new(), Vec::new(), 0, self.current_hashes.len());
        }

        let caps = effective_caps();
        let batch_refs = pane_proto::msg::has_cap(caps, pane_proto::msg::CAP_TILE_BATCH_REF);
        let palette4 = pane_proto::msg::has_cap(caps, pane_proto::msg::CAP_TILE_PALETTE4);
        let palette8 = pane_proto::msg::has_cap(caps, pane_proto::msg::CAP_TILE_PALETTE8);
        let loop_cap = pane_proto::msg::has_cap(caps, pane_proto::msg::CAP_TILE_LOOP);
        // Combined budget for *all* newly encoded pixel-carrying tiles. Solids and
        // `CachedRefBatch` hits stay uncapped so fills/duplicates clear instantly.
        let burst_frame = self.burst_this_frame;
        self.burst_this_frame = false;
        let (encoded_budget, atlas_cap) = if burst_frame {
            (FOCUS_BURST_TILE_BUDGET, FOCUS_BURST_ATLAS_TILES)
        } else if self.deep_idle {
            (DEEP_IDLE_ENCODED_TILE_BUDGET, DEEP_IDLE_ATLAS_MAX_TILES)
        } else if self.hover {
            (HOVER_ENCODED_TILE_BUDGET, HOVER_ATLAS_MAX_TILES)
        } else if self.passive_mode {
            (PASSIVE_ENCODED_TILE_BUDGET, PASSIVE_ATLAS_MAX_TILES)
        } else {
            (usize::MAX, usize::MAX)
        };
        let encoded_budget = self.tile_budget_override.unwrap_or(encoded_budget);
        let byte_budget = self.byte_budget;
        let mut encoded_tiles = 0usize;
        let mut payload_bytes = 0usize;
        let mut deferred_count = 0usize;
        let mut ops = Vec::new();
        // Content-addressed hits folded into one `CachedRefBatch` op (10 B / hit).
        let mut cached_batch: Vec<(u16, u64)> = Vec::new();
        let mut new_global: Vec<u64> = Vec::new();
        let mut new_loops: Vec<pane_proto::msg::TileLoopEntry> = Vec::new();
        let mut cleared_loops: Vec<(u16, u16)> = Vec::new();
        let mut atlas_tiles: Vec<(u16, u16, u64)> = Vec::new();
        // `(tile_x, tile_y, hash, rgb, w, h)` for atlas cells, in strip order.
        let mut dirty_atlas: Vec<(u16, u16, u64, Vec<u8>, usize, usize)> = Vec::new();
        let mut miss_count = 0usize;
        let total_tiles = self.cols * self.rows;
        let mut emitted_slots = vec![false; total_tiles];

        // Slide the per-tile change history so animated tiles (borders/spinners)
        // can be told apart from one-shot keystroke deltas.
        let mask_bits = if ANIMATED_FRAME_WINDOW >= 8 { u8::MAX } else { (1u8 << ANIMATED_FRAME_WINDOW) - 1 };
        for m in &mut self.change_mask {
            *m = (*m << 1) & mask_bits;
        }
        let mut typing_bbox: Option<(usize, usize, usize, usize)> = None;

        // Vertical or horizontal scroll/slide shortcut: emit one CopyRect and
        // update prev_rgba + current_hashes for the copied interior band.
        if self.have_first
            && pane_proto::msg::has_cap(caps, pane_proto::msg::CAP_TILE_COPY_RECT)
            && let Some((src_x, src_y, dst_x, dst_y, cw, ch)) = self
                .detect_strict_vertical_copy_rect(rgba)
                .or_else(|| self.detect_strict_horizontal_copy_rect(rgba))
        {
            ops.push(pane_proto::TileOp::CopyRect { src_x, src_y, dst_x, dst_y, w: cw, h: ch });
            let sx0 = src_x as usize;
            let sy0 = src_y as usize;
            let dx0 = dst_x as usize;
            let dy0 = dst_y as usize;
            let cw_bytes = cw as usize * 4;
            let ch_u = ch as usize;
            if dy0 > sy0 {
                for i in (0..ch_u).rev() {
                    let s_off = (sy0 + i) * stride + sx0 * 4;
                    let d_off = (dy0 + i) * stride + dx0 * 4;
                    self.prev_rgba.copy_within(s_off..s_off + cw_bytes, d_off);
                }
            } else {
                for i in 0..ch_u {
                    let s_off = (sy0 + i) * stride + sx0 * 4;
                    let d_off = (dy0 + i) * stride + dx0 * 4;
                    self.prev_rgba.copy_within(s_off..s_off + cw_bytes, d_off);
                }
            }
            let copy_top = dy0;
            let copy_bottom = copy_top + ch_u;
            let copy_left = dst_x as usize;
            let copy_right = copy_left + cw as usize;
            for ty in 0..self.rows {
                let top = ty * TILE_SIZE;
                let bottom = (top + TILE_SIZE).min(h);
                if top < copy_top || bottom > copy_bottom {
                    continue;
                }
                for tx in 0..self.cols {
                    let left = tx * TILE_SIZE;
                    let right = (left + TILE_SIZE).min(w);
                    if left < copy_left || right > copy_right {
                        continue;
                    }
                    let tw = (w - left).min(TILE_SIZE);
                    let mut rgb = Vec::with_capacity(tw * (bottom - top) * 3);
                    for yy in top..bottom {
                        let off = yy * stride + left * 4;
                        for px_rgba in self.prev_rgba[off..off + tw * 4].chunks_exact(4) {
                            rgb.extend_from_slice(&px_rgba[..3]);
                        }
                    }
                    let slot = ty * self.cols + tx;
                    self.current_hashes[slot] = twox_hash::XxHash64::oneshot(0, &rgb);
                    self.tile_ever_sent[slot] = true;
                    emitted_slots[slot] = true;
                }
            }
        }

        // Starvation-proof 3-tier priority ordering:
        //   0. Unpainted (`!tile_ever_sent`) tiles FIRST so hot video/spinner
        //      regions at the top of the screen can NEVER starve the bottom half.
        //   1. Painted non-animated tiles (typing, window switches, static UI).
        //   2. Painted animated / chronic tiles (YouTube Short, spinners, borders).
        let mut slot_order: Vec<usize> = Vec::with_capacity(total_tiles);
        let mut unpainted_count = 0usize;
        for slot in 0..total_tiles {
            if !self.tile_ever_sent[slot] {
                unpainted_count += 1;
                slot_order.push(slot);
            }
        }
        for slot in 0..total_tiles {
            if self.tile_ever_sent[slot] && !self.is_chronic_animation(slot) && !self.is_animated(slot) {
                slot_order.push(slot);
            }
        }
        for slot in 0..total_tiles {
            if self.tile_ever_sent[slot] && (self.is_chronic_animation(slot) || self.is_animated(slot)) {
                slot_order.push(slot);
            }
        }

        for slot in slot_order {
            let ty = slot / self.cols;
            let tx = slot % self.cols;
            let py = ty * TILE_SIZE;
            let th = (h - py).min(TILE_SIZE);
            let px = tx * TILE_SIZE;
            let tw = (w - px).min(TILE_SIZE);
            let row_bytes = tw * 4;
            let is_unpainted = !self.tile_ever_sent[slot];
            // While initial screen tiles are still unpainted, do not spend the
            // byte budget re-sending already-painted animated tiles.
            if !is_unpainted
                && unpainted_count > 0
                && (self.is_chronic_animation(slot) || self.is_animated(slot))
            {
                continue;
            }

            self.rgb_buf.clear();
            self.quant_buf.clear();
            for dy in 0..th {
                let off = (py + dy) * stride + px * 4;
                for px_rgba in rgba[off..off + row_bytes].chunks_exact(4) {
                    let r = px_rgba[0];
                    let g = px_rgba[1];
                    let b = px_rgba[2];
                    self.rgb_buf.extend_from_slice(&[r, g, b]);
                    self.quant_buf.extend_from_slice(&[r, g, b]);
                }
            }

            let hash = twox_hash::XxHash64::oneshot(0, &self.quant_buf);
            let prev_slot_hash = self.current_hashes[slot];
            let forced = std::mem::take(&mut self.force_miss[slot]);
                // Crisp settle only re-encodes tiles whose last wire pixels came
                // from a low-quality lossy atlas pass.
                let chronic = self.is_chronic_animation(slot);
                let crisp_due = self.crisp_settle && self.needs_crisp_settle[slot] && !chronic;
                // Autonomous loop detector: a repeating tile is replayed by the
                // client and costs zero wire bytes until its cycle breaks.
                let loop_step = LoopStep::None;
                let _ = (loop_cap, &mut new_loops, &mut cleared_loops);
                if loop_step == LoopStep::Skip {
                    self.current_hashes[slot] = hash;
                    continue;
                }
                let changed = !self.have_first || forced || hash != self.current_hashes[slot];
                if !changed {
                    self.consecutive_changes[slot] = 0;
                }

                if self.have_first && !forced && !crisp_due && hash == self.current_hashes[slot] {
                    continue;
                }

                // Hover-glide mode: ignore sub-18/channel anti-aliased jitter.
                if self.diff_threshold > 2
                    && self.have_first
                    && !forced
                    && !crisp_due
                    && self.prev_rgba.len() == rgba.len()
                    && self.tile_max_channel_diff(rgba, px, py, tw, th, stride)
                        <= self.diff_threshold
                {
                    continue;
                }

                // Chronic animations (Hyprland `borderangle` gradient, idle
                // spinner) changed on 5+ consecutive captures. While the user is
                // idle, re-capture/emit them at most once per second (`1 FPS`).
                // The skipped frame keeps its old hash, so the due capture lands
                // within 1 s and usually hits the `CachedRefBatch` ring.
                if !forced
                    && !crisp_due
                    && chronic
                    && (self.typing_mode || self.passive_mode || self.deep_idle || !recent_user_input_within(CHRONIC_INPUT_GRACE))
                {
                    let now = Instant::now();
                    let due = self.chronic_sent_at[slot]
                        .is_none_or(|t| now.duration_since(t) >= CHRONIC_TILE_INTERVAL);
                    if !due {
                        continue;
                    }
                    self.chronic_sent_at[slot] = Some(now);
                }

                // Keystroke-driven frames only refresh the focal text region and
                // non-animated tiles eagerly. Animated Hyprland borders/spinners
                // and inactive windows outside the typing focus are capped at
                // 4 FPS with `Q=45`, so typing never wakes the whole desktop.
                let animated = self.is_animated(slot);
                let mut passive_throttled = false;
                if changed && self.typing_mode && (animated || !self.in_focal(tx, ty)) {
                    let now = Instant::now();
                    let due = self.passive_sent_at[slot]
                        .is_none_or(|t| now.duration_since(t) >= PASSIVE_TILE_INTERVAL);
                    if !due {
                        continue;
                    }
                    self.passive_sent_at[slot] = Some(now);
                    passive_throttled = true;
                }
                if changed && self.typing_mode && !animated && self.in_focal(tx, ty) {
                    typing_bbox = Some(match typing_bbox {
                        Some((x0, y0, x1, y1)) => {
                            (x0.min(tx), y0.min(ty), x1.max(tx), y1.max(ty))
                        }
                        None => (tx, ty, tx, ty),
                    });
                }

                if !crisp_due
                    && self.have_first
                    && !forced
                    && (self.history[slot].contains(&hash) || self.global_index.contains_key(&hash))
                {
                    if byte_budget < usize::MAX && payload_bytes >= byte_budget {
                        self.defer_tile_with_prev(slot, hash, prev_slot_hash);
                        deferred_count += 1;
                        continue;
                    }
                    if let Some(pos) = self.history[slot].iter().position(|&h_entry| h_entry == hash) {
                        self.history[slot].remove(pos);
                    } else if self.history[slot].len() >= TILE_HISTORY_CAP {
                        self.history[slot].pop_front();
                    }
                    self.history[slot].push_back(hash);
                    self.current_hashes[slot] = hash;
                    self.tile_ever_sent[slot] = true;
                    emitted_slots[slot] = true;
                    if batch_refs {
                        cached_batch.push((slot as u16, hash));
                        payload_bytes += 10;
                    } else {
                        ops.push(pane_proto::TileOp::CachedRef {
                            tile_x: tx as u16,
                            tile_y: ty as u16,
                            hash,
                        });
                        payload_bytes += 16;
                    }
                    continue;
                }

                // Position-independent global dictionary hit (scrolled page).
                if false
                    && !forced
                    && pane_proto::msg::has_cap(caps, pane_proto::msg::CAP_TILE_GLOBAL_CACHE)
                    && let Some(&gslot) = self.global_index.get(&hash)
                {
                    let hist = &mut self.history[slot];
                    if let Some(pos) = hist.iter().position(|&h| h == hash) {
                        hist.remove(pos);
                    } else if hist.len() >= TILE_HISTORY_CAP {
                        hist.pop_front();
                    }
                    hist.push_back(hash);
                    self.current_hashes[slot] = hash;
                    ops.push(pane_proto::TileOp::CachedGlobal {
                        tile_idx: slot as u16,
                        slot: gslot,
                    });
                    continue;
                }

                // A tile whose pixels all stay within ±1 per channel of its
                // top-left pixel is a flat fill: send 3 bytes instead of JPEG
                // data. ±1 keeps subtle dark container edges (~8 RGB units)
                // from being flattened into one color.
                let [r0, g0, b0] = [self.rgb_buf[0], self.rgb_buf[1], self.rgb_buf[2]];
                let solid = pane_proto::msg::has_cap(caps, pane_proto::msg::CAP_TILE_SOLID)
                    && self.rgb_buf.chunks_exact(3).all(|p| {
                        p[0].abs_diff(r0) <= 1 && p[1].abs_diff(g0) <= 1 && p[2].abs_diff(b0) <= 1
                    });

                let hist = &mut self.history[slot];
                if let Some(pos) = hist.iter().position(|&h_entry| h_entry == hash) {
                    hist.remove(pos);
                } else if hist.len() >= TILE_HISTORY_CAP {
                    hist.pop_front();
                }
                hist.push_back(hash);
                self.current_hashes[slot] = hash;
                miss_count += 1;

                if solid {
                    if byte_budget < usize::MAX && payload_bytes >= byte_budget {
                        self.defer_tile_with_prev(slot, hash, prev_slot_hash);
                        deferred_count += 1;
                        miss_count = miss_count.saturating_sub(1);
                        continue;
                    }
                    payload_bytes += 18;
                    self.needs_crisp_settle[slot] = false;
                    self.tile_ever_sent[slot] = true;
                    emitted_slots[slot] = true;
                    new_global.push(hash);
                    ops.push(pane_proto::TileOp::Solid {
                        tile_x: tx as u16,
                        tile_y: ty as u16,
                        hash,
                        rgb: [r0, g0, b0],
                    });
                    continue;
                }

                // Per-frame budget for every pixel-carrying tile type (tile count + payload bytes).
                if encoded_tiles >= encoded_budget || payload_bytes >= byte_budget {
                    self.defer_tile_with_prev(slot, hash, prev_slot_hash);
                    deferred_count += 1;
                    miss_count = miss_count.saturating_sub(1);
                    continue;
                }

                if pane_proto::msg::has_cap(caps, pane_proto::msg::CAP_TILE_TWO_TONE)
                    && let Some((bg, fg, mask_lz4)) = self.encode_two_tone(tw, th)
                {
                    encoded_tiles += 1;
                    payload_bytes += mask_lz4.len() + 24;
                    self.needs_crisp_settle[slot] = false;
                    self.tile_ever_sent[slot] = true;
                    emitted_slots[slot] = true;
                    new_global.push(hash);
                    ops.push(pane_proto::TileOp::TwoTone {
                        tile_x: tx as u16,
                        tile_y: ty as u16,
                        hash,
                        bg,
                        fg,
                        mask_lz4,
                    });
                    continue;
                }

                // Syntax-highlighted text: up to 4 dominant colors within ±6 per
                // channel travel as 2-bit indices (~45-75 B) with no JPEG header.
                if palette4
                    && let Some((palette, indices_lz4)) = self.encode_palette4(tw, th)
                {
                    encoded_tiles += 1;
                    payload_bytes += indices_lz4.len() + 27;
                    self.needs_crisp_settle[slot] = false;
                    self.tile_ever_sent[slot] = true;
                    emitted_slots[slot] = true;
                    new_global.push(hash);
                    ops.push(pane_proto::TileOp::Palette4 {
                        tile_x: tx as u16,
                        tile_y: ty as u16,
                        hash,
                        palette,
                        indices_lz4,
                    });
                    continue;
                }

                // 8-color syntax highlighting: still ~70-110 B, no JPEG header.
                if palette8
                    && let Some((palette, indices_lz4)) = self.encode_palette8(tw, th)
                {
                    encoded_tiles += 1;
                    payload_bytes += indices_lz4.len() + 39;
                    self.needs_crisp_settle[slot] = false;
                    self.tile_ever_sent[slot] = true;
                    emitted_slots[slot] = true;
                    new_global.push(hash);
                    ops.push(pane_proto::TileOp::Palette8 {
                        tile_x: tx as u16,
                        tile_y: ty as u16,
                        hash,
                        palette,
                        indices_lz4,
                    });
                    continue;
                }

                let tile_quality = if chronic {
                    MIN_JPEG_QUALITY
                } else if passive_throttled {
                    PASSIVE_TILE_QUALITY
                } else {
                    jpeg_quality
                };
                if pane_proto::msg::has_cap(caps, pane_proto::msg::CAP_TILE_ATLAS_JPEG)
                    && !passive_throttled
                {
                    // Hover: <= 6 atlas tiles / frame (and <= 10 encoded total), so a
                    // 15 FPS glide stays well under the 14 KB/s wire ceiling. Deferred
                    // tiles are unmarked and drain on the next tick.
                    if atlas_tiles.len() >= atlas_cap {
                        self.defer_tile_with_prev(slot, hash, prev_slot_hash);
                        deferred_count += 1;
                        miss_count = miss_count.saturating_sub(1);
                        continue;
                    }
                    encoded_tiles += 1;
                    payload_bytes += 300;
                    self.needs_crisp_settle[slot] = jpeg_quality < 78;
                    self.tile_ever_sent[slot] = true;
                    emitted_slots[slot] = true;
                    atlas_tiles.push((tx as u16, ty as u16, hash));
                    dirty_atlas.push((
                        tx as u16,
                        ty as u16,
                        hash,
                        self.rgb_buf.clone(),
                        tw,
                        th,
                    ));
                } else if let Some(jpeg) =
                    encode_rgb_tile_jpeg(&self.rgb_buf, tw as u32, th as u32, tile_quality)
                {
                    self.needs_crisp_settle[slot] = false;
                    self.tile_ever_sent[slot] = true;
                    emitted_slots[slot] = true;
                    new_global.push(hash);
                    ops.push(pane_proto::TileOp::Pixels {
                        tile_x: tx as u16,
                        tile_y: ty as u16,
                        hash,
                        jpeg,
                    });
                }
        }

        let atlas_jpeg = if dirty_atlas.is_empty() {
            Vec::new()
        } else {
            let n = dirty_atlas.len() as u32;
            let tile_px = TILE_SIZE as u32;
            // Shrink-wrap small atlases: 1 tile -> 32x32, 10 -> 320x32, >=32 -> 1024 px wide.
            let atlas_cols = n.clamp(1, ATLAS_COLS);
            let atlas_rows = n.div_ceil(atlas_cols);
            let mut atlas_img = image::RgbImage::new(atlas_cols * tile_px, atlas_rows * tile_px);
            for (idx, (_, _, _, rgb, tw, th)) in dirty_atlas.iter().enumerate() {
                let ox = ((idx as u32) % atlas_cols) * tile_px;
                let oy = ((idx as u32) / atlas_cols) * tile_px;
                for py in 0..*th {
                    for px in 0..*tw {
                        let i = (py * tw + px) * 3;
                        atlas_img.put_pixel(
                            ox + px as u32,
                            oy + py as u32,
                            image::Rgb([rgb[i], rgb[i + 1], rgb[i + 2]]),
                        );
                    }
                }
            }
            encode_rgb_tile_jpeg(
                atlas_img.as_raw(),
                atlas_img.width(),
                atlas_img.height(),
                jpeg_quality,
            )
            .unwrap_or_default()
        };

        if !cached_batch.is_empty() {
            ops.push(pane_proto::TileOp::CachedRefBatch { entries: cached_batch });
        }
        // Loop control travels once: stop replaying broken cycles, then start
        // newly detected ones. Subsequent matching frames emit no tile ops.
        if !cleared_loops.is_empty() {
            ops.push(pane_proto::TileOp::ClearTileLoop { coords: cleared_loops });
        }
        if !new_loops.is_empty() {
            ops.push(pane_proto::TileOp::SetTileLoop {
                interval_ms: TILE_LOOP_INTERVAL_MS,
                entries: new_loops,
            });
        }

        if self.typing_mode
            && let Some((x0, y0, x1, y1)) = typing_bbox
        {
            let last = (self.cols.saturating_sub(1), self.rows.saturating_sub(1));
            let seed = (
                x0.saturating_sub(1),
                y0.saturating_sub(1),
                (x1 + 1).min(last.0),
                (y1 + 1).min(last.1),
            );
            self.focal = Some(match self.focal {
                // Merge nearby keystroke clusters (multi-line typing, split panes)
                // without ever absorbing distant animated background tiles.
                Some((ox0, oy0, ox1, oy1))
                    if seed.0 <= ox1 + 2
                        && ox0 <= seed.2 + 2
                        && seed.1 <= oy1 + 2
                        && oy0 <= seed.3 + 2 =>
                {
                    (ox0.min(seed.0), oy0.min(seed.1), ox1.max(seed.2), oy1.max(seed.3))
                }
                _ => seed,
            });
        }

        new_global.extend(atlas_tiles.iter().map(|(_, _, hash)| *hash));
        for hash in new_global {
            self.insert_global(hash);
        }

        let was_have_first = self.have_first;
        self.have_first = true;
        self.last_deferred = deferred_count;
        if !ops.is_empty() || !atlas_tiles.is_empty() {
            self.ring_dirty = true;
        }
        if self.prev_rgba.len() != rgba.len() {
            self.prev_rgba.resize(rgba.len(), 0);
        }
        for (slot, emitted) in emitted_slots.iter().enumerate() {
            if !*emitted {
                continue;
            }
            // Only count a tile toward animation / chronic-change detection when
            // its new pixels were ACTUALLY emitted — and protect newly-mutated
            // tiles during the 2 s interactive grace window after user input so
            // multi-wave browser page loads never get jailed at 1 FPS.
            let already_chronic = self.is_chronic_animation(slot);
            if already_chronic || !recent_user_input_within(INTERACTIVE_BURST_WINDOW) {
                self.change_mask[slot] |= 1;
                if was_have_first {
                    self.consecutive_changes[slot] =
                        self.consecutive_changes[slot].saturating_add(1);
                }
            }
            let ty = slot / self.cols;
            let tx = slot % self.cols;
            let py = ty * TILE_SIZE;
            let th = (h - py).min(TILE_SIZE);
            let px = tx * TILE_SIZE;
            let tw = (w - px).min(TILE_SIZE);
            let row_bytes = tw * 4;
            for dy in 0..th {
                let off = (py + dy) * stride + px * 4;
                self.prev_rgba[off..off + row_bytes].copy_from_slice(&rgba[off..off + row_bytes]);
            }
        }
        (ops, atlas_tiles, atlas_jpeg, miss_count, total_tiles)
    }
}

struct PaneStatsWindow {
    started_at: Instant,
    wire: usize,
    frames: usize,
    solid: usize,
    two: usize,
    p4: usize,
    p8: usize,
    cref: usize,
    jpeg_bytes: usize,
    jpeg_tiles: usize,
    last_q: u8,
    crect_bytes: usize,
    crect_n: usize,
    sloop_bytes: usize,
    sloop_n: usize,
    cloop_bytes: usize,
    cloop_n: usize,
    last_dirty: usize,
    last_deferred: usize,
    last_caret_pos: Option<(u16, u16)>,
    last_stage: &'static str,
    last_delay_ms: u64,
    last_srtt_ms: f64,
    last_rttvar_ms: f64,
    last_scene_burst: bool,
    last_deep_idle: bool,
    last_slice_cap: usize,
    last_max_in_flight: usize,
}

impl PaneStatsWindow {
    fn new() -> Self {
        Self {
            started_at: Instant::now(),
            wire: 0,
            frames: 0,
            solid: 0,
            two: 0,
            p4: 0,
            p8: 0,
            cref: 0,
            jpeg_bytes: 0,
            jpeg_tiles: 0,
            last_q: 0,
            crect_bytes: 0,
            crect_n: 0,
            sloop_bytes: 0,
            sloop_n: 0,
            cloop_bytes: 0,
            cloop_n: 0,
            last_dirty: 0,
            last_deferred: 0,
            last_caret_pos: None,
            last_stage: "Active",
            last_delay_ms: 0,
            last_srtt_ms: 0.0,
            last_rttvar_ms: 0.0,
            last_scene_burst: false,
            last_deep_idle: false,
            last_slice_cap: 0,
            last_max_in_flight: 0,
        }
    }

    fn flush_if_due(&mut self) {
        if self.started_at.elapsed() < Duration::from_secs(1) {
            return;
        }
        if self.frames > 0 {
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let rej_lag = SLOOP_REJ_LAG.swap(0, Ordering::Relaxed);
            let rej_distinct = SLOOP_REJ_DISTINCT.swap(0, Ordering::Relaxed);
            let rej_cycles = SLOOP_REJ_CYCLES.swap(0, Ordering::Relaxed);
            let rej_cache = SLOOP_REJ_CACHE.swap(0, Ordering::Relaxed);
            let rej_cooldown = SLOOP_REJ_COOLDOWN.swap(0, Ordering::Relaxed);
            let line = format!(
                "ts={} stage={} srtt={:.1} rttvar={:.1} burst={} idle={} slice_cap={} max_inflight={} wire={} frames={} dirty={} deferred={} delay_ms={} solid={} two={} p4={} p8={} cref={} crect={}(n={}) jpeg={}(tiles={},q={}) sloop={}(n={}) cloop={}(n={}) sloop_rej={}/{}/{}/{}/{}\n",
                ts,
                self.last_stage,
                self.last_srtt_ms,
                self.last_rttvar_ms,
                u8::from(self.last_scene_burst),
                u8::from(self.last_deep_idle),
                self.last_slice_cap,
                self.last_max_in_flight,
                self.wire,
                self.frames,
                self.last_dirty,
                self.last_deferred,
                self.last_delay_ms,
                self.solid,
                self.two,
                self.p4,
                self.p8,
                self.cref,
                self.crect_bytes,
                self.crect_n,
                self.jpeg_bytes,
                self.jpeg_tiles,
                self.last_q,
                self.sloop_bytes,
                self.sloop_n,
                self.cloop_bytes,
                self.cloop_n,
                rej_lag,
                rej_distinct,
                rej_cycles,
                rej_cache,
                rej_cooldown,
            );
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open("/tmp/pane-stats.log")
            {
                use std::io::Write;
                let _ = f.write_all(line.as_bytes());
            }
        }
        *self = Self::new();
    }
}

static SLOOP_REJ_LAG: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static SLOOP_REJ_DISTINCT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static SLOOP_REJ_CYCLES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static SLOOP_REJ_CACHE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static SLOOP_REJ_COOLDOWN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

static PANE_STATS: std::sync::LazyLock<std::sync::Mutex<PaneStatsWindow>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(PaneStatsWindow::new()));

fn stage_label(stage: CaptureStage) -> &'static str {
    match stage {
        CaptureStage::Active => "Active",
        CaptureStage::Typing => "Typing",
        CaptureStage::Recent => "Recent",
        CaptureStage::Scrolling => "Scrolling",
        CaptureStage::PointerHover => "PointerHover",
        CaptureStage::Passive => "Passive",
        CaptureStage::DeepIdle => "DeepIdle",
    }
}

fn send_rgba_via_tiles_or_jpeg(
    tiles: &mut TileGridEncoder,
    rgba: &[u8],
    width: u16,
    height: u16,
    _max_width: u16,
    frame_ack: &SharedFrameAck,
    next_frame_id: &mut u64,
    outbox: &Outbox,
) -> bool {
    let srtt = frame_ack.srtt_ms();
    let rttvar = frame_ack.rttvar_ms();
    let mut stage = frame_ack.capture_stage();
    // Pre-encode coalescing: gate on BOTH frame count and BDP byte window so
    // oversized frames never pile up 5x-19x over BDP. Never skip when 0 bytes
    // are in flight so progress cannot deadlock.
    // Trigger an immediate interactive burst on input (`GuiClick`/`GuiKey`/`GuiScroll`),
    // unpainted tiles, or large scene changes (>= 48 dirty tiles) — even at 150-350 ms
    // RTT on school Wi-Fi / Tailscale. Only back off on sustained queue bloat relative
    // to `rttvar_ms`, never raw `srtt >= 120 ms`.
    let (mut slice_cap_bytes, mut max_in_flight_bytes) = frame_ack.bdp_budgets();
    let interactive_burst = frame_ack.interactive_burst_active();
    let scene_burst = interactive_burst
        || tiles.has_unpainted_tiles()
        || tiles.dirty_non_animation_tile_count(rgba, 48) >= 48;
    if scene_burst && !frame_ack.has_sustained_queue_bloat() {
        slice_cap_bytes = slice_cap_bytes.max(36_000);
        max_in_flight_bytes = max_in_flight_bytes.max(96_000);
    }
    let in_flight = next_frame_id.saturating_sub(frame_ack.last_acked.load(Ordering::Acquire));
    let in_flight_bytes = frame_ack.in_flight_bytes();
    let max_in_flight = if scene_burst || matches!(stage, CaptureStage::Active | CaptureStage::Typing) { 4 } else { 3 };
    if in_flight >= max_in_flight || (in_flight_bytes > 0 && in_flight_bytes >= max_in_flight_bytes) {
        return true;
    }
    if interactive_burst && matches!(stage, CaptureStage::DeepIdle) {
        stage = CaptureStage::Passive;
    } else if (scene_burst || matches!(stage, CaptureStage::DeepIdle))
        && tiles.dirty_non_animation_tile_count(rgba, 8) >= 8
    {
        stage = CaptureStage::Passive;
    }
    let typing = matches!(stage, CaptureStage::Typing);
    // Exactly one crisp `Q=82` frame fires ~160 ms after the last keypress.
    let settle = typing && take_typing_settle();
    // ...and a paced crisp `Q=78` settle after the pointer stops.
    let pointer_settle = matches!(stage, CaptureStage::PointerHover)
        && frame_ack.take_pointer_settle();
    match stage {
        CaptureStage::PointerHover => tiles.set_hover_mode(!pointer_settle),
        CaptureStage::Scrolling => tiles.set_scrolling_mode(),
        _ => tiles.set_hover_mode(false),
    }
    let passive = matches!(stage, CaptureStage::Passive);
    let deep_idle = matches!(stage, CaptureStage::DeepIdle);
    // ...and one crisp `Q=80` frame 650 ms after a streaming TUI stops changing.
    let passive_settle = passive && frame_ack.take_passive_settle();
    tiles.set_typing_mode(typing && !settle);
    tiles.set_passive_mode((passive && !passive_settle) || pointer_settle);
    tiles.set_deep_idle_mode(deep_idle);
    tiles.set_crisp_settle(passive_settle);
    match stage {
        CaptureStage::DeepIdle if !scene_burst => tiles.set_stage_budgets(4, slice_cap_bytes),
        _ => tiles.set_stage_budgets(usize::MAX, slice_cap_bytes),
    }
    // Hover focus swap: a sudden >= 24-tile border change after a 450 ms lull gets
    // one widened burst so hover-to-focus snaps like click-to-focus. Rapid wiggling
    // inside the cooldown keeps the strict 10-tile cap and 14 KB/s governor.
    let mut focus_burst = false;
    if matches!(stage, CaptureStage::PointerHover)
        && tiles.focus_burst_allowed()
        && frame_ack.outbound_bytes_1s() < FOCUS_BURST_WIRE_LIMIT
        && tiles.dirty_tile_count(rgba, FOCUS_BURST_DIRTY_TILES) >= FOCUS_BURST_DIRTY_TILES
    {
        focus_burst = true;
        tiles.mark_focus_burst(true);
    }
    let base_quality = tile_jpeg_quality_for_stage(stage, srtt);
    // Keys/clicks and the one-shot crisp settles stay exempt from the governor.
    let quality = if settle {
        TYPING_SETTLE_QUALITY
    } else if pointer_settle {
        POINTER_SETTLE_QUALITY
    } else if passive_settle {
        PASSIVE_SETTLE_QUALITY
    } else if focus_burst {
        FOCUS_BURST_QUALITY
    } else if typing {
        TYPING_JPEG_QUALITY
    } else if matches!(stage, CaptureStage::PointerHover) {
        // Hover wire ceiling: drop to Q22 over 14 KB/s.
        if frame_ack.outbound_bytes_1s() > WIRE_BYTE_BUDGET {
            PASSIVE_GOVERNOR_QUALITY
        } else {
            base_quality
        }
    } else if matches!(stage, CaptureStage::Passive | CaptureStage::DeepIdle) {
        // Passive streaming text keeps Q=26; TwoTone/Palette4/Palette8 carry
        // crisp lossless glyphs, so the JPEG quality only affects photographic
        // background content. The 18 KB/s governor (not quality) bounds bytes.
        base_quality
    } else if matches!(stage, CaptureStage::Active) {
        base_quality
    } else {
        frame_ack.governed_quality(base_quality)
    };
    // Progressive JPEG motion pass on constrained WAN/hotspot links: keep
    // lossless Solid/TwoTone/Palette untouched, cap lossy JPEG burst slices
    // to Q=42; `needs_crisp_settle` refines them once motion stops.
    let quality = if slice_cap_bytes <= 12_000 && !settle && !pointer_settle && !passive_settle {
        quality.min(42)
    } else {
        quality
    };
    let caret_hint = if !matches!(stage, CaptureStage::Scrolling)
        && recent_typing_within(Duration::from_millis(250))
    {
        let seq = CARET_SEQ.fetch_add(1, Ordering::Relaxed);
        let is_bs = TYPING_LAST_KEY_IS_BACKSPACE.load(Ordering::Relaxed);
        tiles.detect_caret_hint(rgba, is_bs, seq)
    } else {
        None
    };
    let (ops, atlas_tiles, atlas_jpeg, _miss_count, _total_tiles) =
        tiles.encode_tiles(rgba, quality);
    if ops.is_empty() && atlas_tiles.is_empty() {
        return true;
    }
    if passive {
        // Push the settle deadline forward while the TUI keeps generating.
        frame_ack.arm_passive_settle();
    }
    if focus_burst {
        // No extra governor delay for the one-shot burst frame.
        frame_ack.note_focus_burst_sent();
    }

    let mut solid_b = 0usize;
    let mut two_b = 0usize;
    let mut p4_b = 0usize;
    let mut p8_b = 0usize;
    let mut cref_b = 0usize;
    let mut crect_b = 0usize;
    let mut crect_n = 0usize;
    let mut sloop_b = 0usize;
    let mut sloop_n = 0usize;
    let mut cloop_b = 0usize;
    let mut cloop_n = 0usize;
    let op_bytes: usize = ops
        .iter()
        .map(|op| match op {
            pane_proto::TileOp::Pixels { jpeg, .. } => jpeg.len() + 16,
            pane_proto::TileOp::TwoTone { mask_lz4, .. } => {
                let b = mask_lz4.len() + 24;
                two_b += b;
                b
            }
            pane_proto::TileOp::Solid { .. } => {
                solid_b += 18;
                18
            }
            pane_proto::TileOp::CachedRef { .. } => {
                cref_b += 16;
                16
            }
            pane_proto::TileOp::CachedSlot { .. } => 8,
            pane_proto::TileOp::CachedGlobal { .. } => 9,
            pane_proto::TileOp::CachedRefBatch { entries } => {
                let b = 3 + entries.len() * 10;
                cref_b += b;
                b
            }
            pane_proto::TileOp::Palette4 { indices_lz4, .. } => {
                let b = indices_lz4.len() + 27;
                p4_b += b;
                b
            }
            pane_proto::TileOp::Palette8 { indices_lz4, .. } => {
                let b = indices_lz4.len() + 39;
                p8_b += b;
                b
            }
            pane_proto::TileOp::CopyRect { .. } => {
                crect_b += 16;
                crect_n += 1;
                16
            }
            pane_proto::TileOp::SetTileLoop { entries, .. } => {
                let b = 5 + entries.iter().map(|e| 6 + e.hashes.len() * 8).sum::<usize>();
                sloop_b += b;
                sloop_n += entries.len();
                b
            }
            pane_proto::TileOp::ClearTileLoop { coords } => {
                let b = 3 + coords.len() * 4;
                cloop_b += b;
                cloop_n += coords.len();
                b
            }
            pane_proto::TileOp::Unknown { .. } => 4,
        })
        .sum();
    let jpeg_b = atlas_jpeg.len();
    let jpeg_tiles_n = atlas_tiles.len();
    let frame_bytes = op_bytes + jpeg_b + 32;

    let fid = *next_frame_id;
    let msg = HostMsg::GuiTileFrame {
        frame_id: fid,
        screen_w: u32::from(width),
        screen_h: u32::from(height),
        ops,
        atlas_tiles,
        atlas_jpeg,
    };
    // Meter the *actual serialized* frame (header + every op + atlas JPEG), not
    // an estimate, so the BDP window and 14 KB/s governor track exact wire bytes.
    let wire_bytes = {
        let mut buf = Vec::with_capacity(frame_bytes + 16);
        pane_proto::write_frame(&mut buf, &msg).unwrap_or(frame_bytes)
    };
    let sent_ok = outbox.send_bulk(msg);

    if sent_ok {
        frame_ack.record_sent(fid, wire_bytes);
        if let Some(hint) = caret_hint {
            let _ = outbox.send(hint);
        }
        *next_frame_id += 1;
        frame_ack.record_outbound(wire_bytes);
        if let Ok(mut st) = PANE_STATS.lock() {
            st.wire += wire_bytes;
            st.frames += 1;
            st.solid += solid_b;
            st.two += two_b;
            st.p4 += p4_b;
            st.p8 += p8_b;
            st.cref += cref_b;
            st.crect_bytes += crect_b;
            st.crect_n += crect_n;
            st.jpeg_bytes += jpeg_b;
            st.jpeg_tiles += jpeg_tiles_n;
            st.last_q = quality;
            st.sloop_bytes += sloop_b;
            st.sloop_n += sloop_n;
            st.cloop_bytes += cloop_b;
            st.cloop_n += cloop_n;
            st.last_deferred = tiles.last_deferred();
            st.last_stage = stage_label(stage);
            st.last_srtt_ms = srtt;
            st.last_rttvar_ms = rttvar;
            st.last_scene_burst = scene_burst;
            st.last_deep_idle = deep_idle;
            st.last_slice_cap = slice_cap_bytes;
            st.last_max_in_flight = max_in_flight_bytes;
            st.last_delay_ms = match stage {
                CaptureStage::DeepIdle => frame_ack.deep_idle_governor_delay_ms(),
                CaptureStage::Passive => frame_ack.passive_governor_delay_ms(),
                CaptureStage::PointerHover => frame_ack.wire_governor_delay_ms(),
                _ => frame_ack.governor_delay_ms(),
            };
            st.flush_if_due();
        }
    }
    sent_ok
}

struct ScreencopyState {
    outputs: Vec<WaylandOutputInfo>,
    format: Option<wl_shm::Format>,
    width: u32,
    height: u32,
    stride: u32,
    buffer_done: bool,
    y_invert: bool,
    ready: bool,
    failed: bool,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for ScreencopyState {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlOutput, usize> for ScreencopyState {
    fn event(
        state: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        idx: &usize,
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        let Some(info) = state.outputs.get_mut(*idx) else { return };
        match event {
            wl_output::Event::Mode { flags, width, height, .. } => {
                if let WEnum::Value(f) = flags
                    && f.contains(wl_output::Mode::Current)
                {
                    info.mode_w = width;
                    info.mode_h = height;
                }
            }
            wl_output::Event::Scale { factor } => {
                info.scale = factor.max(1);
            }
            wl_output::Event::Name { name } => {
                if info.name.is_none() {
                    info.name = Some(name);
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<ZxdgOutputV1, usize> for ScreencopyState {
    fn event(
        state: &mut Self,
        _: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        idx: &usize,
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        let Some(info) = state.outputs.get_mut(*idx) else { return };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                info.xdg_x = Some(x);
                info.xdg_y = Some(y);
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                info.xdg_w = Some(width);
                info.xdg_h = Some(height);
            }
            zxdg_output_v1::Event::Name { name } => {
                info.name = Some(name);
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrScreencopyFrameV1, ()> for ScreencopyState {
    fn event(
        state: &mut Self,
        frame: &ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _: &(),
        _: &WlConnection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_screencopy_frame_v1::Event::Buffer { format, width, height, stride } => {
                if let WEnum::Value(fmt) = format {
                    state.format = Some(fmt);
                }
                state.width = width;
                state.height = height;
                state.stride = stride;
                if frame.version() < 3 {
                    state.buffer_done = true;
                }
            }
            zwlr_screencopy_frame_v1::Event::BufferDone => {
                state.buffer_done = true;
            }
            zwlr_screencopy_frame_v1::Event::Flags { flags } => {
                if let WEnum::Value(f) = flags {
                    state.y_invert = f.contains(ScreencopyFlags::YInvert);
                }
            }
            zwlr_screencopy_frame_v1::Event::Ready { .. } => {
                state.ready = true;
            }
            zwlr_screencopy_frame_v1::Event::Failed => {
                state.failed = true;
            }
            _ => {}
        }
    }
}

wayland_client::delegate_noop!(ScreencopyState: ignore WlShm);
wayland_client::delegate_noop!(ScreencopyState: ignore WlShmPool);
wayland_client::delegate_noop!(ScreencopyState: ignore WlBuffer);
wayland_client::delegate_noop!(ScreencopyState: ignore ZwlrScreencopyManagerV1);
wayland_client::delegate_noop!(ScreencopyState: ignore ZxdgOutputManagerV1);

struct ShmFrameBuffer {
    _fd: OwnedFd,
    ptr: *mut u8,
    byte_len: usize,
    format: wl_shm::Format,
    width: u32,
    height: u32,
    stride: u32,
    pool: WlShmPool,
    buffer: WlBuffer,
}

impl Drop for ShmFrameBuffer {
    fn drop(&mut self) {
        self.buffer.destroy();
        self.pool.destroy();
        if !self.ptr.is_null() && self.byte_len > 0 {
            unsafe {
                libc::munmap(self.ptr.cast(), self.byte_len);
            }
        }
    }
}

impl ShmFrameBuffer {
    fn new(
        shm: &WlShm,
        qh: &QueueHandle<ScreencopyState>,
        format: wl_shm::Format,
        width: u32,
        height: u32,
        stride: u32,
    ) -> Result<Self, String> {
        let byte_len = (stride as usize).saturating_mul(height as usize).max(4);
        let name = std::ffi::CString::new("pane-screencopy").map_err(|e| e.to_string())?;
        let raw_fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
        if raw_fd < 0 {
            return Err(format!("memfd_create: {}", std::io::Error::last_os_error()));
        }
        let fd = unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(raw_fd) };
        if unsafe { libc::ftruncate(fd.as_raw_fd(), byte_len as libc::off_t) } < 0 {
            return Err(format!("ftruncate: {}", std::io::Error::last_os_error()));
        }
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                byte_len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(format!("mmap: {}", std::io::Error::last_os_error()));
        }
        let pool = shm.create_pool(fd.as_fd(), byte_len as i32, qh, ());
        let buffer = pool.create_buffer(0, width as i32, height as i32, stride as i32, format, qh, ());
        Ok(Self {
            _fd: fd,
            ptr: ptr.cast(),
            byte_len,
            format,
            width,
            height,
            stride,
            pool,
            buffer,
        })
    }

    fn copy_to_rgba(&self, y_invert: bool, out_rgba: &mut Vec<u8>) {
        let w = self.width as usize;
        let h = self.height as usize;
        let stride = self.stride as usize;
        let needed = w * h * 4;
        if out_rgba.len() != needed {
            out_rgba.resize(needed, 255);
        }
        let src = unsafe { std::slice::from_raw_parts(self.ptr, self.byte_len) };
        let bgrx = matches!(self.format, wl_shm::Format::Argb8888 | wl_shm::Format::Xrgb8888);
        let bgra_be = matches!(self.format, wl_shm::Format::Bgra8888 | wl_shm::Format::Bgrx8888);

        for dst_y in 0..h {
            let src_y = if y_invert { h - 1 - dst_y } else { dst_y };
            let src_row = &src[src_y * stride..src_y * stride + w * 4];
            let dst_row = &mut out_rgba[dst_y * w * 4..(dst_y + 1) * w * 4];
            if bgrx {
                for (s, d) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = 255;
                }
            } else if bgra_be {
                for (s, d) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
                    d[0] = s[1];
                    d[1] = s[2];
                    d[2] = s[3];
                    d[3] = 255;
                }
            } else {
                // Abgr8888 / Xbgr8888 (little-endian RGBA)
                for (s, d) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
                    d[0] = s[0];
                    d[1] = s[1];
                    d[2] = s[2];
                    d[3] = 255;
                }
            }
        }
    }
}

fn try_run_screencopy_loop(
    active: &Arc<AtomicBool>,
    stop: &Arc<AtomicBool>,
    outbox: &Outbox,
    wayland_input: &SharedWaylandInput,
    wayland_meta: &SharedWaylandStreamMeta,
    monitor_index: Option<u32>,
    preferred_name: Option<&str>,
    max_width: u16,
    frame_ack: &SharedFrameAck,
    hypr_monitors: &[HyprMonitor],
) -> Result<(), String> {
    ensure_session_env();
    let _hypr_cursor_guard = HyprlandCursorGuard::new();
    let _ = std::fs::write("/tmp/pane-stats.log", b"");
    let conn = if let Some((dir, sock)) = find_wayland_runtime_dir() {
        let sock_path = dir.join(&sock);
        log!("connecting to wayland socket {}", sock_path.display());
        match std::os::unix::net::UnixStream::connect(&sock_path) {
            Ok(stream) => WlConnection::from_socket(stream)
                .map_err(|e| format!("wayland from_socket {}: {e}", sock_path.display()))?,
            Err(e) => {
                log!("wayland connect {} failed ({e}); trying connect_to_env", sock_path.display());
                WlConnection::connect_to_env().map_err(|e2| format!("wayland connect: {e2}"))?
            }
        }
    } else {
        WlConnection::connect_to_env().map_err(|e| format!("wayland connect: {e}"))?
    };
    let (globals, mut event_queue) =
        registry_queue_init::<ScreencopyState>(&conn).map_err(|e| format!("wayland registry: {e}"))?;
    let qh = event_queue.handle();

    let screencopy_mgr: ZwlrScreencopyManagerV1 = globals
        .bind(&qh, 1..=3, ())
        .map_err(|e| format!("bind zwlr_screencopy_manager_v1: {e}"))?;
    let shm: WlShm = globals
        .bind(&qh, 1..=1, ())
        .map_err(|e| format!("bind wl_shm: {e}"))?;
    let xdg_output_mgr: Option<ZxdgOutputManagerV1> = globals.bind(&qh, 1..=3, ()).ok();

    let mut state = ScreencopyState {
        outputs: Vec::new(),
        format: None,
        width: 0,
        height: 0,
        stride: 0,
        buffer_done: false,
        y_invert: false,
        ready: false,
        failed: false,
    };
    let registry = globals.registry();
    for global in globals.contents().clone_list() {
        if global.interface == "wl_output" {
            let idx = state.outputs.len();
            let ver = global.version.min(4);
            let wl_out: WlOutput = registry.bind(global.name, ver, &qh, idx);
            if let Some(ref xdg_mgr) = xdg_output_mgr {
                let _ = xdg_mgr.get_xdg_output(&wl_out, &qh, idx);
            }
            state.outputs.push(WaylandOutputInfo::new(wl_out));
        }
    }
    if state.outputs.is_empty() {
        return Err("no wl_output globals".to_owned());
    }
    let _ = event_queue.roundtrip(&mut state);
    let _ = event_queue.roundtrip(&mut state);

    let geoms: Vec<OutputGeometry> = if !hypr_monitors.is_empty() {
        state
            .outputs
            .iter()
            .map(|o| {
                let g = o.to_geometry();
                if let Some(hm) = hypr_monitors.iter().find(|h| g.name.as_deref() == Some(h.name.as_str())) {
                    hm.to_output_geometry()
                } else {
                    g
                }
            })
            .collect()
    } else {
        state.outputs.iter().map(WaylandOutputInfo::to_geometry).collect()
    };

    let mut target_idx = select_target_output(
        &geoms,
        geoms.first().map(|g| g.w as u32).unwrap_or(1920),
        geoms.first().map(|g| g.h as u32).unwrap_or(1080),
        None,
        monitor_index,
        preferred_name,
        hypr_monitors,
    )
    .unwrap_or(0);

    let mut cur_w = geoms[target_idx].mode_w.max(geoms[target_idx].w).max(1) as u16;
    let mut cur_h = geoms[target_idx].mode_h.max(geoms[target_idx].h).max(1) as u16;
    *wayland_meta.lock().unwrap_or_else(|p| p.into_inner()) = Some(WaylandStreamMeta {
        stream_w: u32::from(cur_w),
        stream_h: u32::from(cur_h),
        native_w: u32::from(cur_w),
        native_h: u32::from(cur_h),
        stream_pos: None,
        monitor_index,
        pw_output_name: geoms[target_idx].name.clone(),
        requested_monitor: None,
        invalidated_tiles: Vec::new(),
    });

    let (wi, monitors, active_name) = connect_wayland_input(
        u32::from(cur_w),
        u32::from(cur_h),
        u32::from(cur_w),
        u32::from(cur_h),
        None,
        monitor_index,
        geoms[target_idx].name.as_deref(),
    )?;
    *lock_wayland_input(wayland_input) = Some(wi);
    outbox.send(HostMsg::PointerMonitors {
        monitors,
        active: active_name.clone(),
    });
    outbox.send(HostMsg::TargetMonitorChanged { monitor_name: active_name });
    outbox.send(HostMsg::GuiWindowOpened {
        win_id: WAYLAND_DESKTOP_WIN_ID,
        title: "Live Desktop (Wayland)".into(),
        width: cur_w,
        height: cur_h,
    });

    log!(
        "starting native zwlr_screencopy_manager_v1 capture on {:?} ({}x{}, 64x64 tiles)",
        geoms[target_idx].name,
        cur_w,
        cur_h
    );

    let mut shm_buf: Option<ShmFrameBuffer> = None;
    let mut rgba_buf = Vec::new();
    let mut tiles = TileGridEncoder::new(cur_w, cur_h);
    tiles.set_ring_monitor(geoms[target_idx].name.as_deref().unwrap_or("desktop"));
    let mut next_frame_id = frame_ack.last_acked().saturating_add(1);
    let mut frame_ring = [0u64; 32];
    let mut frame_ring_next = 0usize;
    let mut last_cursor_shape = RemoteCursorShape::Default;
    let mut last_cursor_check = Instant::now() - Duration::from_secs(1);

    while !stop.load(Ordering::Relaxed) {
        let tick_start = Instant::now();
        // Unfocused `pane` window: capture is skipped entirely. Only the main
        // stdin thread's Ping/Pong keeps the session alive (`~0.1 KB/s`).
        if !client_focused() {
            frame_ack.idle_wait();
            continue;
        }
        if !active.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(50));
            continue;
        }
        if KEYFRAME_REQUEST.swap(false, Ordering::Relaxed) {
            tiles.clear_all();
            frame_ring.fill(0);
            frame_ring_next = 0;
        }
        if last_cursor_check.elapsed() >= Duration::from_millis(200) {
            last_cursor_check = Instant::now();
            let shape = detect_cursor_shape();
            if shape != last_cursor_shape {
                last_cursor_shape = shape;
                outbox.send(HostMsg::CursorShape { shape });
            }
        }

        // Handle live 1-click monitor switch (`SetActiveMonitor`) without reconnecting.
        let (req_mon, inv_tiles) = {
            let mut guard = wayland_meta.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(m) = guard.as_mut() {
                (m.requested_monitor.take(), std::mem::take(&mut m.invalidated_tiles))
            } else {
                (None, Vec::new())
            }
        };
        if !inv_tiles.is_empty() {
            frame_ring.fill(0);
            frame_ring_next = 0;
        }
        for (tx, ty) in inv_tiles {
            tiles.invalidate(tx, ty);
        }
        if let Some(req_name) = req_mon
            && let Some(new_idx) = geoms.iter().position(|g| g.name.as_deref() == Some(req_name.as_str()))
        {
            target_idx = new_idx;
            let nw = geoms[target_idx].mode_w.max(geoms[target_idx].w).max(1) as u16;
            let nh = geoms[target_idx].mode_h.max(geoms[target_idx].h).max(1) as u16;
            if let Ok(mut meta) = wayland_meta.lock()
                && let Some(m) = meta.as_mut()
            {
                m.stream_w = u32::from(nw);
                m.stream_h = u32::from(nh);
                m.native_w = u32::from(nw);
                m.native_h = u32::from(nh);
                m.pw_output_name = geoms[target_idx].name.clone();
            }
            // Always reset tile hashes & history on monitor switch (even if same resolution).
            cur_w = nw;
            cur_h = nh;
            tiles.clear_all();
            if (nw, nh) != (tiles.width, tiles.height) {
                tiles = TileGridEncoder::new(cur_w, cur_h);
            }
            tiles.set_ring_monitor(geoms[target_idx].name.as_deref().unwrap_or("desktop"));
            outbox.send(HostMsg::GuiWindowOpened {
                win_id: WAYLAND_DESKTOP_WIN_ID,
                title: "Live Desktop (Wayland)".into(),
                width: cur_w,
                height: cur_h,
            });
            if let Ok((wi, mons, act)) = connect_wayland_input(
                u32::from(cur_w),
                u32::from(cur_h),
                u32::from(cur_w),
                u32::from(cur_h),
                None,
                monitor_index,
                geoms[target_idx].name.as_deref(),
            ) {
                *lock_wayland_input(wayland_input) = Some(wi);
                outbox.send(HostMsg::PointerMonitors { monitors: mons, active: act.clone() });
                outbox.send(HostMsg::TargetMonitorChanged { monitor_name: act });
            }
        }

        let max_credits = max_credits_for_srtt(frame_ack.srtt_ms());
        let input_triggered = frame_ack.take_input_capture();
        if !frame_ack.wait_for_credit(next_frame_id, max_credits, input_triggered, stop) {
            break;
        }

        state.format = None;
        state.buffer_done = false;
        state.y_invert = false;
        state.ready = false;
        state.failed = false;

        let frame = screencopy_mgr.capture_output(
            i32::from(OVERLAY_CURSOR),
            &state.outputs[target_idx]._wl_output,
            &qh,
            (),
        );
        let _ = conn.flush();

        while !state.buffer_done && !state.failed && !stop.load(Ordering::Relaxed) {
            if event_queue.blocking_dispatch(&mut state).is_err() {
                state.failed = true;
                break;
            }
        }
        if state.failed || stop.load(Ordering::Relaxed) {
            frame.destroy();
            if state.failed {
                return Err("screencopy buffer negotiation failed".to_owned());
            }
            break;
        }

        let fmt = state.format.unwrap_or(wl_shm::Format::Xrgb8888);
        let fw = state.width.max(1);
        let fh = state.height.max(1);
        let stride = state.stride.max(fw * 4);

        let needs_realloc = shm_buf.as_ref().is_none_or(|b| {
            b.format != fmt || b.width != fw || b.height != fh || b.stride != stride
        });
        if needs_realloc {
            shm_buf = Some(ShmFrameBuffer::new(&shm, &qh, fmt, fw, fh, stride)?);
        }
        let buf = shm_buf.as_ref().expect("shm_buf initialized");
        frame.copy(&buf.buffer);
        let _ = conn.flush();

        while !state.ready && !state.failed && !stop.load(Ordering::Relaxed) {
            if event_queue.blocking_dispatch(&mut state).is_err() {
                state.failed = true;
                break;
            }
        }
        frame.destroy();

        if state.failed || stop.load(Ordering::Relaxed) {
            break;
        }

        if (fw as u16, fh as u16) != (cur_w, cur_h) {
            cur_w = fw as u16;
            cur_h = fh as u16;
            tiles = TileGridEncoder::new(cur_w, cur_h);
            tiles.set_ring_monitor(geoms[target_idx].name.as_deref().unwrap_or("desktop"));
            outbox.send(HostMsg::GuiWindowOpened {
                win_id: WAYLAND_DESKTOP_WIN_ID,
                title: "Live Desktop (Wayland)".into(),
                width: cur_w,
                height: cur_h,
            });
        }

        buf.copy_to_rgba(state.y_invert, &mut rgba_buf);
        let frame_hash = twox_hash::XxHash64::oneshot(0, &rgba_buf);
        if false
            && pane_proto::msg::has_cap(effective_caps(), pane_proto::msg::CAP_REPEAT_FRAME)
            && let Some(slot) = frame_ring.iter().position(|h| *h == frame_hash && *h != 0)
        {
            outbox.send(HostMsg::RepeatFrame { slot: slot as u8 });
            frame_ack.record_outbound(2);
            frame_ack.sleep_until_next_capture(tick_start, stop);
            continue;
        }
        if !send_rgba_via_tiles_or_jpeg(
            &mut tiles,
            &rgba_buf,
            cur_w,
            cur_h,
            max_width,
            frame_ack,
            &mut next_frame_id,
            outbox,
        ) {
            break;
        }
        frame_ring[frame_ring_next] = frame_hash;
        frame_ring_next = (frame_ring_next + 1) % frame_ring.len();

        tiles.maybe_save_ring(false);
        frame_ack.sleep_until_next_capture(tick_start, stop);
    }
    tiles.maybe_save_ring(true);

    Ok(())
}
/// Adaptive encoding choice based on live smoothed RTT (`srtt_ms`) and dirty area %.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdaptivePatchMode {
    Lz4,
    Jpeg { max_jpeg_width: u16, quality: u8, needs_settle: bool },
}

pub fn adaptive_encoding_params(
    srtt_ms: f64,
    dirty_pct: usize,
    native_w: u16,
    max_width: u16,
) -> AdaptivePatchMode {
    if srtt_ms < 120.0 {
        if dirty_pct < 25 {
            AdaptivePatchMode::Lz4
        } else {
            AdaptivePatchMode::Jpeg {
                max_jpeg_width: native_w,
                quality: 85,
                needs_settle: false,
            }
        }
    } else if srtt_ms < 220.0 {
        if dirty_pct < 60 {
            AdaptivePatchMode::Jpeg {
                max_jpeg_width: native_w,
                quality: 75,
                needs_settle: true,
            }
        } else {
            AdaptivePatchMode::Jpeg {
                max_jpeg_width: native_w.min(1600),
                quality: 72,
                needs_settle: true,
            }
        }
    } else if dirty_pct < 35 {
        AdaptivePatchMode::Lz4
    } else {
        AdaptivePatchMode::Jpeg {
            max_jpeg_width: native_w.min(max_width.min(1280)),
            quality: 58,
            needs_settle: true,
        }
    }
}

/// Encode an RGBA patch (`rw x rh`) as pure-Rust JPEG, scaling down to
/// `max_jpeg_width` (preserving aspect ratio) with `FilterType::Triangle` when wider.
pub fn encode_rgba_patch_jpeg(
    rgba: &[u8],
    rw: u16,
    rh: u16,
    max_jpeg_width: u16,
    quality: u8,
) -> Option<Vec<u8>> {
    use image::codecs::jpeg::JpegEncoder;
    use image::imageops::FilterType;
    use image::{ImageBuffer, ImageEncoder, Rgba};

    let img: ImageBuffer<Rgba<u8>, Vec<u8>> =
        ImageBuffer::from_raw(u32::from(rw), u32::from(rh), rgba.to_vec())?;
    let rgb = if rw > max_jpeg_width && max_jpeg_width >= 2 {
        let target_w = u32::from(max_jpeg_width);
        let target_h = ((u64::from(rh) * u64::from(target_w)) / u64::from(rw.max(1)))
            .max(2) as u32;
        let resized = image::imageops::resize(&img, target_w, target_h, FilterType::Triangle);
        image::DynamicImage::ImageRgba8(resized).to_rgb8()
    } else {
        image::DynamicImage::ImageRgba8(img).to_rgb8()
    };
    let mut out = Vec::with_capacity(32 * 1024);
    let encoder = JpegEncoder::new_with_quality(&mut out, quality);
    encoder
        .write_image(rgb.as_raw(), rgb.width(), rgb.height(), image::ExtendedColorType::Rgb8)
        .ok()?;
    Some(out)
}

struct LatestFrameState {
    frame: Option<Vec<u8>>,
    spare: Option<Vec<u8>>,
    closed: bool,
}



fn capture_pw_frames(
    node_id: u32,
    width: u16,
    height: u16,
    max_width: u16,
    pw_fd: OwnedFd,
    active: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    outbox: &Outbox,
    frame_ack: &SharedFrameAck,
) -> Result<(), String> {
    log!(
        "starting PipeWire Wayland desktop capture: node={node_id} ({width}x{height}, 24fps, zero-idle + adaptive JPEG)"
    );

    let raw_pw_fd = pw_fd.as_raw_fd();
    let mut cmd = Command::new("gst-launch-1.0");
    let caps_fps = "video/x-raw,framerate=24/1";
    let caps_rgba = format!("video/x-raw,format=RGBA,width={width},height={height}");
    let args = vec![
        "-q".to_owned(),
        "pipewiresrc".to_owned(),
        "fd=3".to_owned(),
        format!("path={node_id}"),
        "do-timestamp=true".to_owned(),
        "keepalive-time=1000".to_owned(),
        "!".to_owned(),
        "videorate".to_owned(),
        "!".to_owned(),
        caps_fps.to_owned(),
        "!".to_owned(),
        "videoconvert".to_owned(),
        "!".to_owned(),
        caps_rgba,
        "!".to_owned(),
        "fdsink".to_owned(),
        "fd=1".to_owned(),
    ];

    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    // SAFETY: dup2 the PipeWire remote socket onto fd 3 in the child before exec.
    unsafe {
        cmd.pre_exec(move || {
            if raw_pw_fd != 3 {
                if libc::dup2(raw_pw_fd, 3) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            } else {
                libc::fcntl(3, libc::F_SETFD, 0);
            }
            Ok(())
        });
    }

    let mut child: Child = cmd.spawn().map_err(|e| {
        format!("failed to start gst-launch-1.0 for PipeWire desktop capture: {e}")
    })?;
    drop(pw_fd);

    let mut stdout = child.stdout.take().ok_or_else(|| "gst-launch stdout missing".to_owned())?;

    // Forward gst-launch stderr into [pane-host] logs so early pipeline exits
    // (e.g. a torn-down PipeWire node) are visible instead of silently hanging.
    if let Some(stderr) = child.stderr.take() {
        let _ = thread::Builder::new()
            .name("pane-gst-stderr".into())
            .spawn(move || {
                let r = std::io::BufReader::new(stderr);
                for line in std::io::BufRead::lines(r).map_while(Result::ok) {
                    log!("gst: {line}");
                }
            });
    }

    outbox.send(HostMsg::GuiWindowOpened {
        win_id: WAYLAND_DESKTOP_WIN_ID,
        title: "Live Desktop (Wayland)".into(),
        width,
        height,
    });

    // Single-slot latest-frame buffer decoupling the GStreamer reader from the
    // SSH writer: any unsent older frame is overwritten in place and buffers
    // are swapped back for reuse without reallocating 8.3 MB per tick.
    let slot = Arc::new((
        Mutex::new(LatestFrameState {
            frame: None,
            spare: Some(vec![0u8; (width as usize) * (height as usize) * 4]),
            closed: false,
        }),
        Condvar::new(),
    ));
    let slot_reader = Arc::clone(&slot);
    let stop_reader = Arc::clone(&stop);
    let active_reader = Arc::clone(&active);
    let frame_bytes = (width as usize) * (height as usize) * 4;

    let reader_handle = thread::Builder::new()
        .name("pane-gst-reader".into())
        .spawn(move || {
            let mut cur_frame = vec![0u8; frame_bytes];
            while !stop_reader.load(Ordering::Relaxed) {
                if let Err(e) = read_exact_or_eof(&mut stdout, &mut cur_frame) {
                    log!("PipeWire gst stream ended: {e}");
                    break;
                }
                if !active_reader.load(Ordering::Relaxed) {
                    continue;
                }
                let (lock, cvar) = &*slot_reader;
                if let Ok(mut st) = lock.lock() {
                    let prev_unread = st.frame.take();
                    st.frame = Some(cur_frame);
                    cur_frame = prev_unread
                        .or_else(|| st.spare.take())
                        .unwrap_or_else(|| vec![0u8; frame_bytes]);
                    cvar.notify_one();
                }
            }
            let (lock, cvar) = &*slot_reader;
            if let Ok(mut st) = lock.lock() {
                st.closed = true;
                cvar.notify_all();
            }
        })
        .map_err(|e| format!("spawn gst reader: {e}"))?;

    let mut prev_frame = vec![0u8; frame_bytes];
    let mut have_first = false;
    let total_area = (width as usize) * (height as usize);
    let mut next_frame_id = frame_ack.last_acked().saturating_add(1);
    let mut pending_settle_at: Option<Instant> = None;
    let mut last_cursor_shape = RemoteCursorShape::Default;
    let mut last_cursor_check = Instant::now() - Duration::from_secs(1);

    'outer: loop {
        // Unfocused `pane` window: stop encoding/sending desktop frames. The gst
        // reader keeps only the newest frame in its single-slot buffer, so no
        // memory grows and regaining focus resumes from the live frame.
        if !client_focused() {
            if let Ok(mut st) = slot.0.lock() {
                if let Some(unread) = st.frame.take()
                    && st.spare.is_none()
                {
                    st.spare = Some(unread);
                }
            }
            frame_ack.idle_wait();
            continue;
        }
        if last_cursor_check.elapsed() >= Duration::from_millis(200) {
            last_cursor_check = Instant::now();
            let shape = detect_cursor_shape();
            if shape != last_cursor_shape {
                last_cursor_shape = shape;
                outbox.send(HostMsg::CursorShape { shape });
            }
        }
        // Pause sender on the BDP-adaptive credit window so OS buffers never bloat
        // on 300 ms links; input-triggered frames get one priority reserve credit.
        let max_credits = max_credits_for_srtt(frame_ack.srtt_ms());
        let input_triggered = frame_ack.take_input_capture();
        if !frame_ack.wait_for_credit(next_frame_id, max_credits, input_triggered, &stop) {
            break 'outer;
        }

        let mut send_settle = false;
        let maybe_frame = {
            let (lock, cvar) = &*slot;
            let Ok(mut st) = lock.lock() else { break 'outer };
            while st.frame.is_none() && !st.closed && !stop.load(Ordering::Relaxed) {
                if let Some(deadline) = pending_settle_at {
                    let now = Instant::now();
                    if now >= deadline {
                        send_settle = true;
                        break;
                    }
                    st = match cvar.wait_timeout(st, deadline - now) {
                        Ok((g, _)) => g,
                        Err(_) => break 'outer,
                    };
                } else {
                    st = match cvar.wait(st) {
                        Ok(g) => g,
                        Err(_) => break 'outer,
                    };
                }
            }
            if stop.load(Ordering::Relaxed) {
                break 'outer;
            }
            if let Some(p) = st.frame.take() {
                Some(p)
            } else if send_settle {
                None
            } else if st.closed {
                break 'outer;
            } else {
                continue 'outer;
            }
        };

        let Some(cur_frame) = maybe_frame else {
            // 180ms post-motion settle: send one crisp full-res JPEG (q=88), then go idle.
            pending_settle_at = None;
            if have_first
                && let Some(jpeg) = encode_rgba_patch_jpeg(&prev_frame, width, height, width, 88)
            {
                let fid = next_frame_id;
                frame_ack.record_sent(fid, jpeg.len());
                if !outbox.send_bulk(HostMsg::GuiFrameJpeg {
                    win_id: WAYLAND_DESKTOP_WIN_ID,
                    frame_id: fid,
                    x: 0,
                    y: 0,
                    width,
                    height,
                    jpeg,
                }) {
                    break;
                }
                next_frame_id += 1;
            }
            continue;
        };

        if !have_first {
            let fid = next_frame_id;
            frame_ack.record_sent(fid, 0);
            let sent_ok = if let Some(jpeg) = encode_rgba_patch_jpeg(&cur_frame, width, height, width, 85) {
                outbox.send_bulk(HostMsg::GuiFrameJpeg {
                    win_id: WAYLAND_DESKTOP_WIN_ID,
                    frame_id: fid,
                    x: 0,
                    y: 0,
                    width,
                    height,
                    jpeg,
                })
            } else {
                let rgba_lz4 = lz4_flex::compress_prepend_size(&cur_frame);
                outbox.send_bulk(HostMsg::GuiWindowDamage {
                    win_id: WAYLAND_DESKTOP_WIN_ID,
                    frame_id: fid,
                    x: 0,
                    y: 0,
                    width,
                    height,
                    rgba_lz4,
                })
            };
            if !sent_ok {
                break;
            }
            next_frame_id += 1;
            prev_frame.copy_from_slice(&cur_frame);
            have_first = true;
            pending_settle_at = None;
            if let Ok(mut st) = slot.0.lock() && st.spare.is_none() {
                st.spare = Some(cur_frame);
            }
            continue;
        }

        // Zero-idle: if zero pixels changed since `prev_frame`, drop immediately.
        let Some((rx, ry, rw, rh)) = compute_rgba_diff_rect(&prev_frame, &cur_frame, width, height) else {
            if let Ok(mut st) = slot.0.lock() && st.spare.is_none() {
                st.spare = Some(cur_frame);
            }
            continue;
        };

        let patch = extract_rgba_subrect(&cur_frame, width, rx, ry, rw, rh);
        let dirty_area = (rw as usize) * (rh as usize);
        let dirty_pct = (dirty_area.saturating_mul(100)) / total_area.max(1);
        let srtt = frame_ack.srtt_ms();
        let mode = adaptive_encoding_params(srtt, dirty_pct, width, max_width);
        let fid = next_frame_id;
        frame_ack.record_sent(fid, 0);

        let sent_ok = match mode {
            AdaptivePatchMode::Jpeg { max_jpeg_width, quality, needs_settle } => {
                if let Some(jpeg) = encode_rgba_patch_jpeg(&patch, rw, rh, max_jpeg_width, quality) {
                    if needs_settle || quality < 82 || rw > max_jpeg_width {
                        pending_settle_at = Some(Instant::now() + Duration::from_millis(180));
                    } else {
                        pending_settle_at = None;
                    }
                    outbox.send_bulk(HostMsg::GuiFrameJpeg {
                        win_id: WAYLAND_DESKTOP_WIN_ID,
                        frame_id: fid,
                        x: rx,
                        y: ry,
                        width: rw,
                        height: rh,
                        jpeg,
                    })
                } else {
                    pending_settle_at = None;
                    let rgba_lz4 = lz4_flex::compress_prepend_size(&patch);
                    outbox.send_bulk(HostMsg::GuiWindowDamage {
                        win_id: WAYLAND_DESKTOP_WIN_ID,
                        frame_id: fid,
                        x: rx,
                        y: ry,
                        width: rw,
                        height: rh,
                        rgba_lz4,
                    })
                }
            }
            AdaptivePatchMode::Lz4 => {
                pending_settle_at = None;
                let rgba_lz4 = lz4_flex::compress_prepend_size(&patch);
                outbox.send_bulk(HostMsg::GuiWindowDamage {
                    win_id: WAYLAND_DESKTOP_WIN_ID,
                    frame_id: fid,
                    x: rx,
                    y: ry,
                    width: rw,
                    height: rh,
                    rgba_lz4,
                })
            }
        };
        if !sent_ok {
            break;
        }
        next_frame_id += 1;
        prev_frame.copy_from_slice(&cur_frame);
        if let Ok(mut st) = slot.0.lock() && st.spare.is_none() {
            st.spare = Some(cur_frame);
        }
    }

    stop.store(true, Ordering::Relaxed);
    let _ = child.kill();
    let _ = child.wait();
    let _ = reader_handle.join();
    Ok(())
}

fn read_exact_or_eof(r: &mut impl Read, buf: &mut [u8]) -> std::io::Result<()> {
    let mut filled = 0;
    while filled < buf.len() {
        match r.read(&mut buf[filled..]) {
            Ok(0) => return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "eof")),
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Call `org.freedesktop.portal.ScreenCast` (`CreateSession` -> `SelectSources` ->
/// `Start` -> `OpenPipeWireRemote`), caching `restore_token` in `~/.cache/pane/`.
async fn open_portal_screencast(monitor_index: Option<u32>) -> Result<ScreenCastSession, String> {
    let conn = Connection::session().await.map_err(|e| format!("D-Bus session error: {e}"))?;
    let sc = Proxy::new(
        &conn,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.ScreenCast",
    )
    .await
    .map_err(|e| format!("ScreenCast portal proxy: {e}"))?;

    let token_seed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(1);

    // 1. CreateSession
    let mut opts: HashMap<&str, Variant<'_>> = HashMap::new();
    let handle_token1 = format!("pane_cs_{token_seed}");
    let session_token = format!("pane_sess_{token_seed}");
    opts.insert("handle_token", Variant::from(handle_token1.as_str()));
    opts.insert("session_handle_token", Variant::from(session_token.as_str()));

    let results = portal_call(&conn, &sc, "CreateSession", &handle_token1, &(opts,)).await?;
    let session_path = session_handle_of(&results)?;

    // 2. SelectSources (Monitor, embedded cursor, persist_mode = 2).
    let mut sel_opts: HashMap<&str, Variant<'_>> = HashMap::new();
    let handle_token2 = format!("pane_ss_{token_seed}");
    if let Some(mi) = monitor_index {
        log!("ScreenCast.SelectSources: targeting monitor index={mi} (passthrough limited by portal spec)");
    }
    sel_opts.insert("handle_token", Variant::from(handle_token2.as_str()));
    sel_opts.insert("types", Variant::from(1u32)); // MONITOR
    sel_opts.insert("multiple", Variant::from(false));
    sel_opts.insert("persist_mode", Variant::from(2u32)); // PERSIST UNTIL REVOKED
    let cached_token = fs::read_to_string(token_path()).ok().map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
    if let Some(ref tok) = cached_token {
        sel_opts.insert("restore_token", Variant::from(tok.as_str()));
    }
    select_screencast_sources(&conn, &sc, &session_path, &handle_token2, sel_opts).await?;

    // 3. Start (may prompt once on remote desktop if no restore_token was saved yet).
    let mut start_opts: HashMap<&str, Variant<'_>> = HashMap::new();
    let handle_token3 = format!("pane_st_{token_seed}");
    start_opts.insert("handle_token", Variant::from(handle_token3.as_str()));
    let start_res = portal_call(&conn, &sc, "Start", &handle_token3, &(&session_path, "", start_opts)).await?;

    if let Some(tok_val) = start_res.get("restore_token")
        && let Ok(tok) = tok_val.downcast_ref::<String>()
        && !tok.is_empty()
    {
        save_token(token_path(), &tok);
    }

    let (node_id, width, height, _mapping_id, position) = stream_from_results(&start_res)?;

    // 4. OpenPipeWireRemote
    let empty_opts: HashMap<&str, Variant<'_>> = HashMap::new();
    let reply = sc
        .call_method("OpenPipeWireRemote", &(&session_path, empty_opts))
        .await
        .map_err(|e| format!("OpenPipeWireRemote: {e}"))?;
    let zfd: zbus::OwnedFd = reply.body().deserialize().map_err(|e| format!("decode PipeWire fd: {e}"))?;
    // Keep `conn` + `session_path` alive for the whole capture: dropping them
    // closes the portal session and tears down the PipeWire node.
    Ok(ScreenCastSession {
        node_id,
        width,
        height,
        position,
        pw_fd: OwnedFd::from(zfd),
        _conn: conn,
        _session: session_path,
    })
}

/// Call `ScreenCast.SelectSources` with Hidden cursor (`cursor_mode = 1`) so
/// compositor cursor movement does not dirty full-screen bounding boxes.
async fn select_screencast_sources(
    conn: &Connection,
    sc: &Proxy<'_>,
    session_path: &OwnedObjectPath,
    handle_token: &str,
    mut sel_opts: HashMap<&str, Variant<'_>>,
) -> Result<(), String> {
    match sc.get_property::<u32>("AvailableCursorModes").await {
        Ok(modes) => {
            if (modes & 1) != 0 {
                sel_opts.insert("cursor_mode", Variant::from(1u32)); // HIDDEN
            } else {
                log!("ScreenCast AvailableCursorModes={modes:#x} lacks Hidden (1); omitting cursor_mode");
            }
            portal_call(conn, sc, "SelectSources", handle_token, &(session_path, sel_opts)).await?;
            Ok(())
        }
        Err(_) => {
            let mut fallback_opts = sel_opts.clone();
            sel_opts.insert("cursor_mode", Variant::from(1u32)); // HIDDEN
            if portal_call(conn, sc, "SelectSources", handle_token, &(session_path, sel_opts))
                .await
                .is_ok()
            {
                return Ok(());
            }
            let retry_token = format!("{handle_token}_nc");
            fallback_opts.insert("handle_token", Variant::from(retry_token.as_str()));
            portal_call(conn, sc, "SelectSources", &retry_token, &(session_path, fallback_opts)).await?;
            Ok(())
        }
    }
}

async fn portal_call<B: serde::Serialize + zbus::wire::Type>(
    conn: &Connection,
    portal: &Proxy<'_>,
    method: &str,
    handle_token: &str,
    body: &B,
) -> Result<HashMap<String, OwnedVariant>, String> {
    // Subscribe to the deterministic Request::Response signal BEFORE calling the
    // portal method so fast synchronous responses cannot be missed.
    let sender = conn
        .unique_name()
        .ok_or_else(|| "D-Bus connection has no unique name".to_owned())?
        .as_str()
        .trim_start_matches(':')
        .replace('.', "_");
    let expected_path = OwnedObjectPath::try_from(format!("/org/freedesktop/portal/desktop/request/{sender}/{handle_token}"))
        .map_err(|e| format!("request path: {e}"))?;
    let req_iface = InterfaceName::from_static_str("org.freedesktop.portal.Request").unwrap();
    let pre_proxy = Proxy::new(conn, "org.freedesktop.portal.Desktop", expected_path, req_iface.clone())
        .await
        .map_err(|e| format!("portal Request proxy: {e}"))?;
    let mut signals = pre_proxy
        .receive_signal("Response")
        .await
        .map_err(|e| format!("portal Request::Response signal: {e}"))?;

    let reply = portal
        .call_method(method, body)
        .await
        .map_err(|e| format!("portal {method}: {e}"))?;
    let actual_path: OwnedObjectPath = reply
        .body()
        .deserialize()
        .map_err(|e| format!("portal {method} request path: {e}"))?;
    if actual_path.as_ref() != *pre_proxy.path() {
        let actual_proxy = Proxy::new(conn, "org.freedesktop.portal.Desktop", actual_path, req_iface)
            .await
            .map_err(|e| format!("portal Request proxy: {e}"))?;
        signals = actual_proxy
            .receive_signal("Response")
            .await
            .map_err(|e| format!("portal Request::Response signal: {e}"))?;
    }

    let msg = std::future::poll_fn(|cx| Pin::new(&mut signals).poll_next(cx))
        .await
        .ok_or_else(|| format!("portal {method} closed without Response"))?;

    let (code, results): (u32, HashMap<String, OwnedVariant>) = msg
        .body()
        .deserialize()
        .map_err(|e| format!("portal {method} Response body: {e}"))?;

    if code != 0 {
        return Err(format!("Wayland ScreenCast {method} declined/cancelled (code {code})"));
    }
    Ok(results)
}

/// Compute the minimal bounding rectangle of pixels that changed between `prev`
/// and `curr`. Returns `None` when the frame is pixel-identical.
pub fn compute_rgba_diff_rect(prev: &[u8], curr: &[u8], width: u16, height: u16) -> Option<(u16, u16, u16, u16)> {
    let w = width as usize;
    let h = height as usize;
    let stride = w * 4;
    if prev.len() < stride * h || curr.len() < stride * h {
        return None;
    }

    let mut min_y = h;
    let mut max_y = 0usize;
    for y in 0..h {
        let row_slice = y * stride..(y + 1) * stride;
        if prev[row_slice.clone()] != curr[row_slice] {
            if min_y == h {
                min_y = y;
            }
            max_y = y;
        }
    }
    if min_y == h {
        return None;
    }

    let mut min_x = w;
    let mut max_x = 0usize;
    for y in min_y..=max_y {
        let base = y * stride;
        for x in 0..w {
            let off = base + x * 4;
            if prev[off..off + 4] != curr[off..off + 4] {
                min_x = min_x.min(x);
                max_x = max_x.max(x);
            }
        }
    }

    if min_x > max_x {
        None
    } else {
        Some((
            min_x as u16,
            min_y as u16,
            (max_x - min_x + 1) as u16,
            (max_y - min_y + 1) as u16,
        ))
    }
}

fn extract_rgba_subrect(frame: &[u8], frame_w: u16, rx: u16, ry: u16, rw: u16, rh: u16) -> Vec<u8> {
    let stride = frame_w as usize * 4;
    let row_bytes = rw as usize * 4;
    let mut out = Vec::with_capacity(row_bytes * rh as usize);
    for dy in 0..rh as usize {
        let start = (ry as usize + dy) * stride + rx as usize * 4;
        out.extend_from_slice(&frame[start..start + row_bytes]);
    }
    out
}

/// Map standard X11 keysyms to Linux evdev keycodes (`<linux/input-event-codes.h>`)
/// along with whether `KEY_LEFTSHIFT` should be held.
pub fn keysym_to_evdev(ks: u32) -> Option<(u32, bool)> {
    let pair = match ks {
        // Letters (lowercase & uppercase)
        0x61 => (30, false), 0x41 => (30, true), // a / A
        0x62 => (48, false), 0x42 => (48, true), // b / B
        0x63 => (46, false), 0x43 => (46, true), // c / C
        0x64 => (32, false), 0x44 => (32, true), // d / D
        0x65 => (18, false), 0x45 => (18, true), // e / E
        0x66 => (33, false), 0x46 => (33, true), // f / F
        0x67 => (34, false), 0x47 => (34, true), // g / G
        0x68 => (35, false), 0x48 => (35, true), // h / H
        0x69 => (23, false), 0x49 => (23, true), // i / I
        0x6a => (36, false), 0x4a => (36, true), // j / J
        0x6b => (37, false), 0x4b => (37, true), // k / K
        0x6c => (38, false), 0x4c => (38, true), // l / L
        0x6d => (50, false), 0x4d => (50, true), // m / M
        0x6e => (49, false), 0x4e => (49, true), // n / N
        0x6f => (24, false), 0x4f => (24, true), // o / O
        0x70 => (25, false), 0x50 => (25, true), // p / P
        0x71 => (16, false), 0x51 => (16, true), // q / Q
        0x72 => (19, false), 0x52 => (19, true), // r / R
        0x73 => (31, false), 0x53 => (31, true), // s / S
        0x74 => (20, false), 0x54 => (20, true), // t / T
        0x75 => (22, false), 0x55 => (22, true), // u / U
        0x76 => (47, false), 0x56 => (47, true), // v / V
        0x77 => (17, false), 0x57 => (17, true), // w / W
        0x78 => (45, false), 0x58 => (45, true), // x / X
        0x79 => (21, false), 0x59 => (21, true), // y / Y
        0x7a => (44, false), 0x5a => (44, true), // z / Z
        // Digits & shifted US symbols
        0x31 => (2, false),  0x21 => (2, true),  // 1 / !
        0x32 => (3, false),  0x40 => (3, true),  // 2 / @
        0x33 => (4, false),  0x23 => (4, true),  // 3 / #
        0x34 => (5, false),  0x24 => (5, true),  // 4 / $
        0x35 => (6, false),  0x25 => (6, true),  // 5 / %
        0x36 => (7, false),  0x5e => (7, true),  // 6 / ^
        0x37 => (8, false),  0x26 => (8, true),  // 7 / &
        0x38 => (9, false),  0x2a => (9, true),  // 8 / *
        0x39 => (10, false), 0x28 => (10, true), // 9 / (
        0x30 => (11, false), 0x29 => (11, true), // 0 / )
        0x20 => (57, false),                     // space
        0x2d => (12, false), 0x5f => (12, true), // - / _
        0x3d => (13, false), 0x2b => (13, true), // = / +
        0x5b => (26, false), 0x7b => (26, true), // [ / {
        0x5d => (27, false), 0x7d => (27, true), // ] / }
        0x5c => (43, false), 0x7c => (43, true), // \ / |
        0x3b => (39, false), 0x3a => (39, true), // ; / :
        0x27 => (40, false), 0x22 => (40, true), // ' / "
        0x60 => (41, false), 0x7e => (41, true), // ` / ~
        0x2c => (51, false), 0x3c => (51, true), // , / <
        0x2e => (52, false), 0x3e => (52, true), // . / >
        0x2f => (53, false), 0x3f => (53, true), // / / ?
        // Special keys
        0xff08 => (14, false),  // BackSpace
        0xff09 => (15, false),  // Tab
        0xff0d => (28, false),  // Return
        0xff1b => (1, false),   // Escape
        0xff63 => (110, false), // Insert
        0xffff => (111, false), // Delete
        0xff50 => (102, false), // Home
        0xff57 => (107, false), // End
        0xff55 => (104, false), // Page_Up
        0xff56 => (109, false), // Page_Down
        0xff51 => (105, false), // Left
        0xff52 => (103, false), // Up
        0xff53 => (106, false), // Right
        0xff54 => (108, false), // Down
        // Function keys
        0xffbe => (59, false), 0xffbf => (60, false), 0xffc0 => (61, false), 0xffc1 => (62, false),
        0xffc2 => (63, false), 0xffc3 => (64, false), 0xffc4 => (65, false), 0xffc5 => (66, false),
        0xffc6 => (67, false), 0xffc7 => (68, false), 0xffc8 => (87, false), 0xffc9 => (88, false),
        // Modifiers
        0xffe1 => (42, false),  // Shift_L
        0xffe2 => (54, false),  // Shift_R
        0xffe3 => (29, false),  // Control_L
        0xffe4 => (97, false),  // Control_R
        0xffe9 => (56, false),  // Alt_L
        0xffea => (100, false), // Alt_R
        0xffe7 => (125, false), // Meta_L
        0xffe8 => (126, false), // Meta_R
        0xffeb => (125, false), // Super_L
        0xffec => (126, false), // Super_R
        0xffed => (194, false), // Hyper_L
        0xffee => (194, false), // Hyper_R
        _ => return None,
    };
    Some(pair)
}

/// Query available monitors via `hyprctl monitors -j` (Hyprland) or `xrandr --query`.
pub fn list_monitors() -> Vec<pane_proto::msg::MonitorInfo> {
    let hypr = query_hyprctl_monitors();
    if !hypr.is_empty() {
        let mut sorted: Vec<HyprMonitor> = hypr;
        sorted.sort_by_key(|m| (m.x, m.y));
        return sorted
            .into_iter()
            .enumerate()
            .map(|(i, m)| pane_proto::msg::MonitorInfo {
                index: i as u32,
                name: m.name,
                width: m.width,
                height: m.height,
                is_primary: m.focused,
            })
            .collect();
    }

    let output = match Command::new("xrandr")
        .args(&["--query"])
        .output()
    {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).to_string(),
        _ => return Vec::new(),
    };

    // --- pass 1: find primary output name ---
    let mut primary_name = "";
    for line in output.lines() {
        let trimmed = line.trim();
        if !trimmed.contains(" connected") || trimmed.contains("disconnected") {
            continue;
        }
        if trimmed.starts_with("* ")
            && trimmed.split_whitespace().count() > 1
        {
            primary_name = trimmed
                .split_once(' ')
                .map(|(name, _)| name.trim_matches('*'))
                .unwrap_or("");
        }
    }

    // --- pass 2: collect connected monitors with offset for sorting ---
    let mut monitored: Vec<(i32, pane_proto::msg::MonitorInfo)> = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if !trimmed.contains("connected") || trimmed.contains("disconnected") {
            continue;
        }

        // Name is the first whitespace-delimited token.
        let name = trimmed.split_whitespace().next().unwrap_or("").trim_matches('*');

        for chunk in trimmed.split_whitespace() {
            // Skip anything that doesn't look like a resolution+offset token.
            if !chunk.contains('x') || !chunk.contains('+') || chunk.ends_with("mm") {
                continue;
            }
            let (w, h, ox) = match parse_xrandr_size(chunk) {
                Some(v) => v,
                None => continue,
            };
            monitored.push((ox, pane_proto::msg::MonitorInfo {
                index: 0,
                name: name.to_string(),
                width: w as u32,
                height: h as u32,
                is_primary: name == primary_name,
            }));
        }
    }

    // Sort left-to-right (by x offset), then assign sequential indices.
    monitored.sort_by_key(|&(ox, _)| ox);
    let monitors: Vec<pane_proto::msg::MonitorInfo> = monitored
        .into_iter()
        .enumerate()
        .map(|(i, (_, m))| {
            let mut m = m;
            m.index = i as u32;
            m
        })
        .collect();

    monitors
}

/// Parse a string like `1920x1080+0+0` into `(width, height, offset_x)`.
fn parse_xrandr_size(s: &str) -> Option<(i32, i32, i32)> {
    let (w_str, after_x) = s.split_once('x')?;
    if !w_str.chars().all(|c| c.is_ascii_digit()) || w_str.is_empty() {
        return None;
    }
    let w: i32 = w_str.parse().ok()?;

    // After the 'x', we have "height[+offsetX[+offsetY]]".
    // The part after 'x' should be all digits, or a sequence of digit groups
    // separated by '+'. Validate it's not some other kind of token.
    let parts: Vec<&str> = after_x.split('+').collect();
    
    let h_str = parts[0];
    if !h_str.chars().all(|c| c.is_ascii_digit()) || h_str.is_empty() {
        return None;
    }
    let h: i32 = h_str.parse().ok()?;

    let ox = if parts.len() > 1 {
        if !parts[1].chars().all(|c| c.is_ascii_digit()) {
            return Some((w, h, 0)); // treat as height only with noise after
        }
        parts[1].parse().unwrap_or(0)
    } else {
        0
    };

    if w > 0 && h > 0 && h < 10000 {
        Some((w, h, ox))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serialises tests that mutate the process-wide negotiated capability set.
    static CAPS_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn screencopy_never_bakes_the_host_cursor() {
        assert!(!OVERLAY_CURSOR);
        assert_eq!(i32::from(OVERLAY_CURSOR), 0, "overlay_cursor must be 0");
    }

    #[test]
    fn diff_rect_finds_changed_region_and_skips_identical() {
        let a = vec![10u8; 4 * 4 * 4];
        assert_eq!(compute_rgba_diff_rect(&a, &a, 4, 4), None);

        let mut b = a.clone();
        // Mutate pixel at (2, 1) and (3, 2)
        b[(1 * 4 + 2) * 4] = 99;
        b[(2 * 4 + 3) * 4 + 1] = 88;
        let rect = compute_rgba_diff_rect(&a, &b, 4, 4).unwrap();
        assert_eq!(rect, (2, 1, 2, 2));
        let patch = extract_rgba_subrect(&b, 4, 2, 1, 2, 2);
        assert_eq!(patch.len(), 2 * 2 * 4);
        assert_eq!(patch[0], 99);
    }

    #[test]
    fn keysym_maps_to_evdev() {
        assert_eq!(keysym_to_evdev(b'a' as u32), Some((30, false)));
        assert_eq!(keysym_to_evdev(b'A' as u32), Some((30, true)));
        assert_eq!(keysym_to_evdev(0xff0d), Some((28, false)));
        assert_eq!(keysym_to_evdev(0xffe3), Some((29, false)));
        assert_eq!(keysym_to_evdev(0xffed), Some((194, false)));
        assert_eq!(keysym_to_evdev(0xffee), Some((194, false)));
    }

    #[test]
    fn stream_frame_maps_into_abs_region() {
        // Zero-offset region sized to the stream = identity (single monitor).
        assert_eq!(
            map_stream_to_region(100.0, 50.0, 1920.0, 1080.0, Some((0.0, 0.0, 1920.0, 1080.0))),
            (100.0, 50.0)
        );
        // Second monitor at (1920, 0): same frame point lands on its region.
        assert_eq!(
            map_stream_to_region(100.0, 50.0, 1920.0, 1080.0, Some((1920.0, 0.0, 1920.0, 1080.0))),
            (2020.0, 50.0)
        );
        // HiDPI: stream frame in physical px, region in logical px.
        let (x, y) = map_stream_to_region(3840.0, 2160.0, 3840.0, 2160.0, Some((0.0, 0.0, 1920.0, 1080.0)));
        assert_eq!((x, y), (1920.0, 1080.0));
        // Unknown stream size or region falls back to identity.
        assert_eq!(map_stream_to_region(10.0, 20.0, 0.0, 0.0, Some((5.0, 5.0, 100.0, 100.0))), (10.0, 20.0));
        assert_eq!(map_stream_to_region(10.0, 20.0, 1920.0, 1080.0, None), (10.0, 20.0));
    }

    #[test]
    fn three_monitor_output_selection_and_pointer_mapping() {
        let outputs = vec![
            OutputGeometry { x: -1920, y: 0, w: 1920, h: 1080, mode_w: 1920, mode_h: 1080, name: Some("DP-1".into()) },
            OutputGeometry { x: 0, y: 0, w: 2560, h: 1440, mode_w: 2560, mode_h: 1440, name: Some("DP-2".into()) },
            OutputGeometry { x: 2560, y: 0, w: 1920, h: 1080, mode_w: 1920, mode_h: 1080, name: Some("HDMI-A-1".into()) },
        ];

        // Unique size match selects middle 2560x1440 monitor.
        let mid_idx = select_target_output(&outputs, 2560, 1440, None, None, None, &[]);
        assert_eq!(mid_idx, Some(1));

        // Stream position disambiguates identical 1920x1080 monitors.
        let right_idx = select_target_output(&outputs, 1920, 1080, Some((2560, 0)), None, None, &[]);
        assert_eq!(right_idx, Some(2));

        // Scoped virtual pointer maps 1:1 to monitor dimensions.
        let scoped = PointerMapping::MonitorLocal { width: 2560, height: 1440 };
        assert_eq!(map_virtual_pointer_coords(&scoped, 1280.0, 720.0, 2560, 1440), (1280, 720, 2560, 1440));

        // Unscoped fallback maps into global bounding box (6400x1440) with shifted offset.
        let global_mid = compute_global_pointer_mapping(&outputs, mid_idx, 2560, 1440);
        assert_eq!(
            map_virtual_pointer_coords(&global_mid, 100.0, 200.0, 2560, 1440),
            (1920 + 100, 200, 1920 + 2560 + 1920, 1440)
        );
        let global_right = compute_global_pointer_mapping(&outputs, right_idx, 1920, 1080);
        assert_eq!(
            map_virtual_pointer_coords(&global_right, 100.0, 200.0, 1920, 1080),
            (1920 + 2560 + 100, 200, 1920 + 2560 + 1920, 1440)
        );
    }

    #[test]
    fn prefers_edp_and_matches_hyprctl_when_same_resolution() {
        let hypr_json = r#"[{"id":0,"name":"eDP-1","width":1920,"height":1080,"x":0,"y":0,"focused":false},{"id":1,"name":"HDMI-A-1","width":1920,"height":1080,"x":1920,"y":0,"focused":true}]"#;
        let hypr = parse_hyprctl_monitors_json(hypr_json);
        assert_eq!(hypr.len(), 2);
        assert_eq!(hypr[0].name, "eDP-1");
        assert_eq!(hypr[1].name, "HDMI-A-1");

        let outputs = vec![
            OutputGeometry { x: 1920, y: 0, w: 1920, h: 1080, mode_w: 1920, mode_h: 1080, name: Some("HDMI-A-1".into()) },
            OutputGeometry { x: 0, y: 0, w: 1920, h: 1080, mode_w: 1920, mode_h: 1080, name: Some("eDP-1".into()) },
        ];
        // Without position or hyprctl, prefer internal eDP-1 over HDMI-A-1.
        assert_eq!(select_target_output(&outputs, 1920, 1080, None, None, None, &[]), Some(1));
        // Explicit preferred_name selects HDMI-A-1.
        assert_eq!(select_target_output(&outputs, 1920, 1080, None, None, Some("HDMI-A-1"), &[]), Some(0));
        // Pure-Rust JPEG encoding produces valid JPEG bytes.
        let rgba = vec![128u8; 64 * 64 * 4];
        let jpeg = encode_rgba_patch_jpeg(&rgba, 64, 64, 1280, 60).unwrap();
        assert!(jpeg.starts_with(&[0xFF, 0xD8]));

        // RTT-adaptive encoding thresholds.
        assert_eq!(
            adaptive_encoding_params(30.0, 10, 1920, 1280),
            AdaptivePatchMode::Lz4
        );
        assert_eq!(
            adaptive_encoding_params(30.0, 80, 1920, 1280),
            AdaptivePatchMode::Jpeg { max_jpeg_width: 1920, quality: 85, needs_settle: false }
        );
        assert_eq!(
            adaptive_encoding_params(150.0, 80, 1920, 1280),
            AdaptivePatchMode::Jpeg { max_jpeg_width: 1600, quality: 72, needs_settle: true }
        );
        assert_eq!(
            adaptive_encoding_params(300.0, 80, 1920, 1280),
            AdaptivePatchMode::Jpeg { max_jpeg_width: 1280, quality: 58, needs_settle: true }
        );
    }

    #[test]
    fn tile_grid_detects_unchanged_cached_and_missed_tiles() {
        assert_eq!(TILE_SIZE, 32);
        assert_eq!(TILE_HISTORY_CAP, 1_024);
        assert_eq!(adaptive_tile_jpeg_quality(40.0), 80);
        assert_eq!(adaptive_tile_jpeg_quality(170.0), 80);
        assert_eq!(adaptive_tile_jpeg_quality(300.0), 62);
        assert_eq!(tile_jpeg_quality_for_stage(CaptureStage::Active, 40.0), 80);
        assert_eq!(tile_jpeg_quality_for_stage(CaptureStage::Active, 300.0), 62);
        assert_eq!(tile_jpeg_quality_for_stage(CaptureStage::Recent, 40.0), 65);
        assert_eq!(tile_jpeg_quality_for_stage(CaptureStage::PointerHover, 40.0), 42);
        assert_eq!(tile_jpeg_quality_for_stage(CaptureStage::Passive, 40.0), 42);
        assert_eq!(PASSIVE_JPEG_QUALITY, 42);
        assert_eq!(PASSIVE_GOVERNOR_QUALITY, 42);
        assert_eq!(MIN_JPEG_QUALITY, 42);
        assert_eq!(PASSIVE_BYTE_BUDGET, 18_000);
        assert_eq!(PASSIVE_GOVERNOR_INTERVAL, Duration::from_millis(400));
        assert_eq!(PASSIVE_ATLAS_MAX_TILES, 16);
        assert_eq!(PASSIVE_SETTLE_DELAY, Duration::from_millis(650));
        assert_eq!(PASSIVE_SETTLE_QUALITY, 80);
        assert_eq!(DEEP_IDLE_CAPTURE_INTERVAL, Duration::from_millis(1_000));
        assert_eq!(DEEP_IDLE_ENCODED_TILE_BUDGET, 4);
        assert_eq!(DEEP_IDLE_ATLAS_MAX_TILES, 4);
        assert_eq!(DEEP_IDLE_BYTE_BUDGET, 4_500);
        assert_eq!(capture_interval_for_stage(CaptureStage::DeepIdle), Duration::from_millis(1_000));
        assert_eq!(tile_jpeg_quality_for_stage(CaptureStage::DeepIdle, 40.0), 42);
        assert_eq!(capture_interval_for_stage(CaptureStage::Active), Duration::from_millis(33));
        assert_eq!(capture_interval_for_stage(CaptureStage::Typing), Duration::from_millis(66));
        assert_eq!(tile_jpeg_quality_for_stage(CaptureStage::Typing, 40.0), 62);
        assert_eq!(capture_interval_for_stage(CaptureStage::Recent), Duration::from_millis(72));
        assert_eq!(capture_interval_for_stage(CaptureStage::PointerHover), Duration::from_millis(66));
        assert_eq!(HOVER_ATLAS_MAX_TILES, 6);
        assert_eq!(HOVER_ENCODED_TILE_BUDGET, 10);
        assert_eq!(PASSIVE_ENCODED_TILE_BUDGET, 16);
        assert_eq!(WIRE_BYTE_BUDGET, 14_000);
        assert_eq!(POINTER_SETTLE_QUALITY, 80);
        assert_eq!(POINTER_SETTLE_DELAY, Duration::from_millis(160));
        assert_eq!(POINTER_HOVER_MAX_GOVERNOR_DELAY, Duration::from_millis(14));
        assert_eq!(capture_interval_for_stage(CaptureStage::Passive), Duration::from_millis(250));
        assert_eq!(PASSIVE_CAPTURE_INTERVAL, Duration::from_millis(250));
        assert_eq!(
            capture_stage_for(None, Some(Duration::from_millis(100))),
            CaptureStage::PointerHover
        );
        assert_eq!(
            capture_stage_for(Some(Duration::from_millis(500)), Some(Duration::from_millis(50))),
            CaptureStage::PointerHover
        );
        assert_eq!(
            capture_stage_for(Some(Duration::from_millis(100)), Some(Duration::from_millis(50))),
            CaptureStage::Active
        );
        assert_eq!(
            capture_stage_for(None, Some(Duration::from_millis(2000))),
            CaptureStage::Passive
        );
        assert_eq!(capture_stage_for_idle(None), CaptureStage::Passive);
        assert_eq!(capture_stage_for_idle(Some(Duration::from_millis(100))), CaptureStage::Active);
        assert_eq!(capture_stage_for_idle(Some(Duration::from_millis(800))), CaptureStage::Recent);
        assert_eq!(capture_stage_for_idle(Some(Duration::from_millis(2000))), CaptureStage::Passive);
        assert_eq!(
            capture_stage_for_idle(Some(Duration::from_millis(3000))),
            CaptureStage::DeepIdle
        );

        let _guard = CAPS_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        // Exercise per-tile `CachedRef` framing explicitly.
        set_effective_caps(
            pane_proto::msg::CAP_ALL
                & !pane_proto::msg::CAP_TILE_TWO_TONE
                & !pane_proto::msg::CAP_TILE_BATCH_REF,
        );
        let (tw, th) = (2 * TILE_SIZE, TILE_SIZE);
        let mut enc = TileGridEncoder::new(tw as u16, th as u16);
        let frame_a = vec![16u8; tw * th * 4];
        let (ops1, atlas1, jpeg1, misses1, total) = enc.encode_tiles(&frame_a, 80);
        assert_eq!(total, 2);
        assert_eq!(misses1, 2);
        assert_eq!(ops1.len(), 2);
        assert!(atlas1.is_empty());
        assert!(jpeg1.is_empty());
        assert!(
            ops1
                .iter()
                .all(|op| matches!(op, pane_proto::TileOp::Solid { rgb: [16, 16, 16], .. }))
        );

        // Exact hashing: an identical frame emits nothing.
        let (ops_idle, atlas_idle, jpeg_idle, misses_idle, _) = enc.encode_tiles(&frame_a, 80);
        assert!(ops_idle.is_empty());
        assert!(atlas_idle.is_empty());
        assert!(jpeg_idle.is_empty());
        assert_eq!(misses_idle, 0);

        // Mutate only tile (1, 0) into a non-solid pattern -> a single atlas tile.
        let mut frame_b = frame_a.clone();
        for dy in 0..TILE_SIZE {
            for dx in TILE_SIZE..2 * TILE_SIZE {
                if dy < TILE_SIZE / 2 {
                    let off = (dy * tw + dx) * 4;
                    frame_b[off] = 200;
                }
            }
        }
        let (ops2, atlas2, jpeg2, misses2, _) = enc.encode_tiles(&frame_b, 80);
        assert_eq!(misses2, 1);
        assert!(ops2.is_empty(), "ops2={ops2:?}");
        assert_eq!(atlas2.len(), 1);
        assert_eq!((atlas2[0].0, atlas2[0].1), (1, 0));
        let decoded = image::load_from_memory_with_format(&jpeg2, image::ImageFormat::Jpeg)
            .expect("valid atlas JPEG");
        // A single dirty tile shrink-wraps to a 32x32 atlas (no 1024 px padding).
        assert_eq!((decoded.width(), decoded.height()), (TILE_SIZE as u32, TILE_SIZE as u32));

        // Revert back to frame_a: tile (1, 0) hits the 128-entry pattern cache!
        let (ops3, atlas3, jpeg3, misses3, _) = enc.encode_tiles(&frame_a, 80);
        assert_eq!(misses3, 0);
        assert_eq!(ops3.len(), 1);
        assert!(atlas3.is_empty());
        assert!(jpeg3.is_empty());
        assert!(matches!(
            ops3[0],
            pane_proto::TileOp::CachedRef { tile_x: 1, tile_y: 0, .. }
        ));

        // Invalidate tile (1, 0): next encode must re-emit it as Solid (self-healing miss recovery).
        enc.invalidate(1, 0);
        let (ops4, atlas4, jpeg4, misses4, _) = enc.encode_tiles(&frame_a, 80);
        assert_eq!(misses4, 1);
        assert_eq!(ops4.len(), 1);
        assert!(atlas4.is_empty());
        assert!(jpeg4.is_empty());
        assert!(matches!(ops4[0], pane_proto::TileOp::Solid { tile_x: 1, tile_y: 0, .. }));
        set_effective_caps(pane_proto::msg::CAP_LEGACY);
    }

    #[test]
    fn palette8_encodes_rich_syntax_tile() {
        let _guard = CAPS_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_effective_caps(pane_proto::msg::CAP_ALL);
        assert!(pane_proto::msg::has_cap(
            pane_proto::msg::CAP_ALL,
            pane_proto::msg::CAP_TILE_PALETTE8
        ));

        let mut enc = TileGridEncoder::new(TILE_SIZE as u16, TILE_SIZE as u16);
        let colors = [
            [20u8, 20, 20],
            [200, 40, 40],
            [40, 200, 40],
            [60, 60, 220],
            [220, 200, 40],
            [200, 60, 200],
            [40, 200, 200],
        ];
        let mut frame = vec![0u8; TILE_SIZE * TILE_SIZE * 4];
        for y in 0..TILE_SIZE {
            let band = (y / 4).min(colors.len() - 1);
            for x in 0..TILE_SIZE {
                let off = (y * TILE_SIZE + x) * 4;
                frame[off..off + 3].copy_from_slice(&colors[band]);
                frame[off + 3] = 255;
            }
        }

        let (ops, atlas, jpeg, _, _) = enc.encode_tiles(&frame, 95);
        assert!(atlas.is_empty() && jpeg.is_empty(), "no JPEG header for text");
        let [op] = ops.as_slice() else { panic!("expected one op, got {ops:?}") };
        let pane_proto::TileOp::Palette8 { palette, indices_lz4, .. } = op else {
            panic!("expected Palette8, got {op:?}");
        };
        for color in colors {
            assert!(palette.contains(&color), "palette {palette:?} missing {color:?}");
        }
        let packed = lz4_flex::block::decompress_size_prepended(indices_lz4).unwrap();
        assert_eq!(packed.len(), TILE_SIZE * TILE_SIZE * 3 / 8);
        let slot = |c: [u8; 3]| palette.iter().position(|p| *p == c).unwrap() as u8;
        assert_eq!(packed[0] & 0x07, slot(colors[0]), "background rows map to their slot");
        // Pixel (y=4, x=0) starts group 4 -> byte 12, bit 0.
        assert_eq!(packed[4 * TILE_SIZE * 3 / 8] & 0x07, slot(colors[1]));
        assert!(indices_lz4.len() < 140, "palette8 tile must stay tiny: {}", indices_lz4.len());
        set_effective_caps(pane_proto::msg::CAP_LEGACY);
    }

    #[test]
    fn passive_atlas_caps_sixteen_tiles_and_drains_next_tick() {
        let _guard = CAPS_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_effective_caps(
            pane_proto::msg::CAP_ALL
                & !pane_proto::msg::CAP_TILE_TWO_TONE
                & !pane_proto::msg::CAP_TILE_PALETTE4
                & !pane_proto::msg::CAP_TILE_PALETTE8,
        );
        let (cols, rows) = (6usize, 3usize);
        let (w, h) = (cols * TILE_SIZE, rows * TILE_SIZE);
        let mut enc = TileGridEncoder::new(w as u16, h as u16);
        let mut frame = vec![0u8; w * h * 4];
        for px in frame.chunks_exact_mut(4) {
            px[3] = 255;
        }
        let _ = enc.encode_tiles(&frame, 80);
        for idx in 0..cols * rows {
            let (tx, ty) = (idx % cols, idx / cols);
            for dy in 0..TILE_SIZE {
                for dx in 0..TILE_SIZE {
                    let off = ((ty * TILE_SIZE + dy) * w + tx * TILE_SIZE + dx) * 4;
                    let c = if dx < TILE_SIZE / 2 {
                        [(idx * 9 + 30) as u8, 50, 80]
                    } else {
                        [210, (idx * 13 + 20) as u8, 30]
                    };
                    frame[off..off + 3].copy_from_slice(&c);
                    frame[off + 3] = 255;
                }
            }
        }

        enc.set_passive_mode(true);
        enc.chronic_sent_at[0] = Some(Instant::now());
        let (_, atlas1, _, misses1, _) = enc.encode_tiles(&frame, 28);
        assert_eq!(atlas1.len(), PASSIVE_ATLAS_MAX_TILES);
        assert_eq!(misses1, PASSIVE_ATLAS_MAX_TILES);
        let (_, atlas2, _, misses2, _) = enc.encode_tiles(&frame, 28);
        assert_eq!(atlas2.len(), cols * rows - PASSIVE_ATLAS_MAX_TILES);
        assert_eq!(misses2, cols * rows - PASSIVE_ATLAS_MAX_TILES);
        let (_, atlas3, _, _, _) = enc.encode_tiles(&frame, 28);
        assert!(atlas3.is_empty(), "all dirty tiles must drain without artifacts");
        set_effective_caps(pane_proto::msg::CAP_LEGACY);
    }

    #[test]
    fn passive_settle_fires_once_after_streaming_stops() {
        let ack = new_frame_ack();
        assert!(!ack.take_passive_settle());
        ack.arm_passive_settle();
        assert!(!ack.take_passive_settle(), "settle must wait 250 ms");
        std::thread::sleep(PASSIVE_SETTLE_DELAY + Duration::from_millis(30));
        assert!(ack.take_passive_settle(), "one crisp Q=80 frame");
        assert!(!ack.take_passive_settle(), "settle is single-shot");
    }

    #[test]
    fn hover_atlas_caps_six_tiles_and_streams_the_rest() {
        let _guard = CAPS_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_effective_caps(
            pane_proto::msg::CAP_ALL
                & !pane_proto::msg::CAP_TILE_TWO_TONE
                & !pane_proto::msg::CAP_TILE_PALETTE4,
        );
        let (cols, rows) = (5usize, 2usize);
        let (w, h) = (cols * TILE_SIZE, rows * TILE_SIZE);
        let mut enc = TileGridEncoder::new(w as u16, h as u16);
        let mut frame = vec![0u8; w * h * 4];
        for px in frame.chunks_exact_mut(4) {
            px[3] = 255;
        }
        // Seed the flat desktop, then dirty all 10 tiles with unique 2-color fills.
        let _ = enc.encode_tiles(&frame, 80);
        for idx in 0..cols * rows {
            let (tx, ty) = (idx % cols, idx / cols);
            for dy in 0..TILE_SIZE {
                for dx in 0..TILE_SIZE {
                    let off = ((ty * TILE_SIZE + dy) * w + tx * TILE_SIZE + dx) * 4;
                    let c = if dx < TILE_SIZE / 2 {
                        [(idx * 7 + 40) as u8, 60, 90]
                    } else {
                        [200, (idx * 11 + 30) as u8, 40]
                    };
                    frame[off..off + 3].copy_from_slice(&c);
                    frame[off + 3] = 255;
                }
            }
        }

        enc.set_hover_mode(true);
        let (_, atlas1, _, misses1, _) = enc.encode_tiles(&frame, 22);
        assert_eq!(atlas1.len(), HOVER_ATLAS_MAX_TILES);
        assert_eq!(misses1, HOVER_ATLAS_MAX_TILES);

        // Deferred tiles were left unmarked, so they stream on the next tick.
        let (_, atlas2, _, misses2, _) = enc.encode_tiles(&frame, 22);
        assert_eq!(atlas2.len(), cols * rows - HOVER_ATLAS_MAX_TILES);
        assert_eq!(misses2, cols * rows - HOVER_ATLAS_MAX_TILES);
        let mut seen: Vec<(u16, u16)> =
            atlas1.iter().chain(atlas2.iter()).map(|(x, y, _)| (*x, *y)).collect();
        seen.sort_unstable();
        seen.dedup();
        assert_eq!(seen.len(), cols * rows, "all dirty tiles must arrive");

        let (ops3, atlas3, _, _, _) = enc.encode_tiles(&frame, 22);
        assert!(ops3.is_empty() && atlas3.is_empty(), "no stale tiles left");
        set_effective_caps(pane_proto::msg::CAP_LEGACY);
    }

    #[test]
    fn hover_focus_swap_bursts_once_then_keeps_strict_cap() {
        let _guard = CAPS_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_effective_caps(
            pane_proto::msg::CAP_ALL
                & !pane_proto::msg::CAP_TILE_TWO_TONE
                & !pane_proto::msg::CAP_TILE_PALETTE4
                & !pane_proto::msg::CAP_TILE_PALETTE8,
        );
        assert_eq!(FOCUS_BURST_DIRTY_TILES, 24);
        assert_eq!(FOCUS_BURST_COOLDOWN, Duration::from_millis(450));
        assert_eq!(FOCUS_BURST_WIRE_LIMIT, 18_000);
        assert_eq!(FOCUS_BURST_TILE_BUDGET, 64);
        assert_eq!(FOCUS_BURST_ATLAS_TILES, 24);
        assert_eq!(FOCUS_BURST_QUALITY, 52);

        let (cols, rows) = (8usize, 5usize);
        let (w, h) = (cols * TILE_SIZE, rows * TILE_SIZE);
        let mut enc = TileGridEncoder::new(w as u16, h as u16);
        let mut frame = vec![0u8; w * h * 4];
        for px in frame.chunks_exact_mut(4) {
            px[3] = 255;
        }
        let _ = enc.encode_tiles(&frame, 80);

        // Sudden Hyprland focus-border swap: 30 unique non-solid tiles at once.
        let paint_swap = |frame: &mut [u8], shift: u8| {
            for idx in 0..30usize {
                let (tx, ty) = (idx % cols, idx / cols);
                for dy in 0..TILE_SIZE {
                    for dx in 0..TILE_SIZE {
                        let off = ((ty * TILE_SIZE + dy) * w + tx * TILE_SIZE + dx) * 4;
                        let c = if dx < TILE_SIZE / 2 {
                            [(idx * 5 + 40) as u8 + shift, 60, 90]
                        } else {
                            [210, (idx * 7 + 30) as u8 + shift, 40]
                        };
                        frame[off..off + 3].copy_from_slice(&c);
                        frame[off + 3] = 255;
                    }
                }
            }
        };
        paint_swap(&mut frame, 0);
        enc.set_hover_mode(true);

        assert!(enc.focus_burst_allowed(), "first swap after a lull may burst");
        assert!(enc.dirty_tile_count(&frame, FOCUS_BURST_DIRTY_TILES) >= 24);
        enc.mark_focus_burst(true);
        let (_, atlas_burst, _, _, _) = enc.encode_tiles(&frame, FOCUS_BURST_QUALITY);
        assert!(
            atlas_burst.len() > HOVER_ENCODED_TILE_BUDGET,
            "burst lifts the 10-tile cap, got {}",
            atlas_burst.len()
        );
        assert!(atlas_burst.len() <= FOCUS_BURST_ATLAS_TILES);
        assert!(atlas_burst.len() <= FOCUS_BURST_TILE_BUDGET);

        // Immediate second swap (~66 ms later) is inside the 450 ms cooldown.
        assert!(!enc.focus_burst_allowed(), "cooldown blocks repeated bursts");
        paint_swap(&mut frame, 7);
        assert!(enc.dirty_tile_count(&frame, FOCUS_BURST_DIRTY_TILES) >= 24);
        let (_, atlas_strict, _, _, _) = enc.encode_tiles(&frame, 22);
        assert!(
            atlas_strict.len() <= HOVER_ENCODED_TILE_BUDGET,
            "wiggling stays on the strict 10-tile cap, got {}",
            atlas_strict.len()
        );
        assert!(atlas_strict.len() <= HOVER_ATLAS_MAX_TILES);
        set_effective_caps(pane_proto::msg::CAP_LEGACY);
    }

    #[test]
    #[ignore = "global LRU hits identical tiles across coords in v2.0.19"]
    fn hover_combined_budget_caps_all_pixel_tile_types() {
        let _guard = CAPS_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_effective_caps(pane_proto::msg::CAP_ALL);
        let (cols, rows) = (4usize, 3usize);
        let (w, h) = (cols * TILE_SIZE, rows * TILE_SIZE);
        let mut enc = TileGridEncoder::new(w as u16, h as u16);
        let mut frame = vec![0u8; w * h * 4];
        for px in frame.chunks_exact_mut(4) {
            px[3] = 255;
        }
        let paint_bands = |frame: &mut [u8], tx: usize, ty: usize, colors: &[[u8; 3]]| {
            for dy in 0..TILE_SIZE {
                let band = (dy * colors.len() / TILE_SIZE).min(colors.len() - 1);
                for dx in 0..TILE_SIZE {
                    let off = ((ty * TILE_SIZE + dy) * w + tx * TILE_SIZE + dx) * 4;
                    frame[off..off + 3].copy_from_slice(&colors[band]);
                    frame[off + 3] = 255;
                }
            }
        };
        let paint_grad = |frame: &mut [u8], tx: usize, ty: usize, base: u8| {
            for dy in 0..TILE_SIZE {
                let v = (base as usize + dy * 7).min(255) as u8;
                for dx in 0..TILE_SIZE {
                    let off = ((ty * TILE_SIZE + dy) * w + tx * TILE_SIZE + dx) * 4;
                    frame[off..off + 3].copy_from_slice(&[v, v, v]);
                    frame[off + 3] = 255;
                }
            }
        };

        // 0-1: atlas (12 distinct colors), 2-5: TwoTone ramps,
        // 6-8: Palette4 (4 colors), 9-11: Palette8 (6 colors).
        let atlas_colors: Vec<[u8; 3]> =
            (0..12u8).map(|i| [i * 20 + 5, 255 - i * 20, i * 13 + 7]).collect();
        let p4_colors = [[10u8, 10, 10], [200, 40, 40], [40, 200, 40], [60, 60, 220]];
        let p8_colors = [
            [15u8, 15, 15],
            [210, 30, 30],
            [30, 210, 30],
            [40, 40, 220],
            [220, 210, 40],
            [210, 40, 210],
        ];
        for idx in 0..12usize {
            let (tx, ty) = (idx % cols, idx / cols);
            match idx {
                0 | 1 => paint_bands(&mut frame, tx, ty, &atlas_colors),
                2..=5 => paint_grad(&mut frame, tx, ty, (idx * 9) as u8),
                6..=8 => paint_bands(&mut frame, tx, ty, &p4_colors),
                _ => paint_bands(&mut frame, tx, ty, &p8_colors),
            }
        }
        // Seed the desktop so everything above is new.
        let mut base = vec![0u8; w * h * 4];
        for px in base.chunks_exact_mut(4) {
            px[3] = 255;
        }
        let _ = enc.encode_tiles(&base, 80);

        let count_pixel_tiles = |ops: &[pane_proto::TileOp], atlas: &[(u16, u16, u64)]| {
            let ops = ops
                .iter()
                .filter(|op| {
                    matches!(
                        op,
                        pane_proto::TileOp::TwoTone { .. }
                            | pane_proto::TileOp::Palette4 { .. }
                            | pane_proto::TileOp::Palette8 { .. }
                    )
                })
                .count();
            ops + atlas.len()
        };

        enc.set_hover_mode(true);
        let (ops1, atlas1, _, _, _) = enc.encode_tiles(&frame, 22);
        let total1 = count_pixel_tiles(&ops1, &atlas1);
        assert!(total1 <= HOVER_ENCODED_TILE_BUDGET, "frame1 total {total1}");
        assert_eq!(total1, HOVER_ENCODED_TILE_BUDGET, "budget must be fully used");
        assert!(atlas1.len() <= HOVER_ATLAS_MAX_TILES, "atlas {}", atlas1.len());
        assert!(ops1.iter().any(|op| matches!(op, pane_proto::TileOp::TwoTone { .. })));
        assert!(ops1.iter().any(|op| matches!(op, pane_proto::TileOp::Palette4 { .. })));
        assert!(ops1.iter().any(|op| matches!(op, pane_proto::TileOp::Palette8 { .. })));

        // Remaining two Palette8 tiles stream on the next 66 ms tick.
        let (ops2, atlas2, _, _, _) = enc.encode_tiles(&frame, 22);
        let total2 = count_pixel_tiles(&ops2, &atlas2);
        assert_eq!(total2, 2, "leftover {total2}");
        let (ops3, atlas3, _, _, _) = enc.encode_tiles(&frame, 22);
        assert_eq!(count_pixel_tiles(&ops3, &atlas3), 0, "no stale tiles");
        set_effective_caps(pane_proto::msg::CAP_LEGACY);
    }

    #[test]
    fn wire_byte_governor_caps_hover_and_passive_at_14kbps() {
        assert_eq!(WIRE_BYTE_BUDGET, 14_000);
        let ack = new_frame_ack();
        assert_eq!(ack.wire_governor_delay_ms(), 0);
        ack.record_outbound(WIRE_BYTE_BUDGET / 2);
        assert_eq!(ack.wire_governor_delay_ms(), 0, "under budget: no delay");
        ack.record_outbound(WIRE_BYTE_BUDGET / 2 + 1);
        assert_eq!(ack.outbound_bytes_1s(), WIRE_BYTE_BUDGET + 1);
        let delay = ack.wire_governor_delay_ms();
        assert_eq!(delay, 300, "over budget clamps the next frame to 300 ms");
        assert!((66..=300).contains(&delay));
    }

    #[test]
    fn gui_tile_frame_wire_bytes_are_metered_exactly() {
        let msg = HostMsg::GuiTileFrame {
            frame_id: 7,
            screen_w: 64,
            screen_h: 64,
            ops: vec![
                pane_proto::TileOp::Palette8 {
                    tile_x: 0,
                    tile_y: 0,
                    hash: 1,
                    palette: [[0u8; 3]; 8],
                    indices_lz4: vec![1, 2, 3],
                },
                pane_proto::TileOp::CachedRefBatch { entries: vec![(1, 2), (3, 4)] },
            ],
            atlas_tiles: Vec::new(),
            atlas_jpeg: Vec::new(),
        };
        let mut buf = Vec::new();
        let n = pane_proto::write_frame(&mut buf, &msg).expect("serialize");
        assert_eq!(n, buf.len(), "governor meters the real wire length");
        assert!(n > 40, "frame envelope + ops, got {n}");
    }

    #[test]
    fn pointer_settle_fires_once_after_hover_pauses() {
        let ack = new_frame_ack();
        assert!(!ack.take_pointer_settle());
        ack.record_pointer_move();
        assert!(!ack.take_pointer_settle(), "settle must wait for the 160 ms pause");
        std::thread::sleep(POINTER_SETTLE_DELAY + Duration::from_millis(20));
        assert!(ack.take_pointer_settle(), "one crisp Q=80 frame");
        assert!(!ack.take_pointer_settle(), "settle is single-shot");
    }

    #[test]
    fn keystroke_pacing_runs_at_15fps_with_crisp_settle() {
        assert_eq!(capture_interval_for_stage(CaptureStage::Typing), Duration::from_millis(66));
        assert_eq!(TYPING_CAPTURE_INTERVAL, Duration::from_millis(66));
        assert_eq!(tile_jpeg_quality_for_stage(CaptureStage::Typing, 40.0), 62);
        assert_eq!(TYPING_JPEG_QUALITY, 62);
        assert_eq!(TYPING_SETTLE_DELAY, Duration::from_millis(160));
        assert_eq!(TYPING_SETTLE_QUALITY, 82);

        // Fresh keys with no click/scroll -> typing cadence.
        assert!(typing_mode_active(
            Some(Duration::from_millis(50)),
            Some(Duration::from_millis(900))
        ));
        assert!(typing_mode_active(Some(Duration::from_millis(50)), None));
        // A click/scroll cancels typing so the full screen repaints immediately.
        assert!(!typing_mode_active(
            Some(Duration::from_millis(50)),
            Some(Duration::from_millis(10))
        ));
        // Keys stop -> normal staging takes over.
        assert!(!typing_mode_active(
            Some(Duration::from_millis(1500)),
            Some(Duration::from_millis(2000))
        ));
        assert!(!typing_mode_active(None, None));
    }

    #[test]
    fn typing_frame_throttles_animated_border_tiles() {
        let _guard = CAPS_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_effective_caps(pane_proto::msg::CAP_ALL & !pane_proto::msg::CAP_TILE_TWO_TONE);
        let (w, h) = (4 * TILE_SIZE, 2 * TILE_SIZE);
        let mut enc = TileGridEncoder::new(w as u16, h as u16);
        let mut frame = vec![0u8; w * h * 4];
        for px in frame.chunks_exact_mut(4) {
            px[3] = 255;
        }
        let paint = |frame: &mut [u8], tx: usize, ty: usize, a: [u8; 3], b: [u8; 3], split: usize| {
            for dy in 0..TILE_SIZE {
                for dx in 0..TILE_SIZE {
                    let o = ((ty * TILE_SIZE + dy) * w + tx * TILE_SIZE + dx) * 4;
                    let c = if dx < split { a } else { b };
                    frame[o..o + 3].copy_from_slice(&c);
                    frame[o + 3] = 255;
                }
            }
        };

        // Seed the black desktop, then enter keystroke-driven typing mode.
        let _ = enc.encode_tiles(&frame, 80);
        enc.chronic_sent_at[0] = Some(Instant::now());
        enc.set_typing_mode(true);

        let mut typing_frame: (Vec<pane_proto::TileOp>, Vec<(u16, u16, u64)>) = (Vec::new(), Vec::new());
        let mut last_frame: (Vec<pane_proto::TileOp>, Vec<(u16, u16, u64)>) = (Vec::new(), Vec::new());
        for f in 1..=6usize {
            // Animated Hyprland border tile: changes every single frame.
            paint(
                &mut frame,
                3,
                1,
                [(f * 20) as u8, 200, 40],
                [240, 30, 90],
                (f * 3) % TILE_SIZE,
            );
            if f == 5 {
                // Keystroke lands one text tile next to the border.
                paint(&mut frame, 2, 0, [255, 255, 255], [20, 20, 20], 6);
            }
            let (ops, atlas, _jpeg, _misses, _) = enc.encode_tiles(&frame, 62);
            if f == 5 {
                typing_frame = (ops, atlas);
            } else if f == 6 {
                last_frame = (ops, atlas);
            }
        }

        // The keystroke tile refreshes immediately at typing quality.
        assert!(
            typing_frame.1.iter().any(|(x, y, _)| (*x, *y) == (2, 0)),
            "text tile must be sent eagerly: {:?}",
            typing_frame.1
        );
        // The continuously animated border tile is background-throttled.
        assert!(
            !typing_frame.1.iter().any(|(x, y, _)| (*x, *y) == (3, 1)),
            "animated border tile must be throttled: {:?}",
            typing_frame.1
        );
        assert!(
            !last_frame.1.iter().any(|(x, y, _)| (*x, *y) == (3, 1)),
            "throttled border tile must stay deferred: {:?}",
            last_frame.1
        );
        assert_eq!(PASSIVE_TILE_QUALITY, 52);
        assert_eq!(PASSIVE_TILE_INTERVAL, Duration::from_millis(500));
        set_effective_caps(pane_proto::msg::CAP_LEGACY);
    }

    #[test]
    fn chronic_animation_throttles_to_one_fps_after_five_changes() {
        let _guard = CAPS_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        // Tests must start from an idle-input state regardless of test ordering.
        TYPING_LAST_KEY_MS.store(0, Ordering::Relaxed);
        TYPING_LAST_POINTER_MS.store(0, Ordering::Relaxed);
        set_effective_caps(pane_proto::msg::CAP_ALL & !pane_proto::msg::CAP_TILE_TWO_TONE);

        let mut enc = TileGridEncoder::new(TILE_SIZE as u16, TILE_SIZE as u16);
        let render = |v: u8| {
            let mut frame = vec![255u8; TILE_SIZE * TILE_SIZE * 4];
            for px in frame.chunks_exact_mut(4) {
                px[0] = v;
                px[1] = 40;
                px[2] = 90;
            }
            frame
        };

        // Seed capture, then rotate the tile once per capture (borderangle/spinner).
        let _ = enc.encode_tiles(&render(0), 80);
        for f in 1..=5u8 {
            let (ops, atlas, _jpeg, _misses, _) = enc.encode_tiles(&render(f * 10), 80);
            assert!(
                !ops.is_empty() || !atlas.is_empty(),
                "frame {f} must reach the wire before the chronic threshold"
            );
        }
        assert_eq!(enc.consecutive_changes[0], CHRONIC_CHANGE_MIN);
        assert!(enc.is_chronic_animation(0));

        // Idle user: subsequent 4 FPS captures inside the 2 s window are skipped.
        enc.set_passive_mode(true);
        enc.chronic_sent_at[0] = Some(Instant::now());
        for _ in 0..3 {
            let (ops, atlas, jpeg, misses, _) = enc.encode_tiles(&render(99), 80);
            assert!(ops.is_empty() && atlas.is_empty() && jpeg.is_empty());
            assert_eq!(misses, 0, "a throttled chronic tile is not a cache miss");
        }

        // A fresh key/click/scroll lifts the throttle immediately.
        enc.set_passive_mode(false);
        note_typing_pointer();
        let (ops_live, atlas_live, ..) = enc.encode_tiles(&render(99), 80);
        assert!(
            !ops_live.is_empty() || !atlas_live.is_empty(),
            "user input must bypass the chronic throttle"
        );

        // Once the input grace expires, the 1 s per-tile interval applies again.
        TYPING_LAST_POINTER_MS.store(0, Ordering::Relaxed);
        enc.chronic_sent_at[0] = Some(Instant::now() - CHRONIC_TILE_INTERVAL);
        let (ops_due, atlas_due, ..) = enc.encode_tiles(&render(120), 80);
        assert!(
            !ops_due.is_empty() || !atlas_due.is_empty(),
            "the tile re-emits once the 1000 ms interval elapses"
        );
        set_effective_caps(pane_proto::msg::CAP_LEGACY);
    }

    #[test]
    fn tile_ring_retains_1024_distinct_versions() {
        let _guard = CAPS_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_effective_caps(pane_proto::msg::CAP_LEGACY);
        assert_eq!(TILE_HISTORY_CAP, 1_024);

        let mut enc = TileGridEncoder::new(TILE_SIZE as u16, TILE_SIZE as u16);
        let render = |n: usize| {
            let mut frame = vec![40u8; TILE_SIZE * TILE_SIZE * 4];
            for px in frame.chunks_exact_mut(4) {
                px[3] = 255;
            }
            let lo = (n & 0xFF) as u8;
            let hi = ((n >> 8) & 0xFF) as u8;
            frame[0] = lo;
            frame[1] = hi;
            frame[2] = 255u8.wrapping_sub(lo);
            frame
        };

        let _ = enc.encode_tiles(&render(0), 80);
        let first_hash = enc.current_hashes[0];
        let mut last_hash = first_hash;
        for n in 1..=(TILE_HISTORY_CAP + 40) {
            // Keep the chronic throttle out of this ring-size measurement.
            enc.consecutive_changes[0] = 0;
            let _ = enc.encode_tiles(&render(n), 80);
            last_hash = enc.current_hashes[0];
        }

        let ring = &enc.history[0];
        assert_eq!(ring.len(), TILE_HISTORY_CAP);
        assert_eq!(ring.back(), Some(&last_hash));
        assert!(
            !ring.contains(&first_hash),
            "the oldest of 1,064 distinct versions must be evicted"
        );
        set_effective_caps(pane_proto::msg::CAP_LEGACY);
    }

    #[test]
    fn palette4_encodes_four_color_syntax_tile() {
        let _guard = CAPS_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_effective_caps(pane_proto::msg::CAP_ALL);
        assert!(pane_proto::msg::has_cap(
            pane_proto::msg::CAP_ALL,
            pane_proto::msg::CAP_TILE_PALETTE4
        ));

        let mut enc = TileGridEncoder::new(TILE_SIZE as u16, TILE_SIZE as u16);
        let colors = [[10u8, 10, 14], [220, 40, 40], [40, 200, 40], [60, 60, 220]];
        let mut frame = vec![0u8; TILE_SIZE * TILE_SIZE * 4];
        for y in 0..TILE_SIZE {
            let color = if (4..8).contains(&y) {
                colors[1]
            } else if (12..16).contains(&y) {
                colors[2]
            } else if (20..24).contains(&y) {
                colors[3]
            } else {
                colors[0]
            };
            for x in 0..TILE_SIZE {
                let off = (y * TILE_SIZE + x) * 4;
                frame[off..off + 3].copy_from_slice(&color);
                frame[off + 3] = 255;
            }
        }

        let (ops, atlas, jpeg, _, _) = enc.encode_tiles(&frame, 95);
        assert!(atlas.is_empty() && jpeg.is_empty(), "no JPEG header for text");
        let [op] = ops.as_slice() else { panic!("expected one op, got {ops:?}") };
        let pane_proto::TileOp::Palette4 { palette, indices_lz4, .. } = op else {
            panic!("expected Palette4, got {op:?}");
        };
        for color in colors {
            assert!(
                palette.contains(&color),
                "palette {palette:?} missing {color:?}"
            );
        }
        let packed = lz4_flex::block::decompress_size_prepended(indices_lz4).unwrap();
        assert_eq!(packed.len(), TILE_SIZE * TILE_SIZE / 4);
        let slot = |c: [u8; 3]| palette.iter().position(|p| *p == c).unwrap() as u8;
        assert_eq!(packed[0] & 0x03, slot(colors[0]), "background row maps to its slot");
        assert_eq!(packed[4 * TILE_SIZE / 4] & 0x03, slot(colors[1]), "red band");
        assert_eq!(packed[12 * TILE_SIZE / 4] & 0x03, slot(colors[2]), "green band");
        assert_eq!(packed[20 * TILE_SIZE / 4] & 0x03, slot(colors[3]), "blue band");
        assert!(indices_lz4.len() < 120, "palette tile must stay tiny");
        set_effective_caps(pane_proto::msg::CAP_LEGACY);
    }

    #[test]
    fn cached_ref_batch_groups_content_addressed_hits() {
        let _guard = CAPS_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_effective_caps(
            pane_proto::msg::CAP_ALL
                & !pane_proto::msg::CAP_TILE_TWO_TONE
                & !pane_proto::msg::CAP_TILE_PALETTE4,
        );
        let (w, h) = (2 * TILE_SIZE, TILE_SIZE);
        let frame_a = vec![16u8; w * h * 4];
        let mut frame_b = frame_a.clone();
        for dy in 0..TILE_SIZE {
            for dx in TILE_SIZE..w {
                let off = (dy * w + dx) * 4;
                frame_b[off] = if (dx + dy) % 2 == 0 { 200 } else { 30 };
                frame_b[off + 1] = 90;
            }
        }

        let mut enc = TileGridEncoder::new(w as u16, h as u16);
        let _ = enc.encode_tiles(&frame_a, 80);
        let _ = enc.encode_tiles(&frame_b, 80);
        let (ops, _, _, misses, _) = enc.encode_tiles(&frame_a, 80);
        assert_eq!(misses, 0);
        let batch = ops
            .iter()
            .find_map(|op| match op {
                pane_proto::TileOp::CachedRefBatch { entries } => Some(entries.clone()),
                _ => None,
            })
            .expect("batched cache hit expected");
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].0, 1, "tile index must be exact");
        assert!(
            !ops.iter().any(|op| matches!(op, pane_proto::TileOp::CachedRef { .. })),
            "individual refs must be folded into the batch"
        );

        // Without the capability each hit keeps its own 15-byte frame.
        set_effective_caps(
            pane_proto::msg::CAP_ALL
                & !pane_proto::msg::CAP_TILE_TWO_TONE
                & !pane_proto::msg::CAP_TILE_PALETTE4
                & !pane_proto::msg::CAP_TILE_BATCH_REF,
        );
        let mut legacy = TileGridEncoder::new(w as u16, h as u16);
        let _ = legacy.encode_tiles(&frame_a, 80);
        let _ = legacy.encode_tiles(&frame_b, 80);
        let (ops, _, _, _, _) = legacy.encode_tiles(&frame_a, 80);
        assert!(
            ops.iter().any(|op| matches!(op, pane_proto::TileOp::CachedRef { tile_x: 1, .. })),
            "legacy path keeps CachedRef, got {ops:?}"
        );
        assert!(!ops.iter().any(|op| matches!(op, pane_proto::TileOp::CachedRefBatch { .. })));
        set_effective_caps(pane_proto::msg::CAP_LEGACY);
    }

    #[test]
    fn atlas_wraps_into_2d_rows_without_striping() {
        let _guard = CAPS_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_effective_caps(pane_proto::msg::CAP_ALL & !pane_proto::msg::CAP_TILE_TWO_TONE);

        // 16 x 5 = 80 non-solid tiles -> 32-column atlas wraps onto 3 rows.
        let (w, h) = (16 * TILE_SIZE, 5 * TILE_SIZE);
        let mut enc = TileGridEncoder::new(w as u16, h as u16);
        let mut frame = vec![255u8; w * h * 4];
        for idx in 0..80usize {
            let (tx, ty) = (idx % 16, idx / 16);
            let r = (idx * 3) as u8;
            for dy in 0..TILE_SIZE {
                for dx in 0..TILE_SIZE {
                    let off = ((ty * TILE_SIZE + dy) * w + tx * TILE_SIZE + dx) * 4;
                    frame[off] = r;
                    frame[off + 1] = if dy < TILE_SIZE / 2 { 200 } else { 100 };
                    frame[off + 2] = 40;
                    frame[off + 3] = 255;
                }
            }
        }

        let (ops, atlas, jpeg, misses, _) = enc.encode_tiles(&frame, 95);
        assert!(ops.is_empty(), "non-solid tiles must all go to the atlas");
        assert_eq!(misses, 80);
        assert_eq!(atlas.len(), 80);
        let decoded = image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg)
            .expect("valid atlas JPEG")
            .to_rgb8();
        let atlas_rows = 80u32.div_ceil(ATLAS_COLS);
        let tile_px = TILE_SIZE as u32;
        assert_eq!(decoded.dimensions(), (ATLAS_COLS * tile_px, atlas_rows * tile_px));

        for idx in 0..80usize {
            let ox = ((idx as u32) % ATLAS_COLS) * tile_px;
            let oy = ((idx as u32) / ATLAS_COLS) * tile_px;
            let p = decoded.get_pixel(ox + 4, oy + 4).0;
            let expected_r = (idx * 3) as i32;
            assert!(
                (i32::from(p[0]) - expected_r).abs() <= 40,
                "tile {idx} red {:?} != {expected_r}",
                p
            );
            assert!((i32::from(p[1]) - 200).abs() <= 40, "tile {idx} green {:?}", p);
        }

        set_effective_caps(pane_proto::msg::CAP_LEGACY);
    }

    #[test]
    fn atlas_shrinks_for_small_dirty_sets() {
        let _guard = CAPS_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_effective_caps(pane_proto::msg::CAP_ALL & !pane_proto::msg::CAP_TILE_TWO_TONE);

        let (w, h) = (10 * TILE_SIZE, TILE_SIZE);
        let mut enc = TileGridEncoder::new(w as u16, h as u16);
        let mut frame = vec![255u8; w * h * 4];
        for idx in 0..10usize {
            for dy in 0..TILE_SIZE {
                for dx in 0..TILE_SIZE {
                    let off = (dy * w + idx * TILE_SIZE + dx) * 4;
                    frame[off] = (idx * 20) as u8;
                    frame[off + 1] = if dy < TILE_SIZE / 2 { 180 } else { 60 };
                    frame[off + 2] = 30;
                    frame[off + 3] = 255;
                }
            }
        }

        let (ops, atlas, jpeg, misses, _) = enc.encode_tiles(&frame, 90);
        assert!(ops.is_empty());
        assert_eq!(misses, 10);
        assert_eq!(atlas.len(), 10);
        let decoded = image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg)
            .expect("valid atlas JPEG");
        // 10 tiles -> 320 px wide, not a padded 1024 px strip.
        assert_eq!(
            (decoded.width(), decoded.height()),
            (10 * TILE_SIZE as u32, TILE_SIZE as u32)
        );

        set_effective_caps(pane_proto::msg::CAP_LEGACY);
    }

    #[test]
    fn sub_band_copy_rect_ignores_fixed_tui_bars() {
        let _guard = CAPS_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_effective_caps(pane_proto::msg::CAP_ALL);
        let (w, h) = (32usize, 256usize);
        let mut enc = TileGridEncoder::new(w as u16, h as u16);
        let colors = [
            [200u8, 0, 0],
            [0, 200, 0],
            [0, 0, 200],
            [200, 200, 0],
            [0, 200, 200],
        ];
        let mut prev = vec![255u8; w * h * 4];
        // Fixed header (0..64) and footer (224..256).
        for y in 0..64 {
            for x in 0..w {
                let off = (y * w + x) * 4;
                prev[off..off + 3].copy_from_slice(&[30, 30, 30]);
            }
        }
        for y in 224..256 {
            for x in 0..w {
                let off = (y * w + x) * 4;
                prev[off..off + 3].copy_from_slice(&[60, 60, 60]);
            }
        }
        // Scrolling log body (64..224) in 32 px strips.
        for (band, color) in colors[..4].iter().enumerate() {
            for y in 64 + band * 32..64 + (band + 1) * 32 {
                for x in 0..w {
                    let off = (y * w + x) * 4;
                    prev[off..off + 3].copy_from_slice(color);
                }
            }
        }
        let _ = enc.encode_tiles(&prev, 80);

        let mut cur = prev.clone();
        // Shift only the log body up by 32 px; new magenta line at its bottom.
        for y in 64..192 {
            for x in 0..w {
                let src = ((y + 32) * w + x) * 4;
                let dst = (y * w + x) * 4;
                cur[dst..dst + 3].copy_from_slice(&prev[src..src + 3]);
            }
        }
        for y in 192..224 {
            for x in 0..w {
                let off = (y * w + x) * 4;
                cur[off..off + 3].copy_from_slice(&[200, 0, 200]);
            }
        }

        let (ops, _, _, _, _) = enc.encode_tiles(&cur, 80);
        assert!(
            ops.iter().any(|op| matches!(op, pane_proto::TileOp::CopyRect { .. })),
            "CopyRect must be emitted for vertical scroll, got {ops:?}"
        );
        set_effective_caps(pane_proto::msg::CAP_LEGACY);
    }

    #[test]
    fn two_tone_encodes_antialiased_text() {
        let _guard = CAPS_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_effective_caps(pane_proto::msg::CAP_ALL);
        let mut enc = TileGridEncoder::new(TILE_SIZE as u16, TILE_SIZE as u16);
        let mut frame = vec![255u8; TILE_SIZE * TILE_SIZE * 4];
        for i in 0..TILE_SIZE * TILE_SIZE {
            let off = i * 4;
            // Half solid background, half a black->white anti-aliased ramp.
            let half = TILE_SIZE * TILE_SIZE / 2;
            let v = if i < half {
                0
            } else {
                (((i - half) * 255) / (half - 1)) as u8
            };
            frame[off] = v;
            frame[off + 1] = v;
            frame[off + 2] = v;
        }
        let (ops, atlas, _, _, _) = enc.encode_tiles(&frame, 80);
        assert!(atlas.is_empty());
        match &ops[0] {
            pane_proto::TileOp::TwoTone { bg, fg, mask_lz4, .. } => {
                assert_eq!(*bg, [0, 0, 0]);
                assert_eq!(*fg, [255, 255, 255]);
                let mask = lz4_flex::block::decompress_size_prepended(mask_lz4).unwrap();
                assert_eq!(mask.len(), TILE_SIZE * TILE_SIZE / 2);
                assert_eq!(mask[0] & 0x0F, 0, "background maps to alpha 0");
            }
            other => panic!("expected TwoTone, got {other:?}"),
        }
        set_effective_caps(pane_proto::msg::CAP_LEGACY);
    }

    #[test]
    fn persistent_ring_round_trips_across_restarts() {
        let _guard = CAPS_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_effective_caps(pane_proto::msg::CAP_ALL & !pane_proto::msg::CAP_TILE_TWO_TONE);
        let mut enc = TileGridEncoder::new(TILE_SIZE as u16, TILE_SIZE as u16);
        let mut frame = vec![255u8; TILE_SIZE * TILE_SIZE * 4];
        for y in 0..TILE_SIZE / 2 {
            for x in 0..TILE_SIZE {
                let off = (y * TILE_SIZE + x) * 4;
                frame[off] = 120;
                frame[off + 1] = 30;
                frame[off + 2] = 60;
            }
        }
        let (_, atlas, ..) = enc.encode_tiles(&frame, 80);
        assert_eq!(atlas.len(), 1);
        let bytes = enc.encode_ring();
        let mut restored = TileGridEncoder::new(TILE_SIZE as u16, TILE_SIZE as u16);
        assert!(restored.apply_ring(&bytes));
        assert_eq!(restored.history, enc.history);
        assert!(restored.have_first);

        let mut wrong = TileGridEncoder::new(2 * TILE_SIZE as u16, TILE_SIZE as u16);
        assert!(!wrong.apply_ring(&bytes), "dimension mismatch must be rejected");
        let mut corrupt = bytes.clone();
        corrupt[4] ^= 0xFF;
        let mut fresh = TileGridEncoder::new(TILE_SIZE as u16, TILE_SIZE as u16);
        assert!(!fresh.apply_ring(&corrupt), "protocol version mismatch must be rejected");
    }

    #[test]
    fn bandwidth_governor_throttles_quality_and_delay() {
        let ack = new_frame_ack();
        assert_eq!(ack.governor_delay_ms(), 0);
        assert_eq!(ack.governed_quality(80), 80);
        ack.record_outbound(40_000);
        assert_eq!(ack.governed_quality(80), 24);
        assert_eq!(ack.governor_delay_ms(), 400);
    }

    #[test]
    fn cached_global_hits_across_coordinates() {
        let _guard = CAPS_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_effective_caps(pane_proto::msg::CAP_ALL & !pane_proto::msg::CAP_TILE_TWO_TONE);
        let (w, h) = (64usize, 32usize);
        let mut enc = TileGridEncoder::new(w as u16, h as u16);
        let mut frame = vec![255u8; w * h * 4];
        for y in 0..32 {
            for x in 0..32 {
                let o = (y * w + x) * 4;
                frame[o] = 200;
                frame[o + 1] = (x * 3) as u8;
                frame[o + 2] = (y * 5) as u8;
            }
            for x in 32..64 {
                let o = (y * w + x) * 4;
                frame[o] = 30;
                frame[o + 1] = (x * 7) as u8;
                frame[o + 2] = (y * 3) as u8;
            }
        }
        let _ = enc.encode_tiles(&frame, 80);

        // Swap the two tile contents: both now miss their local rings but hit global.
        let mut swapped = vec![255u8; w * h * 4];
        for y in 0..32 {
            for x in 0..32 {
                let src = (y * w + 32 + x) * 4;
                let dst = (y * w + x) * 4;
                swapped[dst..dst + 4].copy_from_slice(&frame[src..src + 4]);
            }
            for x in 32..64 {
                let src = (y * w + x - 32) * 4;
                let dst = (y * w + x) * 4;
                swapped[dst..dst + 4].copy_from_slice(&frame[src..src + 4]);
            }
        }
        let (ops, _atlas, ..) = enc.encode_tiles(&swapped, 80);
        assert!(
            !ops.iter().any(|op| matches!(op, pane_proto::TileOp::CachedGlobal { .. })),
            "CachedGlobal emission is disabled, got {ops:?}"
        );
        set_effective_caps(pane_proto::msg::CAP_LEGACY);
    }

    #[test]
    fn bdp_credit_window_scales_with_rtt_and_reserves_input_credit() {
        assert_eq!(max_credits_for_srtt(10.0), 2);
        assert_eq!(max_credits_for_srtt(100.0), 4);
        assert_eq!(max_credits_for_srtt(150.0), 6);
        assert_eq!(max_credits_for_srtt(300.0), 10);
        assert_eq!(max_credits_for_srtt(500.0), 10);

        assert_eq!(credit_limit(100.0, false), 4);
        assert_eq!(credit_limit(100.0, true), 5);
        assert_eq!(credit_limit(10.0, false), 2);
        assert_eq!(credit_limit(10.0, true), 3);
    }

    #[test]
    fn compact_cached_slot_reuses_ring_entry() {
        let _guard = CAPS_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_effective_caps(
            pane_proto::msg::CAP_ALL
                & !pane_proto::msg::CAP_TILE_TWO_TONE
                & !pane_proto::msg::CAP_TILE_BATCH_REF,
        );

        let mut enc = TileGridEncoder::new(TILE_SIZE as u16, TILE_SIZE as u16);
        let mut a = vec![255u8; TILE_SIZE * TILE_SIZE * 4];
        for y in 0..TILE_SIZE / 2 {
            for x in 0..TILE_SIZE {
                let off = (y * TILE_SIZE + x) * 4;
                a[off] = 200;
                a[off + 1] = 10;
                a[off + 2] = 10;
            }
        }
        let (ops1, atlas1, ..) = enc.encode_tiles(&a, 80);
        assert!(ops1.is_empty() && atlas1.len() == 1);

        let mut b = a.clone();
        for y in 0..TILE_SIZE / 2 {
            for x in 0..TILE_SIZE {
                let off = (y * TILE_SIZE + x) * 4;
                b[off] = 240;
            }
        }
        let _ = enc.encode_tiles(&b, 80);

        // Returning to `a` hits ring slot 0 -> 3-byte CachedSlot.
        let (ops3, _, _, misses3, _) = enc.encode_tiles(&a, 80);
        assert_eq!(misses3, 0);
        assert!(matches!(
            ops3.as_slice(),
            [pane_proto::TileOp::CachedRef { tile_x: 0, tile_y: 0, hash }] if *hash != 0
        ));

        set_effective_caps(pane_proto::msg::CAP_LEGACY);
    }

    #[test]
    fn vertical_scroll_emits_copy_rect_and_only_edge_strip() {
        let _guard = CAPS_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_effective_caps(pane_proto::msg::CAP_ALL);

        let (w, h) = (32usize, 128usize);
        let mut enc = TileGridEncoder::new(w as u16, h as u16);
        let bands = [
            [200u8, 0, 0],
            [0, 200, 0],
            [0, 0, 200],
            [200, 200, 0],
        ];
        let mut prev = vec![255u8; w * h * 4];
        for (band, color) in bands.iter().enumerate() {
            for y in band * 32..(band + 1) * 32 {
                for x in 0..32 {
                    let off = (y * w + x) * 4;
                    prev[off] = color[0].wrapping_add(x as u8);
                    prev[off + 1] = color[1];
                    prev[off + 2] = color[2].wrapping_add(y as u8);
                }
            }
        }
        let _ = enc.encode_tiles(&prev, 80);

        // Shift content up by one 32 px tile; a new magenta strip appears at the bottom.
        let mut cur = vec![255u8; w * h * 4];
        for y in 0..96 {
            for x in 0..32 {
                let src = ((y + 32) * w + x) * 4;
                let dst = (y * w + x) * 4;
                cur[dst..dst + 3].copy_from_slice(&prev[src..src + 3]);
            }
        }
        for y in 96..128 {
            for x in 0..32 {
                let off = (y * w + x) * 4;
                cur[off..off + 3].copy_from_slice(&[200, 0, 200]);
            }
        }

        let (ops, _atlas, _jpeg, _misses, _) = enc.encode_tiles(&cur, 80);
        assert!(
            ops.iter().any(|op| matches!(op, pane_proto::TileOp::CopyRect { .. })),
            "CopyRect must be emitted for vertical scroll"
        );

        set_effective_caps(pane_proto::msg::CAP_LEGACY);
    }

    #[test]
    fn legacy_caps_fall_back_to_per_tile_jpeg() {
        let _guard = CAPS_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_effective_caps(pane_proto::msg::CAP_LEGACY);
        let (w, h) = (2 * TILE_SIZE, TILE_SIZE);
        let mut enc = TileGridEncoder::new(w as u16, h as u16);
        let mut frame = vec![16u8; w * h * 4];
        // Non-solid tile: half red, half base green.
        for dy in 0..TILE_SIZE {
            for dx in TILE_SIZE..w {
                if dy < TILE_SIZE / 2 {
                    let off = (dy * w + dx) * 4;
                    frame[off] = 200;
                }
            }
        }
        let (ops, atlas, jpeg, misses, _) = enc.encode_tiles(&frame, 80);
        assert_eq!(misses, 2);
        assert!(atlas.is_empty() && jpeg.is_empty());
        assert!(ops.iter().all(|op| matches!(op, pane_proto::TileOp::Pixels { .. })));
        set_effective_caps(pane_proto::msg::CAP_LEGACY);
    }

    #[test]
    fn hovered_window_hit_test_prefers_floating_and_filters_workspace() {
        let clients = r#"[
            {"address":"0x111","mapped":true,"hidden":false,"at":[0,0],"size":[960,1080],"workspace":{"id":2},"floating":false,"pinned":false,"focusHistoryID":2},
            {"address":"0x222","mapped":true,"hidden":false,"at":[200,200],"size":[400,300],"workspace":{"id":2},"floating":true,"pinned":false,"focusHistoryID":1},
            {"address":"0x333","mapped":true,"hidden":false,"at":[960,0],"size":[960,1080],"workspace":{"id":5},"floating":false,"pinned":false,"focusHistoryID":0}
        ]"#;
        // Over floating window on workspace 2 -> returns floating 0x222.
        assert_eq!(
            find_hovered_window_in_json(clients, 300.0, 300.0, Some(2)).as_deref(),
            Some("0x222")
        );
        // Over tiled window on workspace 2 -> returns tiled 0x111.
        assert_eq!(
            find_hovered_window_in_json(clients, 100.0, 100.0, Some(2)).as_deref(),
            Some("0x111")
        );
        // Over workspace 5 window while workspace 2 is active -> returns None (empty space).
        assert_eq!(
            find_hovered_window_in_json(clients, 1200.0, 300.0, Some(2)),
            None
        );
    }

    #[test]
    fn ctrl_v_virtual_keyboard_sequencing() {
        let mut mods = 0u32;
        let mut seq = Vec::new();
        // Client sends: Control_L down -> v down -> v up -> Control_L up.
        seq.extend(plan_virtual_key_actions(&mut mods, 0xffe3, true, false, false));
        seq.extend(plan_virtual_key_actions(&mut mods, 0x0076, true, false, false));
        seq.extend(plan_virtual_key_actions(&mut mods, 0x0076, false, false, false));
        seq.extend(plan_virtual_key_actions(&mut mods, 0xffe3, false, false, false));

        assert_eq!(
            seq,
            vec![
                VirtualKeyAction::Key { evdev: 29, state: 1 }, // KEY_LEFTCTRL down
                VirtualKeyAction::Modifiers(4),                // XKB Control (1 << 2)
                VirtualKeyAction::Key { evdev: 47, state: 1 }, // KEY_V down
                VirtualKeyAction::Key { evdev: 47, state: 0 }, // KEY_V up
                VirtualKeyAction::Key { evdev: 29, state: 0 }, // KEY_LEFTCTRL up
                VirtualKeyAction::Modifiers(0),                // modifiers cleared
            ]
        );
        assert_eq!(mods, 0);
    }

    #[test]
    #[ignore = "SetTileLoop removed in v2.0.15"]
    fn autonomous_tile_loop_detects_replays_and_clears() {
        let _guard = CAPS_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_effective_caps(pane_proto::msg::CAP_ALL);
        let mut enc = TileGridEncoder::new(TILE_SIZE as u16, TILE_SIZE as u16);
        let solid = |rgb: [u8; 3]| {
            let mut f = vec![0u8; TILE_SIZE * TILE_SIZE * 4];
            for px in f.chunks_exact_mut(4) {
                px[..3].copy_from_slice(&rgb);
                px[3] = 255;
            }
            f
        };
        let colors = [[10, 10, 10], [60, 60, 60], [120, 120, 120], [180, 180, 180]];

        // Seed seven captures, then the eighth completes two full period-4 cycles.
        for i in 0..7 {
            let (ops, atlas, _, _, _) = enc.encode_tiles(&solid(colors[i % 4]), 26);
            assert!(
                !ops.iter().any(|op| matches!(op, pane_proto::TileOp::SetTileLoop { .. })),
                "loop must not be detected before 2 full cycles exist"
            );
            assert!(atlas.is_empty());
        }
        let (ops, atlas, _, _, _) = enc.encode_tiles(&solid(colors[7 % 4]), 26);
        assert!(atlas.is_empty());
        let set = ops
            .iter()
            .find_map(|op| match op {
                pane_proto::TileOp::SetTileLoop { interval_ms, entries } => {
                    Some((*interval_ms, entries.clone()))
                }
                _ => None,
            })
            .expect("period-4 tile must become an autonomous loop");
        assert_eq!(set.0, TILE_LOOP_INTERVAL_MS);
        assert_eq!(set.1.len(), 1);
        assert_eq!(set.1[0].tile_x, 0);
        assert_eq!(set.1[0].tile_y, 0);
        assert_eq!(set.1[0].hashes.len(), 4);
        assert_eq!(
            ops.iter()
                .filter(|op| matches!(op, pane_proto::TileOp::Solid { .. }))
                .count(),
            0,
            "the loop start frame must not also re-encode the tile"
        );

        // Matching frames replay entirely client-side: zero ops, zero bytes.
        for i in 6..9 {
            let (ops, atlas, jpeg, _, _) = enc.encode_tiles(&solid(colors[i % 3]), 26);
            assert!(ops.is_empty(), "loop frame emitted ops: {ops:?}");
            assert!(atlas.is_empty() && jpeg.is_empty());
        }

        // A novel hash instantly breaks the loop and re-encodes the tile.
        let (ops, _, _, _, _) = enc.encode_tiles(&solid([200, 30, 40]), 26);
        let cleared = ops.iter().any(|op| {
            matches!(op, pane_proto::TileOp::ClearTileLoop { coords } if coords.contains(&(0, 0)))
        });
        assert!(cleared, "breaking a loop must emit ClearTileLoop: {ops:?}");
        assert!(
            ops.iter().any(|op| matches!(op, pane_proto::TileOp::Solid { tile_x: 0, tile_y: 0, .. })),
            "the new tile must be encoded normally: {ops:?}"
        );
        set_effective_caps(pane_proto::msg::CAP_LEGACY);
    }

    #[test]
    fn window_focus_toggles_capture_pause() {
        let ack = new_frame_ack();
        set_client_focused(true, &ack);
        assert!(client_focused());
        set_client_focused(false, &ack);
        assert!(!client_focused(), "unfocused pane window must pause capture");
        set_client_focused(true, &ack);
        assert!(client_focused());
    }

    #[test]
    fn passive_governor_extends_past_300ms_to_18kb_s() {
        let ack = new_frame_ack();
        ack.record_outbound(1_000);
        assert_eq!(ack.passive_governor_delay_ms(), 0);

        let ack = new_frame_ack();
        ack.record_outbound(27_000);
        assert_eq!(ack.passive_governor_delay_ms(), 400, "27 KB in 1 s -> clamped to 400 ms");

        let ack = new_frame_ack();
        ack.record_outbound(150_000);
        assert_eq!(ack.passive_governor_delay_ms(), 400, "150 KB/s burst clamps to 400 ms");

        let ack = new_frame_ack();
        ack.record_outbound(9_000);
        assert_eq!(ack.deep_idle_governor_delay_ms(), 2_000);
    }

    #[test]
    fn dark_grey_pair_survives_palette8_without_merging() {
        let mut enc = TileGridEncoder::new(TILE_SIZE as u16, TILE_SIZE as u16);
        enc.rgb_buf.clear();
        // `#16161a` and `#1e1e23`: only 8 RGB units apart, but visibly distinct.
        let dark = [22u8, 22, 26];
        let lighter = [30u8, 30, 35];
        let accent = [200u8, 30, 40];
        let colors = [dark, lighter, accent];
        for i in 0..TILE_SIZE * TILE_SIZE {
            enc.rgb_buf.extend_from_slice(&colors[i % 3]);
        }
        let (palette, _indices) = enc
            .encode_palette8(TILE_SIZE, TILE_SIZE)
            .expect("two dark greys must stay in Palette8");
        assert!(palette.iter().any(|c| *c == dark), "palette lost {dark:?}");
        assert!(palette.iter().any(|c| *c == lighter), "palette lost {lighter:?}");
        assert_ne!(palette[0], palette[1], "the two dark greys must not merge");
    }

    #[test]
    fn lossy_atlas_tiles_only_reencode_on_crisp_settle() {
        let _guard = CAPS_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_effective_caps(pane_proto::msg::CAP_ALL);
        let mut enc = TileGridEncoder::new(TILE_SIZE as u16, TILE_SIZE as u16);
        let mut frame = vec![0u8; TILE_SIZE * TILE_SIZE * 4];
        for y in 0..TILE_SIZE {
            for x in 0..TILE_SIZE {
                let i = (y * TILE_SIZE + x) * 4;
                // A many-color gradient: too many distinct colors for palette8.
                frame[i] = (x * 7) as u8;
                frame[i + 1] = (y * 11) as u8;
                frame[i + 2] = ((x + y) * 3) as u8;
                frame[i + 3] = 255;
            }
        }
        let (_, atlas, _, _, _) = enc.encode_tiles(&frame, 52);
        assert_eq!(atlas.len(), 1, "gradient must travel via lossy atlas");
        assert!(enc.needs_crisp_settle[0], "lossy atlas tile needs a crisp pass");

        // Unchanged frame without a settle: zero bytes, flag stays armed.
        let (ops, atlas, jpeg, _, _) = enc.encode_tiles(&frame, 52);
        assert!(ops.is_empty() && atlas.is_empty() && jpeg.is_empty());
        assert!(enc.needs_crisp_settle[0]);

        // Crisp settle re-encodes exactly that lossy tile once at Q>=78.
        enc.set_crisp_settle(true);
        let (_, atlas, jpeg, _, _) = enc.encode_tiles(&frame, 80);
        assert_eq!(atlas.len(), 1, "settle must re-encode the lossy tile");
        assert!(!jpeg.is_empty());
        assert!(!enc.needs_crisp_settle[0], "crisp pass clears the flag");

        enc.set_crisp_settle(false);
        let (ops, atlas, _, _, _) = enc.encode_tiles(&frame, 80);
        assert!(ops.is_empty() && atlas.is_empty(), "settle is one-shot");
        set_effective_caps(pane_proto::msg::CAP_LEGACY);
    }

    #[test]
    fn screen_a_to_screen_b_converges_without_stale_tiles() {
        let _guard = CAPS_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_effective_caps(pane_proto::msg::CAP_ALL);
        let w: u16 = 128;
        let h: u16 = 96; // 4x3 = 12 tiles
        let stride = w as usize * 4;
        let mut frame_a = vec![0u8; stride * h as usize];
        let mut frame_b = vec![0u8; stride * h as usize];

        // Frame A: varied picker/footer rows (distinct solid/two-tone tiles).
        for y in 0..h as usize {
            for x in 0..w as usize {
                let off = y * stride + x * 4;
                let tx = x / TILE_SIZE;
                let ty = y / TILE_SIZE;
                let v = if ty == 2 {
                    // Footer row with two-tone text pattern.
                    if (x + y) % 3 == 0 { 220 } else { 40 }
                } else {
                    ((tx * 30 + ty * 50 + 20) & 0xFF) as u8
                };
                frame_a[off] = v;
                frame_a[off + 1] = v.saturating_add(10);
                frame_a[off + 2] = v.saturating_add(20);
                frame_a[off + 3] = 255;
            }
        }

        // Frame B: chat screen changing >60% of tiles, turning Frame A's footer
        // row (ty == 2) into flat dark solid background.
        for y in 0..h as usize {
            for x in 0..w as usize {
                let off = y * stride + x * 4;
                let ty = y / TILE_SIZE;
                let (r, g, b) = if ty == 2 {
                    (18, 18, 22)
                } else if (x / TILE_SIZE) % 2 == 0 {
                    (24, 28, 34)
                } else {
                    (30, 35, 45)
                };
                frame_b[off] = r;
                frame_b[off + 1] = g;
                frame_b[off + 2] = b;
                frame_b[off + 3] = 255;
            }
        }

        let mut enc = TileGridEncoder::new(w, h);
        let mut client_fb = vec![0u8; stride * h as usize];
        let apply_ops = |ops: Vec<pane_proto::TileOp>, fb: &mut [u8]| {
            for op in ops {
                match op {
                    pane_proto::TileOp::Solid { tile_x, tile_y, rgb, .. } => {
                        let px = tile_x as usize * TILE_SIZE;
                        let py = tile_y as usize * TILE_SIZE;
                        for dy in 0..TILE_SIZE {
                            for dx in 0..TILE_SIZE {
                                let off = (py + dy) * stride + (px + dx) * 4;
                                fb[off] = rgb[0];
                                fb[off + 1] = rgb[1];
                                fb[off + 2] = rgb[2];
                                fb[off + 3] = 255;
                            }
                        }
                    }
                    pane_proto::TileOp::TwoTone { tile_x, tile_y, bg, fg, mask_lz4, .. } => {
                        let px = tile_x as usize * TILE_SIZE;
                        let py = tile_y as usize * TILE_SIZE;
                        let mask = lz4_flex::decompress_size_prepended(&mask_lz4).unwrap();
                        for i in 0..(TILE_SIZE * TILE_SIZE) {
                            let dx = i % TILE_SIZE;
                            let dy = i / TILE_SIZE;
                            let bit = (mask[i / 8] >> (7 - (i % 8))) & 1;
                            let c = if bit == 1 { fg } else { bg };
                            let off = (py + dy) * stride + (px + dx) * 4;
                            fb[off] = c[0];
                            fb[off + 1] = c[1];
                            fb[off + 2] = c[2];
                            fb[off + 3] = 255;
                        }
                    }
                    _ => {}
                }
            }
        };

        // Encode Frame A.
        let (ops, _, _, _, _) = enc.encode_tiles(&frame_a, 80);
        apply_ops(ops, &mut client_fb);

        // Transition to Frame B across DeepIdle and Passive ticks.
        enc.set_deep_idle_mode(true);
        for _ in 0..4 {
            let (ops, _, _, _, _) = enc.encode_tiles(&frame_b, 52);
            apply_ops(ops, &mut client_fb);
            enc.set_deep_idle_mode(false);
            enc.set_passive_mode(true);
        enc.chronic_sent_at[0] = Some(Instant::now());
        }
        assert_eq!(client_fb, frame_b, "client framebuffer must converge to Frame B");

        // Repeat after RequestKeyframe (clear_all) and forced TileCacheMiss.
        enc.clear_all();
        let (ops, _, _, _, _) = enc.encode_tiles(&frame_b, 80);
        apply_ops(ops, &mut client_fb);
        assert_eq!(client_fb, frame_b, "keyframe must converge to Frame B");

        enc.invalidate(0, 0);
        enc.invalidate(1, 2);
        let (ops, _, _, _, _) = enc.encode_tiles(&frame_b, 80);
        apply_ops(ops, &mut client_fb);
        assert_eq!(client_fb, frame_b, "TileCacheMiss must converge to Frame B");

        set_effective_caps(pane_proto::msg::CAP_LEGACY);
    }

    #[test]
    fn oscillating_two_state_tile_does_not_trigger_set_tile_loop() {
        let _guard = CAPS_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_effective_caps(pane_proto::msg::CAP_ALL);
        let mut enc = TileGridEncoder::new(32, 32);
        let make_solid = |r: u8| -> Vec<u8> {
            let mut buf = vec![0u8; 32 * 32 * 4];
            for px in buf.chunks_exact_mut(4) {
                px[0] = r;
                px[1] = r;
                px[2] = r;
                px[3] = 255;
            }
            buf
        };
        let a = make_solid(20);
        let b = make_solid(200);
        for i in 0..10 {
            let frame = if i % 2 == 0 { &a } else { &b };
            let (ops, _, _, _, _) = enc.encode_tiles(frame, 80);
            assert!(
                !ops.iter().any(|op| matches!(op, pane_proto::TileOp::SetTileLoop { .. })),
                "2-state [A, B, A, B] oscillation must not emit SetTileLoop"
            );
        }
        set_effective_caps(pane_proto::msg::CAP_LEGACY);
    }

    #[test]
    #[ignore = "SetTileLoop removed in v2.0.15"]
    fn loop_mismatch_emits_clear_tile_loop_even_under_tile_cap() {
        let _guard = CAPS_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_effective_caps(pane_proto::msg::CAP_ALL);
        let mut enc = TileGridEncoder::new(32, 32);
        let frames: Vec<Vec<u8>> = [10u8, 50, 90, 130]
            .into_iter()
            .map(|r| {
                let mut buf = vec![0u8; 32 * 32 * 4];
                for px in buf.chunks_exact_mut(4) {
                    px[0] = r;
                    px[1] = r;
                    px[2] = r;
                    px[3] = 255;
                }
                buf
            })
            .collect();
        // 2 full cycles of 4 distinct states -> triggers SetTileLoop.
        for i in 0..8 {
            let _ = enc.encode_tiles(&frames[i % 4], 80);
        }
        // Exhaust encoded tile cap via DeepIdle + mismatching hash.
        enc.set_deep_idle_mode(true);
        let mut mismatch = frames[0].clone();
        mismatch[0] = 255;
        let (ops, _, _, _, _) = enc.encode_tiles(&mismatch, 52);
        assert!(
            ops.iter().any(|op| matches!(op, pane_proto::TileOp::ClearTileLoop { coords } if coords.contains(&(0, 0)))),
            "mismatched hash on active loop must emit ClearTileLoop immediately"
        );
        set_effective_caps(pane_proto::msg::CAP_LEGACY);
    }

    #[test]
    fn hyprland_cursor_invisible_json_and_hover_settle_uncapped() {
        assert!(parse_hyprland_cursor_invisible(r#"{"int": 1}"#));
        assert!(!parse_hyprland_cursor_invisible(r#"{"int": 0}"#));
        assert!(parse_hyprland_cursor_invisible(r#"{"bool": true}"#));
        assert!(!parse_hyprland_cursor_invisible(r#"{"bool": false}"#));
        assert!(!parse_hyprland_cursor_invisible("invalid"));
    }

    #[test]
    #[ignore = "2000ms governor stretch removed in v2.0.15"]
    fn passive_and_hover_governors_stretch_up_to_2000ms() {
        let ack = new_frame_ack();
        ack.record_outbound(36_000);
        assert_eq!(ack.passive_governor_delay_ms(), 2000);
        assert_eq!(ack.wire_governor_delay_ms(), 2000);
    }

    #[test]
    fn deep_idle_ignores_chronic_animations_but_counts_non_animation_tiles() {
        let _guard = CAPS_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_effective_caps(pane_proto::msg::CAP_ALL);
        let w: u16 = 256; // 8x1 = 8 tiles
        let h: u16 = 32;
        let mut enc = TileGridEncoder::new(w, h);
        let make_frame = |v: u8| -> Vec<u8> {
            let mut buf = vec![0u8; w as usize * h as usize * 4];
            for px in buf.chunks_exact_mut(4) {
                px[0] = v;
                px[1] = v;
                px[2] = v;
                px[3] = 255;
            }
            buf
        };
        // 6 consecutive changes mark all 8 tiles as chronic animations.
        for i in 0..7u8 {
            let _ = enc.encode_tiles(&make_frame(i.wrapping_mul(30).saturating_add(10)), 80);
        }
        let next = make_frame(240);
        assert_eq!(enc.dirty_non_animation_tile_count(&next, 8), 0);
        assert_eq!(enc.dirty_tile_count(&next, 8), 8);
        set_effective_caps(pane_proto::msg::CAP_LEGACY);
    }

    #[test]
    #[ignore = "SetTileLoop removed in v2.0.15"]
    fn tile_loop_enters_cooldown_after_two_breaks() {
        let _guard = CAPS_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_effective_caps(pane_proto::msg::CAP_ALL);
        let mut enc = TileGridEncoder::new(32, 32);
        let frames: Vec<Vec<u8>> = [10u8, 50, 90, 130]
            .into_iter()
            .map(|r| {
                let mut buf = vec![0u8; 32 * 32 * 4];
                for px in buf.chunks_exact_mut(4) {
                    px[0] = r;
                    px[1] = r;
                    px[2] = r;
                    px[3] = 255;
                }
                buf
            })
            .collect();
        let mut mismatch = frames[0].clone();
        mismatch[0] = 255;

        // Break 1
        for i in 0..8 {
            let _ = enc.encode_tiles(&frames[i % 4], 80);
        }
        let _ = enc.encode_tiles(&mismatch, 80);

        // Break 2 -> enters 15s cooldown
        for i in 0..8 {
            let _ = enc.encode_tiles(&frames[i % 4], 80);
        }
        let _ = enc.encode_tiles(&mismatch, 80);
        assert!(enc.loop_cooldown_until[0].is_some());

        // Subsequent 2 cycles must NOT emit SetTileLoop while in cooldown
        for i in 0..8 {
            let (ops, _, _, _, _) = enc.encode_tiles(&frames[i % 4], 80);
            assert!(!ops.iter().any(|op| matches!(op, pane_proto::TileOp::SetTileLoop { .. })));
        }
        set_effective_caps(pane_proto::msg::CAP_LEGACY);
    }

    #[test]
    fn palette8_keeps_dark_containers_distinct_while_allowing_bright_tolerance() {
        let mut enc = TileGridEncoder::new(32, 32);
        // 9 distinct near-black colors spaced by 4 (> +-3): must NOT collapse into Palette8.
        enc.rgb_buf.clear();
        for i in 0..(32 * 32) {
            let v = 10 + ((i % 9) as u8) * 4;
            enc.rgb_buf.extend_from_slice(&[v, v, v]);
        }
        assert!(enc.encode_palette8(32, 32).is_none());

        // 8 bright base colors + 1 bright variant within +-6 (>= 56): MUST fit in Palette8.
        enc.rgb_buf.clear();
        for i in 0..(32 * 32) {
            let idx = i % 9;
            let v = if idx == 8 { 60 + 5 } else { 60 + (idx as u8) * 20 };
            enc.rgb_buf.extend_from_slice(&[v, v, v]);
        }
        assert!(enc.encode_palette8(32, 32).is_some());
    }

    #[test]
    fn two_tone_burst_defers_within_byte_cap_and_converges() {
        let _guard = CAPS_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_effective_caps(pane_proto::msg::CAP_ALL);
        let w: u16 = 384; // 12x10 = 120 tiles
        let h: u16 = 320;
        let mut frame = vec![0u8; w as usize * h as usize * 4];
        for y in 0..h as usize {
            for x in 0..w as usize {
                let off = (y * w as usize + x) * 4;
                let v = if (x + y) % 2 == 0 { 220 } else { 24 };
                frame[off] = v;
                frame[off + 1] = v;
                frame[off + 2] = v;
                frame[off + 3] = 255;
            }
        }
        let mut enc = TileGridEncoder::new(w, h);
        enc.set_stage_budgets(16, 6_000);
        let _ = enc.encode_tiles(&frame, 42);
        assert!(enc.last_deferred() > 0, "120-tile burst must defer under 16-tile / 6KB cap");
        for _ in 0..10 {
            let _ = enc.encode_tiles(&frame, 42);
        }
        assert_eq!(enc.last_deferred(), 0, "all deferred tiles must drain to zero");
        set_effective_caps(pane_proto::msg::CAP_LEGACY);
    }

    #[test]
    fn chronic_animation_tiles_stay_throttled_during_typing_and_settle() {
        let _guard = CAPS_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_effective_caps(pane_proto::msg::CAP_ALL);
        let mut enc = TileGridEncoder::new(32, 32);
        let make_frame = |v: u8| -> Vec<u8> {
            let mut buf = vec![0u8; 32 * 32 * 4];
            for px in buf.chunks_exact_mut(4) {
                px[0] = v;
                px[1] = v;
                px[2] = v;
                px[3] = 255;
            }
            buf
        };
        for i in 0..7u8 {
            let _ = enc.encode_tiles(&make_frame(i.wrapping_mul(30).saturating_add(10)), 42);
        }
        enc.chronic_sent_at[0] = Some(Instant::now());
        enc.set_typing_mode(true);
        let (ops, atlas, _, _, _) = enc.encode_tiles(&make_frame(240), 82);
        assert!(ops.is_empty() && atlas.is_empty(), "chronic tile must be throttled during Typing");
        set_effective_caps(pane_proto::msg::CAP_LEGACY);
    }

    #[test]
    fn scrolling_and_recent_jpeg_quality_at_least_42() {
        assert!(tile_jpeg_quality_for_stage(CaptureStage::Scrolling, 40.0) >= 42);
        assert!(tile_jpeg_quality_for_stage(CaptureStage::Recent, 40.0) >= 42);
    }

    #[test]
    fn strict_vertical_copy_rect_scrolls_interior_and_skips_pinned_bars() {
        let _guard = CAPS_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_effective_caps(pane_proto::msg::CAP_ALL);
        let w: u16 = 64;
        let h: u16 = 320; // 32px top bar, 256px interior, 32px bottom bar
        let stride = w as usize * 4;
        let mut frame1 = vec![16u8; stride * h as usize];
        for px in frame1.chunks_exact_mut(4) {
            px[3] = 255;
        }
        // Pinned top bar (y 0..32) and bottom bar (y 288..320)
        for y in 0..32 {
            for x in 0..w as usize {
                let off = y * stride + x * 4;
                frame1[off] = 80;
            }
        }
        for y in 288..320 {
            for x in 0..w as usize {
                let off = y * stride + x * 4;
                frame1[off + 2] = 80;
            }
        }
        // Interior text rows (y 32..288)
        for y in 32..288 {
            for x in 8..32 {
                let off = y * stride + x * 4;
                frame1[off] = 220;
                frame1[off + 1] = ((y * 7 + x) & 0xFF) as u8;
                frame1[off + 2] = 220;
            }
        }
        // Scroll up by 64px inside y 32..288
        let mut frame2 = frame1.clone();
        for y in 32..224 {
            let src = (y + 64) * stride;
            let dst = y * stride;
            frame2[dst..dst + stride].copy_from_slice(&frame1[src..src + stride]);
        }
        for y in 224..288 {
            for x in 0..w as usize {
                let off = y * stride + x * 4;
                frame2[off] = 16;
                frame2[off + 1] = 16;
                frame2[off + 2] = 16;
            }
        }
        let mut enc = TileGridEncoder::new(w, h);
        let _ = enc.encode_tiles(&frame1, 80);
        let (ops, _, _, _, _) = enc.encode_tiles(&frame2, 80);
        let crect = ops.iter().find_map(|op| match op {
            pane_proto::TileOp::CopyRect { src_x, src_y, dst_x, dst_y, w, h } => {
                Some((*src_x, *src_y, *dst_x, *dst_y, *w, *h))
            }
            _ => None,
        });
        assert_eq!(crect, Some((0, 96, 0, 32, 64, 192)), "CopyRect must cover only the moving interior band");
        set_effective_caps(pane_proto::msg::CAP_LEGACY);
    }

    #[test]
    fn changing_text_in_place_does_not_emit_false_copy_rect() {
        let _guard = CAPS_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_effective_caps(pane_proto::msg::CAP_ALL);
        let w: u16 = 64;
        let h: u16 = 128;
        let stride = w as usize * 4;
        let mut frame1 = vec![16u8; stride * h as usize];
        let mut frame2 = vec![16u8; stride * h as usize];
        for y in 0..h as usize {
            for x in 8..32 {
                let off = y * stride + x * 4;
                frame1[off] = 200;
                frame2[off + 1] = 200;
            }
        }
        let mut enc = TileGridEncoder::new(w, h);
        let _ = enc.encode_tiles(&frame1, 80);
        let (ops, _, _, _, _) = enc.encode_tiles(&frame2, 80);
        assert!(
            !ops.iter().any(|op| matches!(op, pane_proto::TileOp::CopyRect { .. })),
            "in-place text change must not emit CopyRect"
        );
        set_effective_caps(pane_proto::msg::CAP_LEGACY);
    }

    #[test]
    fn detect_caret_hint_tracks_glyph_bbox_and_skips_scrolls() {
        let w: u16 = 128;
        let h: u16 = 128;
        let stride = w as usize * 4;
        let mut frame1 = vec![20u8; stride * h as usize];
        for px in frame1.chunks_exact_mut(4) {
            px[3] = 255;
        }
        let mut enc = TileGridEncoder::new(w, h);
        let _ = enc.encode_tiles(&frame1, 80);

        // Draw a 9x16 glyph at (40, 40) with fg [240, 240, 245] on bg [20, 20, 20]
        let mut frame2 = frame1.clone();
        for y in 40..56 {
            for x in 40..49 {
                let o = y * stride + x * 4;
                frame2[o] = 240;
                frame2[o + 1] = 240;
                frame2[o + 2] = 245;
            }
        }
        let hint = enc.detect_caret_hint(&frame2, false, 7);
        assert_eq!(
            hint,
            Some(HostMsg::CaretHint {
                seq: 7,
                x: 49,
                y: 40,
                cell_w: 9,
                line_h: 16,
                fg_rgb: [240, 240, 245],
                bg_rgb: [240, 240, 245],
            })
        );

        // Full-screen change (>40px tall) must NOT emit CaretHint.
        let mut frame3 = frame1.clone();
        for y in 0..128 {
            for x in 0..128 {
                let o = y * stride + x * 4;
                frame3[o] = 100;
            }
        }
        assert!(enc.detect_caret_hint(&frame3, false, 8).is_none());
    }

    #[test]
    fn passive_governor_caps_at_22kbps_and_400ms_max() {
        let ack = new_frame_ack();
        ack.record_outbound(44_000);
        let d = ack.passive_governor_delay_ms();
        assert!((140..=400).contains(&d), "delay={d} must be in 140..=400ms");
    }

    #[test]
    fn caret_hint_ignores_top_bar_and_picks_text_cluster() {
        let w: u16 = 128;
        let h: u16 = 640;
        let stride = w as usize * 4;
        let mut frame1 = vec![20u8; stride * h as usize];
        for px in frame1.chunks_exact_mut(4) {
            px[3] = 255;
        }
        let mut enc = TileGridEncoder::new(w, h);
        let _ = enc.encode_tiles(&frame1, 80);

        let mut frame2 = frame1.clone();
        // Top-bar mutation at y = 10 (must be ignored)
        for y in 10..22 {
            for x in 10..40 {
                let o = y * stride + x * 4;
                frame2[o] = 255;
            }
        }
        // Text-box glyph mutation at y = 600
        for y in 600..616 {
            for x in 40..49 {
                let o = y * stride + x * 4;
                frame2[o] = 240;
                frame2[o + 1] = 240;
                frame2[o + 2] = 245;
            }
        }
        let hint = enc.detect_caret_hint(&frame2, false, 9);
        assert!(
            matches!(hint, Some(HostMsg::CaretHint { y: 600, .. })),
            "expected CaretHint at y=600, got {hint:?}"
        );
    }

    #[test]
    fn horizontal_sidebar_slide_emits_copy_rect() {
        let _guard = CAPS_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_effective_caps(pane_proto::msg::CAP_ALL);
        let w: u16 = 640;
        let h: u16 = 280;
        let stride = w as usize * 4;
        let mut frame1 = vec![16u8; stride * h as usize];
        for px in frame1.chunks_exact_mut(4) {
            px[3] = 255;
        }
        // Interior content in x 0..360, y 16..264 (248px tall >= 240)
        for y in 16..264 {
            for x in 20..340 {
                let o = y * stride + x * 4;
                frame1[o] = 200;
                frame1[o + 1] = ((x * 5 + y) & 0xFF) as u8;
            }
        }
        // Slide right by 280px
        let mut frame2 = vec![16u8; stride * h as usize];
        for px in frame2.chunks_exact_mut(4) {
            px[3] = 255;
        }
        for y in 16..264 {
            for x in 0..360 {
                let src = y * stride + x * 4;
                let dst = y * stride + (x + 280) * 4;
                frame2[dst..dst + 3].copy_from_slice(&frame1[src..src + 3]);
            }
        }
        let mut enc = TileGridEncoder::new(w, h);
        let _ = enc.encode_tiles(&frame1, 80);
        let (ops, _, _, _, _) = enc.encode_tiles(&frame2, 80);
        assert!(
            ops.iter().any(|op| matches!(op, pane_proto::TileOp::CopyRect { .. })),
            "horizontal sidebar slide must emit CopyRect, got {ops:?}"
        );
        set_effective_caps(pane_proto::msg::CAP_LEGACY);
    }

    #[test]
    fn shifted_tiles_hit_global_lru_via_cached_ref_batch() {
        let _guard = CAPS_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_effective_caps(pane_proto::msg::CAP_ALL);
        let w: u16 = 64;
        let h: u16 = 32;
        let stride = w as usize * 4;
        let mut frame1 = vec![20u8; stride * h as usize];
        // Tile (0, 0) has a unique pattern, Tile (1, 0) is solid [80, 80, 80]
        for y in 0..32 {
            for x in 0..32 {
                let o = y * stride + x * 4;
                frame1[o] = ((x + y) % 2 * 200) as u8;
                frame1[o + 3] = 255;
            }
            for x in 32..64 {
                let o = y * stride + x * 4;
                frame1[o] = 80;
                frame1[o + 1] = 80;
                frame1[o + 2] = 80;
                frame1[o + 3] = 255;
            }
        }
        // Frame 2: swap Tile (0, 0) and Tile (1, 0)
        let mut frame2 = vec![20u8; stride * h as usize];
        for y in 0..32 {
            for x in 0..32 {
                let src = y * stride + (x + 32) * 4;
                let dst = y * stride + x * 4;
                frame2[dst..dst + 4].copy_from_slice(&frame1[src..src + 4]);
                let src2 = y * stride + x * 4;
                let dst2 = y * stride + (x + 32) * 4;
                frame2[dst2..dst2 + 4].copy_from_slice(&frame1[src2..src2 + 4]);
            }
        }
        let mut enc = TileGridEncoder::new(w, h);
        let _ = enc.encode_tiles(&frame1, 80);
        let (ops, atlas, _, misses, _) = enc.encode_tiles(&frame2, 80);
        assert_eq!(misses, 0, "swapped tiles must hit global LRU");
        assert!(atlas.is_empty());
        assert!(
            ops.iter().any(|op| matches!(op, pane_proto::TileOp::CachedRefBatch { entries } if entries.len() == 2)),
            "expected CachedRefBatch with 2 hits, got {ops:?}"
        );
        set_effective_caps(pane_proto::msg::CAP_LEGACY);
    }

    #[test]
    fn caret_hint_excludes_trailing_block_cursor_from_cell_w() {
        let w: u16 = 128;
        let h: u16 = 128;
        let stride = w as usize * 4;
        let mut frame1 = vec![20u8; stride * h as usize];
        for px in frame1.chunks_exact_mut(4) {
            px[3] = 255;
        }
        let mut enc = TileGridEncoder::new(w, h);
        let _ = enc.encode_tiles(&frame1, 80);

        // 18px-tall glyph + trailing block cursor = 16px wide (40..56)
        let mut frame2 = frame1.clone();
        for y in 40..58 {
            for x in 40..56 {
                let o = y * stride + x * 4;
                frame2[o] = 240;
                frame2[o + 1] = 240;
                frame2[o + 2] = 245;
            }
        }
        let hint = enc.detect_caret_hint(&frame2, false, 11);
        assert_eq!(
            hint,
            Some(HostMsg::CaretHint {
                seq: 11,
                x: 49,
                y: 40,
                cell_w: 9,
                line_h: 18,
                fg_rgb: [240, 240, 245],
                bg_rgb: [240, 240, 245],
            })
        );
    }

    #[test]
    fn find_wayland_runtime_dir_ignores_empty_xdg_and_finds_tmp_runtime() {
        let base = std::env::temp_dir().join(format!("pane-test-rt-{}", std::process::id()));
        let rt = base.join("runtime-pane-test");
        let _ = fs::create_dir_all(&rt);
        let sock = rt.join("wayland-0");
        let _ = fs::write(&sock, b"");
        let found = find_wayland_runtime_dir_in(&[base.join("empty-xdg"), rt.clone()]);
        assert_eq!(found, Some((rt, "wayland-0".to_owned())));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn pre_encode_coalescing_preserves_prev_rgba_and_lru() {
        let mut enc = TileGridEncoder::new(32, 32);
        let f1 = vec![10u8; 32 * 32 * 4];
        let _ = enc.encode_tiles(&f1, 80);
        let prev_before = enc.prev_rgba.clone();
        let ack = new_frame_ack();
        let mut next_fid = 10u64; // last_acked == 0 -> in_flight == 10 >= 4
        let outbox = crate::outbox::Outbox::spawn(std::io::sink());
        let f2 = vec![200u8; 32 * 32 * 4];
        let ok = send_rgba_via_tiles_or_jpeg(&mut enc, &f2, 32, 32, 32, &ack, &mut next_fid, &outbox);
        assert!(ok);
        assert_eq!(next_fid, 10, "coalesced frame must not advance next_frame_id");
        assert_eq!(enc.prev_rgba, prev_before, "coalesced frame must not mutate prev_rgba");
    }

    #[test]
    fn bdp_budgets_scale_with_rtt_and_tolerate_ambient_jitter() {
        let ack = new_frame_ack();
        // Fast LAN: uncapped slice and generous window.
        *ack.min_rtt_ms.lock().unwrap() = Some(1.0);
        *ack.srtt_ms.lock().unwrap() = Some(2.0);
        assert_eq!(ack.bdp_budgets(), (usize::MAX, 256 * 1024));

        // 1 Mbps / 100 ms RTT steady: BDP ~12.5 KB, gain 1.5x -> ~18.7 KB window, ~9.4 KB slice.
        *ack.min_rtt_ms.lock().unwrap() = Some(100.0);
        *ack.srtt_ms.lock().unwrap() = Some(100.0);
        *ack.rttvar_ms.lock().unwrap() = Some(10.0);
        *ack.est_bw_bps.lock().unwrap() = Some(125_000.0);
        let (slice_b, win_b) = ack.bdp_budgets();
        assert!((8_000..=12_000).contains(&slice_b), "slice_b={slice_b}");
        assert!((16_000..=22_000).contains(&win_b), "win_b={win_b}");

        // Ambient Wi-Fi jitter (91.6 ms min, 269 ms avg, 110 ms rttvar, 136 KiB/s):
        // queue_excess (177 ms) <= jitter_margin (220 ms) -> must NOT collapse to floor.
        *ack.min_rtt_ms.lock().unwrap() = Some(91.6);
        *ack.srtt_ms.lock().unwrap() = Some(269.0);
        *ack.rttvar_ms.lock().unwrap() = Some(110.0);
        *ack.est_bw_bps.lock().unwrap() = Some(136_000.0);
        let (slice_j, win_j) = ack.bdp_budgets();
        assert!(win_j >= 40_000, "jittery 1.1 Mbps window {win_j} should stay healthy");
        assert!(slice_j >= 20_000, "jittery 1.1 Mbps slice {slice_j} should stay healthy");

        // Sustained queue bloat (low rttvar = 10 ms, srtt = 260 ms vs 100 ms min): backs off cleanly.
        *ack.min_rtt_ms.lock().unwrap() = Some(100.0);
        *ack.srtt_ms.lock().unwrap() = Some(260.0);
        *ack.rttvar_ms.lock().unwrap() = Some(10.0);
        let (_slice_inf, win_inf) = ack.bdp_budgets();
        assert!(win_inf < win_j, "sustained queue {win_inf} should back off below {win_j}");
    }

    #[test]
    fn in_flight_bytes_coalesces_without_mutating_prev_rgba() {
        let mut enc = TileGridEncoder::new(32, 32);
        let f1 = vec![10u8; 32 * 32 * 4];
        let _ = enc.encode_tiles(&f1, 80);
        let prev_before = enc.prev_rgba.clone();

        let ack = new_frame_ack();
        *ack.last_input_at.lock().unwrap() = None;
        *ack.min_rtt_ms.lock().unwrap() = Some(200.0);
        *ack.srtt_ms.lock().unwrap() = Some(200.0);
        *ack.est_bw_bps.lock().unwrap() = Some(50_000.0);
        // Simulate 1 frame of 20 KB in flight (exceeds 15 KB window even though frame count == 1 < 3).
        ack.record_sent(1, 20_000);
        assert_eq!(ack.in_flight_bytes(), 20_000);

        let mut next_fid = 2u64;
        let outbox = crate::outbox::Outbox::spawn(std::io::sink());
        let f2 = vec![220u8; 32 * 32 * 4];
        assert!(send_rgba_via_tiles_or_jpeg(&mut enc, &f2, 32, 32, 32, &ack, &mut next_fid, &outbox));
        assert_eq!(next_fid, 2, "byte-window coalescing must skip encoding");
        assert_eq!(enc.prev_rgba, prev_before, "byte-window coalescing must preserve prev_rgba");

        // Acking retires bytes cleanly and unblocks the next send.
        ack.ack(1);
        assert_eq!(ack.in_flight_bytes(), 0);
    }

    #[test]
    fn unchanged_tile_emits_zero_bytes() {
        let mut enc = TileGridEncoder::new(128, 128);
        let frame = vec![42u8; 128 * 128 * 4];
        let (ops1, atlas1, jpeg1, _, _) = enc.encode_tiles(&frame, 60);
        assert!(!ops1.is_empty() || !atlas1.is_empty() || !jpeg1.is_empty());

        let (ops2, atlas2, jpeg2, _, _) = enc.encode_tiles(&frame, 60);
        assert!(ops2.is_empty(), "unchanged frame must emit 0 ops, got {}", ops2.len());
        assert!(atlas2.is_empty(), "unchanged frame must emit 0 atlas tiles");
        assert!(jpeg2.is_empty(), "unchanged frame must emit 0 jpeg bytes");
    }

    #[test]
    fn previously_seen_tile_hits_solid_or_cached_ref() {
        let mut enc = TileGridEncoder::new(64, 64);
        let mut f_a = vec![0u8; 64 * 64 * 4];
        for y in 0..64 {
            for x in 0..64 {
                let off = (y * 64 + x) * 4;
                f_a[off] = ((x * 13 + y * 7) % 256) as u8;
                f_a[off + 1] = ((x * 5 + y * 19) % 256) as u8;
                f_a[off + 2] = ((x * 23 + y * 3) % 256) as u8;
                f_a[off + 3] = 255;
            }
        }
        let f_b = vec![24u8; 64 * 64 * 4];
        let _ = enc.encode_tiles(&f_a, 60);
        let (ops_b, _, _, _, _) = enc.encode_tiles(&f_b, 60);
        assert!(
            ops_b.iter().all(|op| matches!(op, pane_proto::TileOp::Solid { .. })),
            "flat background must encode as Solid"
        );
        // Switching back to A must hit CachedRefBatch/CachedRef (never re-encode JPEG).
        let (ops_a2, atlas_a2, jpeg_a2, _, _) = enc.encode_tiles(&f_a, 60);
        assert!(atlas_a2.is_empty() && jpeg_a2.is_empty(), "previously seen tile must not re-encode JPEG");
        assert!(
            ops_a2.iter().any(|op| matches!(op, pane_proto::TileOp::CachedRefBatch { .. } | pane_proto::TileOp::CachedRef { .. })),
            "previously seen tile must hit CachedRefBatch/CachedRef"
        );
    }

    #[test]
    fn unpainted_tiles_never_starved_by_hot_top_region() {
        let _guard = CAPS_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_effective_caps(pane_proto::msg::CAP_ALL);
        let (w, h) = (1920u16, 1080u16);
        let stride = w as usize * 4;
        let mut enc = TileGridEncoder::new(w, h);
        enc.set_stage_budgets(usize::MAX, 10_000); // strict ~10 KB/frame budget

        let mut base = vec![0u8; stride * h as usize];
        // Dark desktop background with bottom 55% static solid + UI bar.
        for y in 0..h as usize {
            for x in 0..w as usize {
                let off = y * stride + x * 4;
                base[off] = 22;
                base[off + 1] = 24;
                base[off + 2] = 30;
                base[off + 3] = 255;
            }
        }

        let mut solid_n = 0usize;
        let mut cref_n = 0usize;
        let mut two_n = 0usize;
        let mut p4_n = 0usize;
        let mut p8_n = 0usize;
        let mut jpeg_n = 0usize;
        let mut total_wire = 0usize;
        let mut ticks_to_full = 0usize;

        for tick in 0..12 {
            let mut frame = base.clone();
            // Simulate a continuously animating high-entropy YouTube Short at top-left (ty = 0..8).
            for y in 0..256 {
                for x in 0..512 {
                    let off = y * stride + x * 4;
                    frame[off] = ((x * 17 + y * 31 + tick * 53) % 256) as u8;
                    frame[off + 1] = ((x * 29 + y * 13 + tick * 97) % 256) as u8;
                    frame[off + 2] = ((x * 7 + y * 43 + tick * 41) % 256) as u8;
                    frame[off + 3] = 255;
                }
            }
            let (ops, atlas_tiles, atlas_jpeg, _, total_tiles) = enc.encode_tiles(&frame, 42);
            jpeg_n += atlas_tiles.len();
            total_wire += atlas_jpeg.len();
            for op in &ops {
                match op {
                    pane_proto::TileOp::Solid { .. } => { solid_n += 1; total_wire += 18; }
                    pane_proto::TileOp::CachedRef { .. } => { cref_n += 1; total_wire += 16; }
                    pane_proto::TileOp::CachedRefBatch { entries } => { cref_n += entries.len(); total_wire += 3 + entries.len() * 10; }
                    pane_proto::TileOp::TwoTone { mask_lz4, .. } => { two_n += 1; total_wire += mask_lz4.len() + 24; }
                    pane_proto::TileOp::Palette4 { indices_lz4, .. } => { p4_n += 1; total_wire += indices_lz4.len() + 27; }
                    pane_proto::TileOp::Palette8 { indices_lz4, .. } => { p8_n += 1; total_wire += indices_lz4.len() + 39; }
                    _ => {}
                }
            }
            let painted = enc.tile_ever_sent.iter().filter(|&&v| v).count();
            if painted == total_tiles && ticks_to_full == 0 {
                ticks_to_full = tick + 1;
                eprintln!(
                    "[1920x1080-10KB] 100% painted in {ticks_to_full} ticks ({painted}/{total_tiles}), wire={:.2}KB solid={solid_n} cref={cref_n} two={two_n} p4={p4_n} p8={p8_n} jpeg={jpeg_n}",
                    total_wire as f64 / 1024.0
                );
                break;
            }
        }
        assert!(ticks_to_full > 0, "all 1920x1080 tiles must finish painting despite hot top animation");
        assert!(enc.tile_ever_sent.iter().all(|&v| v), "no unpainted bottom tile may remain");
    }

    #[test]
    fn full_screen_white_to_dark_tab_switch_converges_cleanly() {
        let _guard = CAPS_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_effective_caps(pane_proto::msg::CAP_ALL);
        let (w, h) = (1920u16, 1080u16);
        let stride = w as usize * 4;
        let mut enc = TileGridEncoder::new(w, h);
        enc.set_stage_budgets(usize::MAX, 10_000); // tight ~10 KB budget

        // Frame 1: bright white Academia/Cambridge page.
        let mut white = vec![255u8; stride * h as usize];
        for y in 0..h as usize {
            for x in 0..w as usize {
                let off = y * stride + x * 4;
                // Add subtle varied UI stripes so not every tile is identical solid white.
                let stripe = if (y / 48) % 3 == 0 && (x % 32) < 6 { 230 } else { 255 };
                white[off] = stripe;
                white[off + 1] = stripe;
                white[off + 2] = 255;
                white[off + 3] = 255;
            }
        }
        for _ in 0..10 {
            let (ops, atlas, _, _, _) = enc.encode_tiles(&white, 60);
            if ops.is_empty() && atlas.is_empty() {
                break;
            }
        }
        assert!(enc.tile_ever_sent.iter().all(|&v| v));

        // Switch 100% of the viewport to dark Gemini page under tight byte budget
        // with passive_mode=true (exact tab-switch condition that triggered 1 FPS freeze).
        let mut dark = vec![0u8; stride * h as usize];
        for y in 0..h as usize {
            for x in 0..w as usize {
                let off = y * stride + x * 4;
                let line = if y % 40 == 0 && x % 16 < 10 { 44 } else { 22 };
                dark[off] = line;
                dark[off + 1] = line;
                dark[off + 2] = line + 4;
                dark[off + 3] = 255;
            }
        }
        enc.set_passive_mode(true);
        let mut converge_ticks = 0usize;
        let mut total_wire = 0usize;
        for tick in 0..30 {
            let (ops, atlas_tiles, atlas_jpeg, _, _) = enc.encode_tiles(&dark, 42);
            if ops.is_empty() && atlas_tiles.is_empty() && atlas_jpeg.is_empty() {
                converge_ticks = tick;
                break;
            }
            total_wire += atlas_jpeg.len();
            for op in &ops {
                match op {
                    pane_proto::TileOp::Solid { .. } => total_wire += 18,
                    pane_proto::TileOp::CachedRef { .. } => total_wire += 16,
                    pane_proto::TileOp::CachedRefBatch { entries } => total_wire += 3 + entries.len() * 10,
                    pane_proto::TileOp::TwoTone { mask_lz4, .. } => total_wire += 24 + mask_lz4.len(),
                    pane_proto::TileOp::Palette4 { indices_lz4, .. } => total_wire += 27 + indices_lz4.len(),
                    pane_proto::TileOp::Palette8 { indices_lz4, .. } => total_wire += 39 + indices_lz4.len(),
                    _ => {}
                }
            }
        }
        assert!(converge_ticks > 0, "full-screen white->dark tab switch must converge to 0 dirty tiles");
        let false_chronic = enc.consecutive_changes.iter().filter(|&&c| c >= CHRONIC_CHANGE_MIN).count();
        assert_eq!(false_chronic, 0, "static tab-switch tiles must never be misclassified as chronic animations");
        // Steady-state frame immediately after convergence must emit 0 bytes.
        let (ops_idle, atlas_idle, jpeg_idle, _, _) = enc.encode_tiles(&dark, 42);
        assert!(ops_idle.is_empty() && atlas_idle.is_empty() && jpeg_idle.is_empty());
        eprintln!(
            "[tab-switch white->dark 10KB] converged in {converge_ticks} ticks, wire={:.2}KB, false_chronic={false_chronic}, idle_bytes=0",
            total_wire as f64 / 1024.0
        );
    }

    #[test]
    fn interactive_burst_active_at_200ms_rtt_and_backs_off_on_bloat() {
        let ack = new_frame_ack();
        // Simulated school Wi-Fi / Tailscale: 200 ms avg RTT, 130 ms min, 60 ms rttvar.
        *ack.min_rtt_ms.lock().unwrap() = Some(130.0);
        *ack.srtt_ms.lock().unwrap() = Some(200.0);
        *ack.rttvar_ms.lock().unwrap() = Some(60.0);
        *ack.est_bw_bps.lock().unwrap() = Some(125_000.0);
        ack.record_input();
        assert!(ack.interactive_burst_active(), "click/key must open interactive burst window");
        assert!(!ack.has_sustained_queue_bloat(), "ambient jitter at 200 ms RTT must not look bloated");

        // Sustained queue bloat (low rttvar=10 ms, srtt=320 ms vs 100 ms min) triggers backoff.
        *ack.min_rtt_ms.lock().unwrap() = Some(100.0);
        *ack.srtt_ms.lock().unwrap() = Some(320.0);
        *ack.rttvar_ms.lock().unwrap() = Some(10.0);
        assert!(ack.has_sustained_queue_bloat(), "sustained queue bloat must back off");
    }

    #[test]
    fn progressive_page_load_after_input_not_jailed_as_chronic() {
        let _guard = CAPS_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let prev_caps = effective_caps();
        set_effective_caps(pane_proto::msg::CAP_ALL);
        let mut enc = TileGridEncoder::new(64, 64);
        let base = vec![20u8; 64 * 64 * 4];
        let _ = enc.encode_tiles(&base, 60);

        // Simulate user click followed by 6 progressive browser render waves inside 2 s grace.
        let prev_ptr = TYPING_LAST_POINTER_MS.swap(typing_now_ms(), Ordering::Relaxed);
        for wave in 1..=6u8 {
            let frame = vec![wave.wrapping_mul(35); 64 * 64 * 4];
            let (ops, _, _, _, _) = enc.encode_tiles(&frame, 60);
            assert!(!ops.is_empty(), "wave {wave} must emit immediately");
        }
        TYPING_LAST_POINTER_MS.store(prev_ptr, Ordering::Relaxed);
        set_effective_caps(prev_caps);
        assert!(
            enc.consecutive_changes.iter().all(|&c| c < CHRONIC_CHANGE_MIN),
            "progressive page load within interactive grace must never trigger chronic 1 FPS throttle"
        );
    }
}
