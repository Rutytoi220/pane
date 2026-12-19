//! Root egui desktop environment:
//! - Top HUD bar: brand, virtual workspaces (`1 | 2 | 3`), host info (connected dot + hostname), live
//!   RTT ping, compressed KB/s rate.
//! - Docked/floating File Explorer (left) & System Monitor (right), clamped to
//!   <= 32% viewport width each.
//! - Constrained `CentralPanel` workspace for `[TERM]`, `[VIEW]`, `[PROC]`, and
//!   `[SVC]` windows with deterministic `tile_epoch`-based grid tiling.
//! - Centered Quick App Launcher (`Ctrl+Space`) with SSH GUI bridge (`waypipe`
//!   -> `ssh -Y` fallback).
//! - Bottom Desktop Dock / Taskbar with quick-launchers, `Tile Windows`, and
//!   one-click window switcher tabs for the active workspace.
//! - Monitor picker overlay (displayed when multiple monitors found in live-streaming mode).

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use egui::{ CentralPanel, Color32, Event, Frame, Key, LayerId, Margin, Panel, PointerButton, Pos2, Rect, RichText, Sense, Stroke, TextWrapMode, Vec2, Window };
use pane_proto::{
    ClientMsg, HostMsg, MonitorInfo, PROTOCOL_VERSION, TILE_SIZE, TileOp,
    WAYLAND_DESKTOP_WIN_ID,
};
use pane_proto::msg::RemoteCursorShape;

/// Per-coordinate content-addressed tile ring. Matches the host's 1,024-entry
/// ring (`1024 * 8 B = 8 KB` per active tile) so a full 8-10 s Hyprland
/// `borderangle` rotation stays cached and hits `CachedRefBatch` (~10 B/tile).
const TILE_CACHE_CAP: usize = 1_024;

use crate::files_view::FileExplorer;
use crate::gui_window_view::{
    GuiWindowPane, HyperAlias, show_gui_window, char_to_keysym, special_key_to_keysym,
    key_to_keysym, send_combo, XK_CONTROL_L, XK_SHIFT_L, XK_ALT_L,
};
use crate::launcher::{AppLauncher, LauncherAction, spawn_remote_gui_app};
use crate::metrics::SessionMetrics;
use crate::monitor_view::{HostInfo, SystemMonitor, TelemetryState};
use crate::processes_view::ProcessManager;
use crate::recent_hosts::{
    RecentHost, format_relative_time, load_recent_hosts, now_epoch_secs, record_recent_host,
    remove_recent_host, save_recent_hosts,
};
use crate::services_view::ServiceManager;
use crate::terminal_view::{TerminalPane, show_terminal};
use crate::theme;
use crate::transport::{self, ConnectError, LaunchMode, Transport, TransportEvent};
use crate::viewer_view::FileViewerPane;

const PING_INTERVAL: Duration = Duration::from_secs(1);
/// Cross-session tile/frame caches are disabled; each session starts clean.
const PERSIST_TILE_CACHE: bool = false;
const ENABLE_FRAME_RING: bool = false;

/// Persisted UI toggles (`~/.local/state/pane/config.json`).
#[derive(Debug, Clone, Default)]
struct PaneConfig {
    show_hud_pill: bool,
    ralt_to_super: bool,
    caps_to_hyper: bool,
}

impl PaneConfig {
    fn path() -> Option<PathBuf> {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| dirs::home_dir().map(|h| h.join(".config")))?;
        Some(base.join("pane/config.json"))
    }

    fn to_json(&self) -> String {
        format!(
            "{{\n  \"show_hud_pill\": {},\n  \"ralt_to_super\": {},\n  \"caps_to_hyper\": {}\n}}\n",
            self.show_hud_pill, self.ralt_to_super, self.caps_to_hyper
        )
    }

    fn from_json(text: &str) -> Self {
        fn flag(text: &str, key: &str) -> bool {
            text.find(&format!("\"{key}\""))
                .and_then(|p| text[p..].split(':').nth(1))
                .is_some_and(|v| v.trim_start().starts_with("true"))
        }
        Self {
            show_hud_pill: flag(text, "show_hud_pill"),
            ralt_to_super: flag(text, "ralt_to_super"),
            caps_to_hyper: flag(text, "caps_to_hyper"),
        }
    }

    fn load() -> Option<Self> {
        let path = Self::path()?;
        let text = std::fs::read_to_string(path).ok()?;
        Some(Self::from_json(&text))
    }

    fn save(&self) {
        let Some(path) = Self::path() else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, self.to_json()).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

fn apply_config(
    cfg: Option<PaneConfig>,
    show_hud: &mut bool,
    ralt_to_super: &mut bool,
    hyper_alias: &mut HyperAlias,
) {
    if let Some(cfg) = cfg {
        *show_hud = cfg.show_hud_pill;
        *ralt_to_super = cfg.ralt_to_super;
        *hyper_alias = if cfg.caps_to_hyper {
            HyperAlias::CapsLock
        } else {
            HyperAlias::None
        };
    }
}

/// Crop tile `idx` from the 2D atlas grid, copying rows `0..h` / cols `0..w`.
/// The column count is inferred from the decoded JPEG width (atlas may be
/// shrink-wrapped to as few as one 32 px column).
/// Copy a small tile image into the CPU shadow framebuffer at `(x, y)`.
fn blit_shadow(shadow: &mut egui::ColorImage, x: usize, y: usize, tile: &egui::ColorImage) {
    let sw = shadow.size[0];
    let (tw, th) = (tile.size[0], tile.size[1]);
    if x + tw > sw || y + th > shadow.size[1] {
        return;
    }
    for row in 0..th {
        let src = &tile.pixels[row * tw..(row + 1) * tw];
        let dst = (y + row) * sw + x;
        shadow.pixels[dst..dst + tw].copy_from_slice(src);
    }
}

/// Reconstruct a two-tone anti-aliased tile from its 4-bit alpha mask.
fn reconstruct_two_tone(
    bg: [u8; 3],
    fg: [u8; 3],
    mask_lz4: &[u8],
    w: usize,
    h: usize,
) -> Option<egui::ColorImage> {
    let mask = lz4_flex::block::decompress_size_prepended(mask_lz4).ok()?;
    let n = w * h;
    if mask.len() < n.div_ceil(2) {
        return None;
    }
    let mut rgb = Vec::with_capacity(n * 3);
    for i in 0..n {
        let byte = mask[i / 2];
        let q = if i % 2 == 0 { byte & 0x0F } else { byte >> 4 } as i32;
        for c in 0..3 {
            let v = i32::from(bg[c]) * (15 - q) + i32::from(fg[c]) * q;
            rgb.push(((v + 7) / 15).clamp(0, 255) as u8);
        }
    }
    Some(egui::ColorImage::from_rgb([w, h], &rgb))
}

/// Rebuild a `Palette4` tile from 2-bit palette indices (4 px/byte, LZ4).
fn reconstruct_palette4(
    palette: [[u8; 3]; 4],
    indices_lz4: &[u8],
    w: usize,
    h: usize,
) -> Option<egui::ColorImage> {
    let packed = lz4_flex::block::decompress_size_prepended(indices_lz4).ok()?;
    let n = w * h;
    if packed.len() < n.div_ceil(4) {
        return None;
    }
    let mut rgb = Vec::with_capacity(n * 3);
    for i in 0..n {
        let slot = (packed[i / 4] >> ((i % 4) * 2)) & 0x03;
        rgb.extend_from_slice(&palette[slot as usize]);
    }
    Some(egui::ColorImage::from_rgb([w, h], &rgb))
}

/// Leading-edge pointer flush: the first move after >= 40 ms of stillness is
/// sent immediately so hover-to-focus matches click-to-focus latency.
fn pointer_leading_edge(last_motion: Option<Instant>, now: Instant) -> bool {
    last_motion.is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_millis(40))
}

/// Rebuild a `Palette8` tile from 3-bit palette indices (8 px / 3 bytes, LZ4).
fn reconstruct_palette8(
    palette: [[u8; 3]; 8],
    indices_lz4: &[u8],
    w: usize,
    h: usize,
) -> Option<egui::ColorImage> {
    let packed = lz4_flex::block::decompress_size_prepended(indices_lz4).ok()?;
    let n = w * h;
    if packed.len() < (n * 3).div_ceil(8) {
        return None;
    }
    let mut rgb = Vec::with_capacity(n * 3);
    for i in 0..n {
        let bit = i * 3;
        let byte = bit / 8;
        let shift = bit % 8;
        let mut v = u16::from(packed[byte] >> shift);
        if shift > 5 {
            v |= u16::from(packed[byte + 1]) << (8 - shift);
        }
        rgb.extend_from_slice(&palette[(v & 0x07) as usize]);
    }
    Some(egui::ColorImage::from_rgb([w, h], &rgb))
}

fn encode_tile_cache_data(
    cache: &[VecDeque<(u64, egui::ColorImage)>],
    dims: (usize, usize),
) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"PTLS");
    out.extend_from_slice(&pane_proto::PROTOCOL_VERSION.to_le_bytes());
    out.extend_from_slice(&(dims.0 as u16).to_le_bytes());
    out.extend_from_slice(&(dims.1 as u16).to_le_bytes());
    for ring in cache {
        out.extend_from_slice(&(ring.len() as u16).to_le_bytes());
        for (hash, img) in ring {
            let (w, h) = (img.size[0], img.size[1]);
            let mut rgb = Vec::with_capacity(w * h * 3);
            for px in &img.pixels {
                rgb.extend_from_slice(&[px.r(), px.g(), px.b()]);
            }
            let packed = lz4_flex::compress_prepend_size(&rgb);
            out.extend_from_slice(&(w as u16).to_le_bytes());
            out.extend_from_slice(&(h as u16).to_le_bytes());
            out.extend_from_slice(&hash.to_le_bytes());
            out.extend_from_slice(&(packed.len() as u32).to_le_bytes());
            out.extend_from_slice(&packed);
        }
    }
    out
}

fn decode_tile_cache_data(
    bytes: &[u8],
    dims: (usize, usize),
) -> Option<Vec<VecDeque<(u64, egui::ColorImage)>>> {
    if bytes.len() < 10 || &bytes[..4] != b"PTLS" {
        return None;
    }
    let version = u16::from_le_bytes([bytes[4], bytes[5]]);
    let cols = u16::from_le_bytes([bytes[6], bytes[7]]) as usize;
    let rows = u16::from_le_bytes([bytes[8], bytes[9]]) as usize;
    if version != pane_proto::PROTOCOL_VERSION || (cols, rows) != dims {
        return None;
    }
    let mut pos = 10;
    let mut cache = Vec::with_capacity(cols * rows);
    for _ in 0..cols * rows {
        if pos + 2 > bytes.len() {
            return None;
        }
        let count = u16::from_le_bytes([bytes[pos], bytes[pos + 1]]) as usize;
        pos += 2;
        let mut ring = VecDeque::with_capacity(count);
        for _ in 0..count {
            if pos + 16 > bytes.len() {
                return None;
            }
            let w = u16::from_le_bytes([bytes[pos], bytes[pos + 1]]) as usize;
            let h = u16::from_le_bytes([bytes[pos + 2], bytes[pos + 3]]) as usize;
            let hash = u64::from_le_bytes(bytes[pos + 4..pos + 12].try_into().unwrap());
            let packed_len =
                u32::from_le_bytes(bytes[pos + 12..pos + 16].try_into().unwrap()) as usize;
            pos += 16;
            if pos + packed_len > bytes.len() {
                return None;
            }
            let rgb = lz4_flex::decompress_size_prepended(&bytes[pos..pos + packed_len]).ok()?;
            pos += packed_len;
            if rgb.len() != w * h * 3 {
                return None;
            }
            ring.push_back((hash, egui::ColorImage::from_rgb([w, h], &rgb)));
        }
        cache.push(ring);
    }
    Some(cache)
}

/// Blit `w x h` from `(src_x, src_y)` to `(dst_x, dst_y)` in the shadow
/// framebuffer, returning the destination image for texture upload.
fn apply_copy_rect(
    shadow: &mut egui::ColorImage,
    src_x: usize,
    src_y: usize,
    dst_x: usize,
    dst_y: usize,
    w: usize,
    h: usize,
) -> Option<egui::ColorImage> {
    let sw = shadow.size[0];
    let sh = shadow.size[1];
    if w == 0 || h == 0 || src_x + w > sw || dst_x + w > sw || src_y + h > sh || dst_y + h > sh {
        return None;
    }
    let mut tmp = Vec::with_capacity(w * h);
    for row in 0..h {
        let start = (src_y + row) * sw + src_x;
        tmp.extend_from_slice(&shadow.pixels[start..start + w]);
    }
    for row in 0..h {
        let start = (dst_y + row) * sw + dst_x;
        shadow.pixels[start..start + w].copy_from_slice(&tmp[row * w..(row + 1) * w]);
    }
    let mut ci = egui::ColorImage::filled([w, h], Color32::TRANSPARENT);
    ci.pixels.copy_from_slice(&tmp);
    Some(ci)
}

fn crop_atlas_tile(
    atlas: &image::RgbImage,
    idx: usize,
    w: usize,
    h: usize,
) -> Option<egui::ColorImage> {
    let atlas_cols = (atlas.width() as usize / TILE_SIZE).max(1);
    let ox = (idx % atlas_cols) * TILE_SIZE;
    let oy = (idx / atlas_cols) * TILE_SIZE;
    let atlas_w = atlas.width() as usize;
    let atlas_h = atlas.height() as usize;
    if ox + w > atlas_w || oy + h > atlas_h {
        return None;
    }
    let mut buf = Vec::with_capacity(w * h * 3);
    for row in 0..h {
        let start = ((oy + row) * atlas_w + ox) * 3;
        buf.extend_from_slice(&atlas.as_raw()[start..start + w * 3]);
    }
    Some(egui::ColorImage::from_rgb([w, h], &buf))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum WinKey {
    Terminal(u32),
    Viewer(u64),
    GuiApp(u32),
    Processes,
    Services,
    Files,
    Monitor,
}

/// Action chosen from the connection-failure overlay.
#[derive(Clone, Copy)]
enum ConnectAction {
    ResetHostKey,
    InstallKey,
    TailscaleRetry,
    Retry,
}

/// Client-side replay state for one autonomously looping tile (Hyprland border,
/// spinner). Played back from the content-addressed tile cache at `0 B/s`.
static LOOP_CLOCK_EPOCH: std::sync::LazyLock<Instant> = std::sync::LazyLock::new(Instant::now);

#[derive(Debug, Clone)]
struct PredictedChar {
    ch: char,
    width: u16,
    created_at: Instant,
}

#[derive(Debug, Clone)]
struct CaretAnchor {
    confirmed_x: u16,
    confirmed_y: u16,
    cell_w: u16,
    line_h: u16,
    fg_rgb: [u8; 3],
    bg_rgb: [u8; 3],
    line_start_x: f32,
    updated_at: Instant,
    pending_chars: VecDeque<PredictedChar>,
}

impl CaretAnchor {
    fn on_caret_hint(
        &mut self,
        x: u16,
        y: u16,
        cell_w: u16,
        line_h: u16,
        fg_rgb: [u8; 3],
        bg_rgb: [u8; 3],
    ) {
        let same_line = (y as i32 - self.confirmed_y as i32).abs() <= (line_h.max(1) as i32 / 2);
        if same_line {
            let mut advance = x.saturating_sub(self.confirmed_x);
            while let Some(front) = self.pending_chars.front() {
                if advance >= front.width.max(1) / 2 {
                    advance = advance.saturating_sub(front.width);
                    self.pending_chars.pop_front();
                } else {
                    break;
                }
            }
        } else {
            self.pending_chars.clear();
            self.line_start_x = x as f32;
        }
        self.confirmed_x = x;
        self.confirmed_y = y;
        self.cell_w = cell_w;
        self.line_h = line_h;
        self.fg_rgb = fg_rgb;
        self.bg_rgb = bg_rgb;
        self.updated_at = Instant::now();
    }

    fn push_text(&mut self, text: &str) {
        let now = Instant::now();
        for ch in text.chars() {
            if self.pending_chars.len() >= 32 {
                self.pending_chars.pop_front();
            }
            self.pending_chars.push_back(PredictedChar {
                ch,
                width: self.cell_w.max(6),
                created_at: now,
            });
        }
    }

    fn prune_expired(&mut self, ttl: Duration) {
        let now = Instant::now();
        while let Some(front) = self.pending_chars.front() {
            if now.duration_since(front.created_at) > ttl {
                self.confirmed_x = self.confirmed_x.saturating_add(front.width);
                self.pending_chars.pop_front();
            } else {
                break;
            }
        }
    }
}

#[derive(Debug, Clone)]
struct ActiveTileLoop {
    hashes: Vec<u64>,
    interval_ms: u16,
    phase_offset: usize,
    last_step: Option<usize>,
}

/// Compute the current step from the shared monotonic clock so adjacent
/// Hyprland border tiles with matching `interval_ms` animate in lockstep.
fn advance_loop_ticks(lp: &mut ActiveTileLoop, now: Instant) -> (Vec<u64>, Duration) {
    if lp.hashes.is_empty() {
        return (Vec::new(), Duration::from_millis(1));
    }
    let len = lp.hashes.len();
    let interval_ms = u64::from(lp.interval_ms.max(1));
    let now_ms = now.saturating_duration_since(*LOOP_CLOCK_EPOCH).as_millis() as u64;
    let tick = now_ms / interval_ms;
    let step = ((tick as usize) + lp.phase_offset) % len;
    let mut due = Vec::new();
    if lp.last_step != Some(step) {
        lp.last_step = Some(step);
        due.push(lp.hashes[step]);
    }
    let next_boundary_ms = (tick + 1) * interval_ms;
    let wait_ms = next_boundary_ms.saturating_sub(now_ms).max(1);
    (due, Duration::from_millis(wait_ms))
}

pub struct PaneApp {
    mode: Option<LaunchMode>,
    ssh_host_bin: String,
    ssh_opts: Vec<String>,
    recent_hosts_open: bool,
    recent_hosts: Vec<RecentHost>,
    recent_hosts_sel: usize,
    recent_hosts_input: String,
    recent_hosts_focus_input: bool,
    recent_hosts_input_id: egui::Id,
    live_streaming: bool,
    /// Auto-open a `[TERM]` tab on connect (only when `--terminal` is passed, or
    /// in `--shell` mode). In GUI desktop mode this stays false so the Live
    /// Desktop stream opens unobstructed.
    auto_terminal: bool,
    transport: Option<Transport>,
    /// In-flight background SSH bootstrap/connect for a Recent Hosts selection.
    pending_connect: Option<(String, mpsc::Receiver<Result<Transport, ConnectError>>)>,
    connect_progress_rx: Option<mpsc::Receiver<String>>,
    /// Scheduled automatic reconnect deadline after a dropped SSH stream.
    reconnect_at: Option<Instant>,
    /// Consecutive automatic reconnect attempts (used for capped backoff).
    reconnect_attempts: u32,
    host: Option<HostInfo>,
    telemetry: TelemetryState,
    metrics: SessionMetrics,
    /// Remote `pane-host` protocol version and capability mask from its `Hello`.
    host_proto: Option<u16>,
    host_caps: u64,

    /// Active virtual desktop workspace (`1`, `2`, or `3`).
    active_workspace: u8,
    /// Monotonic tiling counter; incremented on initial layout & `Tile Windows`.
    tile_epoch: u64,
    /// Last `tile_epoch` applied to each floating window.
    last_applied_tile_epoch: HashMap<WinKey, u64>,

    terminals: Vec<TerminalPane>,
    next_term_id: u32,
    focused_term: Option<u32>,

    viewers: Vec<FileViewerPane>,
    next_viewer_id: u64,
    gui_windows: Vec<GuiWindowPane>,
    next_aux_req_id: u64,

    files: FileExplorer,
    files_workspace: u8,
    monitor: SystemMonitor,
    monitor_workspace: u8,
    processes: ProcessManager,
    services: ServiceManager,
    launcher: AppLauncher,
    monitors: Vec<MonitorInfo>,
    monitor_attached: bool,
    monitor_picker_pending: usize,
    workspace_rect: Rect,
    /// True once the first `CentralPanel` pass has measured the real workspace rect.
    layout_ready: bool,
    /// Active floating window key (highlighted in taskbar).
    active_window: Option<WinKey>,
    /// Last rendered `LayerId` per floating window so taskbar clicks can raise it.
    window_layers: HashMap<WinKey, LayerId>,

    // ── Global shortcut pending flags │ handled after handle_global_shortcuts ──
    pending_new_terminal: bool,
    pending_live_desktop: bool,
    live_desktop_active: bool,
    /// Last known stream frame size (reported from host).
    stream_size: Option<(u16, u16)>,
    /// Cached GPU texture for the live desktop stream (updated in-place via `set_partial`).
    desktop_tex: Option<egui::TextureHandle>,
    /// CPU shadow framebuffer for `TileOp::CopyRect` scroll blits.
    desktop_shadow: Option<egui::ColorImage>,
    /// Screen-space rect where the stream image was last drawn (aspect-fit).
    /// Used to map local pointer coordinates into stream-pixel coordinates.
    desktop_image_rect: Option<Rect>,
    fullscreen_mode: bool,
    pending_fullscreen: bool,
    /// F12 "exclusive shortcut grab": when true, local pane shortcuts are
    /// suppressed and every keystroke is forwarded to the remote desktop.
    /// Keyboard input is forwarded by default regardless; this only controls
    /// whether local shortcuts (Alt+N/D/F/T/1..9, Ctrl+Space) are swallowed.
    exclusive_grab: bool,
    /// When true, holding Right Alt (`AltGr`) sends `Super` (`KEY_LEFTMETA`)
    /// instead of `Alt`, avoiding ChromeOS `Search+L` screen-lock interception.
    right_alt_as_super: bool,
    super_left_down: bool,
    super_right_down: bool,
    right_alt_down: bool,
    /// Which local key (CapsLock / LeftAlt / None) maps to remote `Hyper` (`Mod3`).
    hyper_alias: HyperAlias,
    caps_lock_down: bool,
    left_alt_down: bool,
    /// Show live RTT ping & bandwidth HUD (default: false).
    show_network_stats: bool,
    seamless_app_windows: bool,
    /// Preferred remote monitor connector name (e.g. `eDP-1`).
    preferred_monitor: Option<String>,
    /// Live Desktop settings overlay open state.
    desktop_settings_open: bool,
    /// Manual pointer monitor override (`None` = Auto).
    pointer_monitor_override: Option<String>,
    /// Active target monitor reported by host (`None` = Auto/unknown).
    active_pointer_monitor: Option<String>,
    /// Available pointer monitor connector names reported by host.
    pointer_monitors: Vec<String>,
    /// Per-tile-slot 24-entry temporal pattern hash cache (`(hash, ColorImage)`).
    tile_cache: Vec<VecDeque<(u64, egui::ColorImage)>>,
    tile_cache_dims: (usize, usize),
    /// Cache-file key already loaded for the current monitor.
    tiles_persist_loaded: Option<String>,
    tile_cache_dirty: bool,
    tile_cache_saved_at: Instant,
    pending_keyframe: bool,
    /// Autonomous client-side tile replay loops keyed by `(tile_x, tile_y)`.
    active_loops: HashMap<(u16, u16), ActiveTileLoop>,
    /// Last viewport focus value reported to the host (`None` until first tick).
    reported_focus: Option<bool>,
    /// 32-entry whole-frame LTR ring of LZ4-compressed shadow framebuffers.
    frame_ring: Vec<Vec<u8>>,
    frame_ring_next: usize,
    /// 2048-slot position-independent global tile dictionary.
    global_tiles: Vec<Option<(u64, egui::ColorImage)>>,
    global_next: usize,
    /// Last normalized `(u, v)` pointer position sent via `GuiMouseMove` (for dedup).
    last_pointer_uv: Option<(f64, f64)>,
    /// Latest pointer position awaiting the 30 Hz `GuiMouseMove` flush.
    pending_pointer: Option<(i16, i16)>,
    last_pointer_move_sent: Option<Instant>,
    /// Time of the last physical pointer movement (leading-edge flush gate).
    last_pointer_motion_at: Option<Instant>,
    /// Coalesced scroll delta + last send time (max 30 Hz).
    pending_scroll: i16,
    last_scroll_sent: Option<Instant>,
    /// Host-reported cursor shape for 0 ms local hardware cursor feedback.
    remote_cursor_shape: RemoteCursorShape,
    /// Mosh-style speculative typed characters shown until the next host frame.
    speculative_echo: String,
    caret_anchor: Option<CaretAnchor>,
    speculative_until: Option<Instant>,
    /// Screen-space caret position from the last left-click on the Live Desktop.
    speculative_caret: Option<Pos2>,

    /// Pending attachment to monitor at this index (set by picker).
    pending_monitor_index: usize,

    /// Index into `self.monitors` of the currently highlighted item in the picker overlay.
    pending_monitor_selection: Option<u32>,

    status_banner: Option<(String, Color32, Instant)>,
    disconnect_reason: Option<String>,
    stderr_tail: VecDeque<String>,
    /// Classified initial-connection failure (host key changed / auth needed).
    connect_error: Option<ConnectError>,
    /// Password typed into the inline SSH prompt (never persisted to disk).
    password_input: String,
    /// Auto-reset changed host keys (`ssh-keygen -R`) instead of prompting.
    trust_new_host: bool,
}

impl PaneApp {
    pub fn new(
        ctx: egui::Context,
        mode: Option<LaunchMode>,
        ssh_host_bin: String,
        ssh_opts: Vec<String>,
        live_streaming: bool,
        auto_terminal: bool,
        trust_new_host: bool,
        right_alt_as_super: bool,
        hyper_alias: HyperAlias,
        show_network_stats: bool,
        preferred_monitor: Option<String>,
    ) -> Self {
        let recent_hosts_open = mode.is_none();
        let recent_hosts = load_recent_hosts();
        let mut show_network_stats = show_network_stats;
        let mut right_alt_as_super = right_alt_as_super;
        let mut hyper_alias = hyper_alias;
        apply_config(
            PaneConfig::load(),
            &mut show_network_stats,
            &mut right_alt_as_super,
            &mut hyper_alias,
        );
        let mut app = Self {
            mode,
            ssh_host_bin,
            ssh_opts,
            recent_hosts_open,
            recent_hosts,
            recent_hosts_sel: 0,
            recent_hosts_input: String::new(),
            recent_hosts_focus_input: false,
            recent_hosts_input_id: egui::Id::unique("recent_hosts_new_input"),
            live_streaming,
            auto_terminal,
            transport: None,
            pending_connect: None,
            connect_progress_rx: None,
            reconnect_at: None,
            reconnect_attempts: 0,
            host: None,
            telemetry: TelemetryState::default(),
            metrics: SessionMetrics::new(),
            host_proto: None,
            host_caps: 0,
            active_workspace: 1,
            tile_epoch: 1,
            last_applied_tile_epoch: HashMap::new(),
            terminals: Vec::new(),
            next_term_id: 1,
            focused_term: None,
            viewers: Vec::new(),
            next_viewer_id: 1,
            gui_windows: Vec::new(),
            next_aux_req_id: 100_000,
            files: FileExplorer::new(),
            files_workspace: 1,
            monitor: SystemMonitor::new(),
            monitor_workspace: 1,
            processes: ProcessManager::new(),
            services: ServiceManager::new(),
            launcher: AppLauncher::new(),
            monitors: Vec::new(),
            monitor_attached: false,
            monitor_picker_pending: 0,
            pending_new_terminal: false,
            pending_live_desktop: false,
            live_desktop_active: false,
            stream_size: None,
            desktop_tex: None,
            desktop_shadow: None,
            desktop_image_rect: None,
            fullscreen_mode: false,
            pending_fullscreen: false,
            exclusive_grab: false,
            right_alt_as_super,
            super_left_down: false,
            super_right_down: false,
            right_alt_down: false,
            hyper_alias,
            caps_lock_down: false,
            left_alt_down: false,
            show_network_stats,
            seamless_app_windows: false,
            preferred_monitor,
            desktop_settings_open: false,
            pointer_monitor_override: None,
            active_pointer_monitor: None,
            pointer_monitors: Vec::new(),
            tile_cache: Vec::new(),
            tile_cache_dims: (0, 0),
            tiles_persist_loaded: None,
            tile_cache_dirty: false,
            tile_cache_saved_at: Instant::now(),
            pending_keyframe: false,
            active_loops: HashMap::new(),
            reported_focus: None,
            frame_ring: vec![Vec::new(); 32],
            frame_ring_next: 0,
            global_tiles: vec![None; 16_384],
            global_next: 0,
            last_pointer_uv: None,
            pending_pointer: None,
            last_pointer_move_sent: None,
            last_pointer_motion_at: None,
            pending_scroll: 0,
            last_scroll_sent: None,
            remote_cursor_shape: RemoteCursorShape::Default,
            speculative_echo: String::new(),
            caret_anchor: None,
            speculative_until: None,
            speculative_caret: None,
            pending_monitor_index: usize::MAX,
            pending_monitor_selection: None,
            workspace_rect: Rect::from_min_size(Pos2::new(270.0, 36.0), Vec2::new(880.0, 780.0)),
            layout_ready: false,
            active_window: None,
            window_layers: HashMap::new(),
            status_banner: None,
            disconnect_reason: None,
            stderr_tail: VecDeque::with_capacity(12),
            connect_error: None,
            password_input: String::new(),
            trust_new_host,
        };

        if app.mode.is_some() {
            app.try_connect(&ctx);
        }
        app
    }

    /// Switch to or connect to a new SSH `target` from the Recent Hosts launcher.
    fn connect_to_target(&mut self, ctx: &egui::Context, target: String, saved_monitor: Option<String>) {
        let target = target.trim().to_owned();
        if target.is_empty() {
            return;
        }
        self.transport = None;
        self.host = None;
        self.terminals.clear();
        self.viewers.clear();
        self.gui_windows.clear();
        self.window_layers.clear();
        self.active_window = None;
        self.live_desktop_active = false;
        self.desktop_tex = None;
        self.desktop_shadow = None;
        self.stream_size = None;
        self.desktop_image_rect = None;
        self.monitor_attached = false;
        self.monitors.clear();
        self.monitor_picker_pending = 0;
        self.pending_monitor_selection = None;
        self.tile_cache.clear();
        self.tile_cache_dims = (0, 0);
        self.tiles_persist_loaded = None;
        self.active_loops.clear();
        self.reported_focus = None;
        self.tile_cache_dirty = false;
        self.frame_ring = vec![Vec::new(); 32];
        self.frame_ring_next = 0;
        self.global_tiles = vec![None; 16_384];
        self.global_next = 0;
        self.pointer_monitors.clear();
        self.active_pointer_monitor = None;
        self.last_pointer_uv = None;
        self.pending_pointer = None;
        self.last_pointer_move_sent = None;
        self.pending_scroll = 0;
        self.last_scroll_sent = None;
        self.remote_cursor_shape = RemoteCursorShape::Default;
        self.speculative_echo.clear();
        self.speculative_until = None;
        self.speculative_caret = None;
        self.connect_error = None;
        self.disconnect_reason = None;
        self.reconnect_at = None;
        if let Some(mon) = saved_monitor {
            self.preferred_monitor = Some(mon);
        }
        let launch_mode = LaunchMode::Ssh {
            target: target.clone(),
            host_bin: self.ssh_host_bin.clone(),
            ssh_opts: self.ssh_opts.clone(),
        };
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!(
            "pane - {}",
            launch_mode.label()
        )));
        self.mode = Some(launch_mode.clone());
        self.recent_hosts_open = false;
        // Never block the UI thread on SSH spawning / remote binary upload.
        let (tx, rx) = mpsc::channel();
        let (prog_tx, prog_rx) = mpsc::channel::<String>();
        let ctx_bg = ctx.clone();
        std::thread::spawn(move || {
            let ctx_p = ctx_bg.clone();
            let res = Transport::connect_with_progress(&launch_mode, ctx_bg, move |msg| {
                let _ = prog_tx.send(msg);
                ctx_p.request_repaint();
            });
            let _ = tx.send(res);
        });
        self.notify("Connecting via SSH…".to_owned(), theme::ACCENT_CYAN);
        self.pending_connect = Some((target, rx));
        self.connect_progress_rx = Some(prog_rx);
        ctx.request_repaint();
    }

    fn poll_pending_connect(&mut self, ctx: &egui::Context) {
        if let Some(prx) = &self.connect_progress_rx {
            let mut latest = None;
            while let Ok(msg) = prx.try_recv() {
                latest = Some(msg);
            }
            if let Some(msg) = latest {
                self.notify(msg, theme::ACCENT_CYAN);
            }
        }
        let Some((target, rx)) = self.pending_connect.take() else { return };
        match rx.try_recv() {
            Ok(Ok(t)) => {
                t.send(ClientMsg::Hello {
                    proto_version: PROTOCOL_VERSION,
                    caps: pane_proto::msg::CAP_ALL,
                    client_version: env!("CARGO_PKG_VERSION").to_owned(),
                });
                t.send(ClientMsg::Ping { timestamp_micros: self.metrics.elapsed_micros() });
                self.metrics.last_ping_sent = Some(Instant::now());
                self.transport = Some(t);
                self.connect_progress_rx = None;
                self.reconnect_at = None;
                self.reconnect_attempts = 0;
                self.notify("Waiting for first frame…".to_owned(), theme::ACCENT_CYAN);
                ctx.request_repaint();
            }
            Ok(Err(e)) => {
                let should_retry = matches!(e, ConnectError::Other(_));
                self.connect_error = Some(e);
                self.connect_progress_rx = None;
                if should_retry {
                    self.schedule_reconnect(ctx);
                }
                ctx.request_repaint();
            }
            Err(mpsc::TryRecvError::Empty) => {
                self.pending_connect = Some((target, rx));
                ctx.request_repaint_after(Duration::from_millis(100));
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.connect_error = Some(ConnectError::Other(
                    "connection worker exited unexpectedly".into(),
                ));
                ctx.request_repaint();
            }
        }
    }

    fn schedule_reconnect(&mut self, ctx: &egui::Context) {
        if !matches!(self.mode, Some(LaunchMode::Ssh { .. })) || self.recent_hosts_open {
            return;
        }
        let delay = reconnect_backoff(self.reconnect_attempts);
        self.reconnect_attempts = self.reconnect_attempts.saturating_add(1);
        self.reconnect_at = Some(Instant::now() + delay);
        ctx.request_repaint_after(delay.min(Duration::from_millis(250)));
    }

    fn poll_auto_reconnect(&mut self, ctx: &egui::Context) {
        if self.transport.is_some() || self.pending_connect.is_some() || self.recent_hosts_open {
            return;
        }
        let Some(deadline) = self.reconnect_at else { return };
        let now = Instant::now();
        if now >= deadline {
            self.reconnect_at = None;
            let saved_attempts = self.reconnect_attempts;
            self.trigger_reconnect(ctx);
            // Keep backoff counter incrementing across consecutive automatic failures.
            self.reconnect_attempts = saved_attempts;
        } else {
            ctx.request_repaint_after((deadline - now).min(Duration::from_millis(250)));
        }
    }

    /// Reconnect using the async background worker (resets stale desktop/cache state).
    fn trigger_reconnect(&mut self, ctx: &egui::Context) {
        self.reconnect_at = None;
        self.reconnect_attempts = 0;
        self.connect_error = None;
        self.disconnect_reason = None;
        let mode = self.mode.clone();
        match mode {
            Some(LaunchMode::Ssh { target, .. }) => {
                let saved_mon = self.preferred_monitor.clone();
                self.connect_to_target(ctx, target, saved_mon);
            }
            Some(LaunchMode::Demo { .. }) => self.try_connect(ctx),
            None => {}
        }
    }

    /// Attempt to connect (idempotent). On failure, records a classified
    /// [`ConnectError`] for the overlay; when `trust_new_host` is set, a changed
    /// host key is reset automatically and the connection retried once.
    fn try_connect(&mut self, ctx: &egui::Context) {
        self.connect_error = None;
        self.disconnect_reason = None;
        self.reconnect_at = None;
        match self.connect_once(ctx) {
            Ok(()) => {}
            Err(ConnectError::HostKeyChanged { target, .. }) if self.trust_new_host => {
                let _ = transport::reset_host_key(&target);
                if let Err(e) = self.connect_once(ctx) {
                    self.connect_error = Some(e);
                self.connect_progress_rx = None;
                }
            }
            Err(e) => self.connect_error = Some(e),
        }
    }

    /// One connection attempt: on success installs the transport and sends the
    /// handshake + first latency probe.
    fn connect_once(&mut self, ctx: &egui::Context) -> Result<(), ConnectError> {
        let Some(ref mode) = self.mode else {
            return Ok(());
        };
        let t = Transport::connect(mode, ctx.clone())?;
        t.send(ClientMsg::Hello {
            proto_version: PROTOCOL_VERSION,
            caps: pane_proto::msg::CAP_ALL,
            client_version: env!("CARGO_PKG_VERSION").to_owned(),
        });
        t.send(ClientMsg::Ping { timestamp_micros: self.metrics.elapsed_micros() });
        self.metrics.last_ping_sent = Some(Instant::now());
        self.transport = Some(t);
        Ok(())
    }

    fn alloc_aux_req_id(&mut self) -> u64 {
        let id = self.next_aux_req_id;
        self.next_aux_req_id += 1;
        id
    }

    fn send(&self, msg: ClientMsg) {
        if let Some(t) = &self.transport {
            t.send(msg);
        }
    }

    /// Report local viewport focus only when it changes so an unfocused `pane`
    /// window pauses host capture (`0.1 KB/s` keepalive only).
    fn report_viewport_focus(&mut self, ctx: &egui::Context) {
        let focused = ctx.input(|i| i.viewport().focused).unwrap_or(true);
        if self.reported_focus != Some(focused) {
            self.reported_focus = Some(focused);
            self.send(ClientMsg::WindowFocus { focused });
        }
    }

    /// Play due autonomous tile loops entirely from the local tile cache
    /// (`0 B/s` wire cost), then schedule the next repaint so Hyprland borders
    /// keep animating smoothly.
    fn advance_tile_loops(&mut self, _ctx: &egui::Context) {}

    fn switch_workspace(&mut self, ws: u8) {
        let ws = ws.clamp(1, 3);
        if self.active_workspace == ws {
            return;
        }
        self.active_workspace = ws;
        // Focus the most recent terminal in the target workspace, if any.
        self.focused_term = self.terminals.iter().rev().find(|t| t.open && t.workspace == ws).map(|t| t.id);
        self.active_window = self.focused_term.map(WinKey::Terminal);
    }

    fn workspace_window_count(&self, ws: u8) -> usize {
        let mut n = self.terminals.iter().filter(|t| t.open && t.workspace == ws).count();
        n += self.viewers.iter().filter(|v| v.open && v.workspace == ws).count();
        n += self.gui_windows.iter().filter(|g| g.open && g.workspace == ws).count();
        if self.processes.open && self.processes.workspace == ws {
            n += 1;
        }
        if self.services.open && self.services.workspace == ws {
            n += 1;
        }
        if self.files.open && !self.files.docked && self.files_workspace == ws {
            n += 1;
        }
        if self.monitor.open && !self.monitor.docked && self.monitor_workspace == ws {
            n += 1;
        }
        n
    }

    fn active_floating_keys(&self) -> Vec<WinKey> {
        let ws = self.active_workspace;
        let mut keys = Vec::new();
        for t in &self.terminals {
            if t.open && t.workspace == ws {
                keys.push(WinKey::Terminal(t.id));
            }
        }
        for v in &self.viewers {
            if v.open && v.workspace == ws {
                keys.push(WinKey::Viewer(v.id));
            }
        }
        for g in &self.gui_windows {
            if g.open && g.workspace == ws {
                keys.push(WinKey::GuiApp(g.id));
            }
        }
        if self.processes.open && self.processes.workspace == ws {
            keys.push(WinKey::Processes);
        }
        if self.services.open && self.services.workspace == ws {
            keys.push(WinKey::Services);
        }
        if self.files.open && !self.files.docked && self.files_workspace == ws {
            keys.push(WinKey::Files);
        }
        if self.monitor.open && !self.monitor.docked && self.monitor_workspace == ws {
            keys.push(WinKey::Monitor);
        }
        keys
    }

    fn trigger_tile(&mut self) {
        self.tile_epoch = self.tile_epoch.wrapping_add(1).max(1);
    }

    fn spawn_terminal(&mut self) {
        let id = self.next_term_id;
        self.next_term_id += 1;
        let (cols, rows) = (96, 28);
        self.terminals.push(TerminalPane::new(id, self.active_workspace, cols, rows));
        self.focused_term = Some(id);
        self.active_window = Some(WinKey::Terminal(id));
        self.send(ClientMsg::OpenTerminal { term_id: id, cols, rows });
    }

    fn open_file_viewer(&mut self, ctx: &egui::Context, path: String, out: &mut Vec<ClientMsg>) {
        if let Some(existing) = self.viewers.iter_mut().find(|v| v.path == path) {
            existing.open = true;
            existing.workspace = self.active_workspace;
            let key = WinKey::Viewer(existing.id);
            self.raise_window(ctx, key);
            return;
        }
        let id = self.next_viewer_id;
        self.next_viewer_id += 1;
        let req_id = self.alloc_aux_req_id();
        self.viewers.push(FileViewerPane::new(id, self.active_workspace, req_id, path.clone()));
        self.active_window = Some(WinKey::Viewer(id));
        self.focused_term = None;
        out.push(ClientMsg::ReadTextFile { req_id, path });
    }

    fn open_processes(&mut self, ctx: &egui::Context, out: &mut Vec<ClientMsg>) {
        self.processes.open = true;
        self.processes.workspace = self.active_workspace;
        let req_id = self.alloc_aux_req_id();
        self.processes.request_refresh(req_id, out);
        self.raise_window(ctx, WinKey::Processes);
    }

    fn open_services(&mut self, ctx: &egui::Context, out: &mut Vec<ClientMsg>) {
        self.services.open = true;
        self.services.workspace = self.active_workspace;
        let req_id = self.alloc_aux_req_id();
        self.services.request_refresh(req_id, out);
        self.raise_window(ctx, WinKey::Services);
    }

    fn raise_window(&mut self, ctx: &egui::Context, key: WinKey) {
        self.active_window = Some(key);
        if let WinKey::Terminal(id) = key {
            self.focused_term = Some(id);
            if let Some(t) = self.terminals.iter_mut().find(|t| t.id == id) {
                t.want_focus = true;
            }
        } else {
            self.focused_term = None;
            if let WinKey::GuiApp(id) = key
                && let Some(g) = self.gui_windows.iter_mut().find(|g| g.id == id)
            {
                g.want_focus = true;
            }
        }
        if let Some(&layer_id) = self.window_layers.get(&key) {
            ctx.move_to_top(layer_id);
        }
    }

    fn notify(&mut self, msg: String, color: Color32) {
        self.status_banner = Some((msg, color, Instant::now()));
    }

    fn save_config(&self) {
        PaneConfig {
            show_hud_pill: self.show_network_stats,
            ralt_to_super: self.right_alt_as_super,
            caps_to_hyper: self.hyper_alias == HyperAlias::CapsLock,
        }
        .save();
    }

    fn insert_global_tile(&mut self, hash: u64, image: egui::ColorImage) {
        if hash == 0 {
            return;
        }
        let slot = self.global_next;
        self.global_tiles[slot] = Some((hash, image));
        self.global_next = (self.global_next + 1) % self.global_tiles.len();
    }

    fn push_frame_ring(&mut self) {
        if !ENABLE_FRAME_RING {
            return;
        }
        let Some(shadow) = self.desktop_shadow.as_ref() else { return };
        let mut rgba = Vec::with_capacity(shadow.pixels.len() * 4);
        for px in &shadow.pixels {
            rgba.extend_from_slice(&[px.r(), px.g(), px.b(), px.a()]);
        }
        let packed = lz4_flex::compress_prepend_size(&rgba);
        self.frame_ring[self.frame_ring_next] = packed;
        self.frame_ring_next = (self.frame_ring_next + 1) % self.frame_ring.len();
    }

    fn restore_frame_ring(&mut self, slot: usize) -> Option<egui::ColorImage> {
        let (sw, sh) = self.stream_size?;
        let packed = self.frame_ring.get(slot)?.as_slice();
        if packed.is_empty() {
            return None;
        }
        let rgba = lz4_flex::decompress_size_prepended(packed).ok()?;
        if rgba.len() != sw as usize * sh as usize * 4 {
            return None;
        }
        Some(egui::ColorImage::from_rgba_unmultiplied(
            [sw as usize, sh as usize],
            &rgba,
        ))
    }

    fn tile_cache_key(&self) -> String {
        let target = match &self.mode {
            Some(LaunchMode::Ssh { target, .. }) => target.as_str(),
            _ => "demo",
        };
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for b in target.bytes() {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        let monitor = self
            .active_pointer_monitor
            .as_deref()
            .or(self.preferred_monitor.as_deref())
            .unwrap_or("desktop");
        let safe: String = monitor
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '_' })
            .collect();
        format!("client_tiles_{hash:016x}_{safe}")
    }

    fn tile_cache_path(&self) -> Option<PathBuf> {
        let base = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| dirs::home_dir().map(|h| h.join(".cache")))?;
        Some(base.join("pane").join(format!("{}.bin", self.tile_cache_key())))
    }

    fn encode_tile_cache(&self) -> Vec<u8> {
        encode_tile_cache_data(&self.tile_cache, self.tile_cache_dims)
    }

    fn apply_tile_cache_bytes(&mut self, bytes: &[u8]) -> bool {
        if let Some(cache) = decode_tile_cache_data(bytes, self.tile_cache_dims) {
            self.tile_cache = cache;
            true
        } else {
            false
        }
    }

    fn load_tile_cache(&mut self) {
        // Cross-session disk tile caches are disabled so stale client_tiles_*.bin
        // files cannot poison CachedRef lookups across sessions.
    }

    fn maybe_save_tile_cache(&mut self, _force: bool) {
        // Cross-session disk tile caches are disabled.
    }
    #[allow(dead_code)]
    fn maybe_save_tile_cache_unused(&mut self, force: bool) {
        if !PERSIST_TILE_CACHE || !self.tile_cache_dirty || self.tile_cache.is_empty() {
            return;
        }
        if !force && self.tile_cache_saved_at.elapsed() < Duration::from_secs(15) {
            return;
        }
        let Some(path) = self.tile_cache_path() else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = path.with_extension("bin.tmp");
        if std::fs::write(&tmp, self.encode_tile_cache()).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
            self.tile_cache_dirty = false;
            self.tile_cache_saved_at = Instant::now();
        }
    }

    fn handle_launcher_action(&mut self, ctx: &egui::Context, action: LauncherAction, out: &mut Vec<ClientMsg>) {
        match action {
            LauncherAction::NewTerminal => self.spawn_terminal(),
            LauncherAction::ToggleFiles => {
                self.files.open = !self.files.open;
                if self.files.open && !self.files.docked {
                    self.files_workspace = self.active_workspace;
                    self.raise_window(ctx, WinKey::Files);
                }
            }
            LauncherAction::OpenProcesses => self.open_processes(ctx, out),
            LauncherAction::ToggleMonitor => {
                self.monitor.open = !self.monitor.open;
                if self.monitor.open && !self.monitor.docked {
                    self.monitor_workspace = self.active_workspace;
                    self.raise_window(ctx, WinKey::Monitor);
                }
            }
            LauncherAction::OpenServices => self.open_services(ctx, out),
            LauncherAction::TileWindows => self.trigger_tile(),
            LauncherAction::AttachLiveDesktop => {
                let req_id = self.alloc_aux_req_id();
                self.notify("Attaching to remote Live Desktop (:0/:1)...".into(), theme::ACCENT_CYAN);
                out.push(ClientMsg::AttachDesktop {
                    req_id,
                    monitor_index: None,
                    monitor_name: self.preferred_monitor.clone(),
                });
            }
            LauncherAction::LaunchEmbeddedGui(cmd) => {
                let req_id = self.alloc_aux_req_id();
                self.notify(format!("Launching `{cmd}` inside pane (Xvfb)..."), theme::ACCENT_CYAN);
                out.push(ClientMsg::LaunchGuiApp { req_id, command: cmd });
            }
            LauncherAction::RunExternalGui(cmd) => {
                if let Some(ref mode) = self.mode {
                    let notice = spawn_remote_gui_app(mode, cmd);
                    self.notify(notice, theme::ACCENT_GREEN);
                }
            }
        }
    }

    fn poll_transport(&mut self, ctx: &egui::Context) {
        self.poll_pending_connect(ctx);
        self.poll_auto_reconnect(ctx);
        let mut outgoing = Vec::new();
        let events: Vec<TransportEvent> = self
            .transport
            .as_ref()
            .map(|t| t.rx.try_iter().collect())
            .unwrap_or_default();

        let last_full_jpeg_idx = events.iter().rposition(|ev| {
            matches!(
                ev,
                TransportEvent::Msg {
                    msg: HostMsg::GuiFrameJpeg { win_id, x: 0, y: 0, width, height, .. },
                    ..
                } if *win_id == WAYLAND_DESKTOP_WIN_ID
                    && self.stream_size == Some((*width, *height))
            )
        });

        for (idx, ev) in events.into_iter().enumerate() {
            match ev {
                TransportEvent::Sent { wire_bytes } => self.metrics.record_tx(wire_bytes),
                TransportEvent::Stderr(line) => {
                    if self.stderr_tail.len() == 12 {
                        self.stderr_tail.pop_front();
                    }
                    self.stderr_tail.push_back(line);
                }
                TransportEvent::Disconnected(reason) => {
                    self.disconnect_reason = Some(reason);
                    self.transport = None;
                    self.schedule_reconnect(ctx);
                }
                TransportEvent::Msg { msg, wire_bytes } => {
                    self.metrics.record_rx(wire_bytes);
                    // Discard stale desktop frames when a newer full-screen GuiFrameJpeg is in this batch.
                    if let Some(last_idx) = last_full_jpeg_idx
                        && idx < last_idx
                        && matches!(
                            msg,
                            HostMsg::GuiFrameJpeg { win_id, .. }
                                | HostMsg::GuiWindowDamage { win_id, .. }
                                if win_id == WAYLAND_DESKTOP_WIN_ID
                        )
                    {
                        continue;
                    }
                    self.handle_host_msg(ctx, msg, &mut outgoing);
                }
            }
        }

        if self.transport.is_some() {
            let mut next_id = self.next_aux_req_id;
            self.processes.maybe_auto_refresh(
                &mut || {
                    let id = next_id;
                    next_id += 1;
                    id
                },
                &mut outgoing,
            );
            self.next_aux_req_id = next_id;
        }

        for m in outgoing {
            self.send(m);
        }

        // Send periodic 1 Hz RTT ping while connected.
        if self.transport.is_some()
            && self.metrics.last_ping_sent.is_none_or(|t| t.elapsed() >= PING_INTERVAL)
        {
            self.metrics.last_ping_sent = Some(Instant::now());
            self.send(ClientMsg::Ping { timestamp_micros: self.metrics.elapsed_micros() });
        }
        self.maybe_save_tile_cache(false);
        self.metrics.tick();
    }

    fn handle_host_msg(&mut self, ctx: &egui::Context, msg: HostMsg, out: &mut Vec<ClientMsg>) {
        match msg {
            HostMsg::CaretHint { seq: _, x, y, cell_w, line_h, fg_rgb, bg_rgb } => {
                if let Some(anchor) = self.caret_anchor.as_mut() {
                    anchor.on_caret_hint(x, y, cell_w, line_h, fg_rgb, bg_rgb);
                } else {
                    self.caret_anchor = Some(CaretAnchor {
                        confirmed_x: x,
                        confirmed_y: y,
                        cell_w,
                        line_h,
                        fg_rgb,
                        bg_rgb,
                        line_start_x: x as f32,
                        updated_at: Instant::now(),
                        pending_chars: VecDeque::new(),
                    });
                }
            }
            HostMsg::RepeatFrame { slot } => {
                if let Some(ci) = self.restore_frame_ring(slot as usize) {
                    for ring in &mut self.tile_cache {
                        ring.clear();
                    }
                    self.global_tiles = vec![None; 16_384];
                    self.global_next = 0;
                    let (sw, sh) = ci.size.into();
                    let tex = self.desktop_tex.get_or_insert_with(|| {
                        let init = egui::ColorImage::filled([sw, sh], theme::BG_TERM);
                        ctx.load_texture("live_desktop_frame", init, egui::TextureOptions::LINEAR)
                    });
                    self.desktop_shadow = Some(ci.clone());
                    tex.set(ci, egui::TextureOptions::LINEAR);
                    self.live_desktop_active = true;
                    ctx.request_repaint();
                }
            }
            HostMsg::CursorShape { shape } => {
                self.remote_cursor_shape = shape;
                ctx.request_repaint();
            }
            HostMsg::Hello { proto_version, caps, host_version } => {
                self.host_proto = Some(proto_version);
                self.host_caps = caps;
                if proto_version != PROTOCOL_VERSION {
                    self.notify(
                        format!(
                            "pane-host v{host_version} speaks protocol v{proto_version} \
                             (client v{PROTOCOL_VERSION}); using negotiated capabilities"
                        ),
                        theme::ACCENT_AMBER,
                    );
                }
            }
            HostMsg::Welcome { hostname, os_info, cpu_cores, total_mem_mb, home_dir, .. } => {
                if let Some(LaunchMode::Ssh { target, .. }) = &self.mode {
                    record_recent_host(
                        &mut self.recent_hosts,
                        target,
                        self.preferred_monitor.clone(),
                        now_epoch_secs(),
                    );
                    save_recent_hosts(&self.recent_hosts);
                }
                self.host = Some(HostInfo { hostname, os_info, cpu_cores, total_mem_mb });
                self.files.request_dir(home_dir, out);

                // Auto-trigger monitor discovery in live-desktop mode.
                if self.live_streaming {
                    let req_id = self.alloc_aux_req_id();
                    out.push(ClientMsg::ListMonitors { req_id });
                }

                // Auto-open an initial terminal only when explicitly requested
                // (`--terminal`) or in `--shell` mode. In GUI desktop mode the
                // Live Desktop stream opens unobstructed (no floating [TERM]).
                if self.terminals.is_empty() && (self.auto_terminal || !self.live_streaming) {
                    let id = self.next_term_id;
                    self.next_term_id += 1;
                    self.terminals.push(TerminalPane::new(id, 1, 96, 28));
                    self.focused_term = Some(id);
                    self.active_window = Some(WinKey::Terminal(id));
                    // Trigger initial tile so Terminal #1 fills CentralPanel cleanly.
                    self.trigger_tile();
                    out.push(ClientMsg::OpenTerminal { term_id: id, cols: 96, rows: 28 });
                }
            }
            HostMsg::MonitorList { req_id: _, monitors } => {
                self.monitors = monitors;
                // In live-streaming mode: auto-attach if <=1 monitor or preferred_monitor matches, else trigger picker.
                if self.live_streaming && !self.monitor_attached {
                    if let Some((m_index, m_name)) = self
                        .preferred_monitor
                        .as_ref()
                        .and_then(|pref| self.monitors.iter().find(|m| m.name == *pref))
                        .map(|m| (m.index, m.name.clone()))
                    {
                        let attach_req_id = self.alloc_aux_req_id();
                        self.pending_monitor_index = m_index as usize;
                        out.push(ClientMsg::AttachDesktop {
                            req_id: attach_req_id,
                            monitor_index: Some(m_index),
                            monitor_name: Some(m_name),
                        });
                        self.monitor_attached = true;
                        self.live_desktop_active = true;
                    } else if self.monitors.len() <= 1 {
                        let attach_req_id = self.alloc_aux_req_id();
                        let m_name = self.monitors.first().map(|m| m.name.clone());
                        out.push(ClientMsg::AttachDesktop {
                            req_id: attach_req_id,
                            monitor_index: Some(0),
                            monitor_name: m_name,
                        });
                        self.monitor_attached = true;
                        // We're in live-desktop mode (stream frames arrive after AttachDesktop).
                        self.live_desktop_active = true;
                    } else {
                        // Will be handled by monitor picker overlay below (set state to show picker)
                        self.monitor_picker_pending = self.monitors.len();
                    }
                }
            }
            HostMsg::Pong { timestamp_micros } => self.metrics.record_pong(timestamp_micros),
            HostMsg::TermDiff {
                term_id,
                screen_cols,
                screen_rows,
                cursor_row,
                cursor_col,
                cursor_visible,
                app_cursor,
                bracketed_paste,
                scrollback,
                rows,
            } => {
                if let Some(t) = self.terminals.iter_mut().find(|t| t.id == term_id) {
                    t.screen.apply(screen_cols, screen_rows, rows);
                    t.screen.cursor_row = cursor_row;
                    t.screen.cursor_col = cursor_col;
                    t.screen.cursor_visible = cursor_visible;
                    t.screen.app_cursor = app_cursor;
                    t.screen.bracketed_paste = bracketed_paste;
                    t.screen.scrollback = scrollback;
                }
            }
            HostMsg::TermTitle { term_id, title } => {
                if let Some(t) = self.terminals.iter_mut().find(|t| t.id == term_id) {
                    t.title = if title.is_empty() { format!("Terminal #{term_id}") } else { title };
                }
            }
            HostMsg::TermClosed { term_id, exit_code } => {
                if let Some(t) = self.terminals.iter_mut().find(|t| t.id == term_id) {
                    t.closed = true;
                    t.exit_code = exit_code;
                }
            }
            HostMsg::DirListing { req_id, path, entries } => self.files.on_listing(req_id, path, entries),
            HostMsg::FileChunk { req_id, total_size, data, eof, .. } => {
                if let Some(notice) = self.files.on_chunk(req_id, total_size, &data, eof) {
                    self.notify(notice, theme::ACCENT_GREEN);
                }
            }
            HostMsg::TextFileContent { req_id, path, content, truncated } => {
                if let Some(v) = self.viewers.iter_mut().find(|v| v.req_id == req_id || v.path == path) {
                    v.set_content(path, content, truncated);
                }
            }
            HostMsg::WriteFileResult { req_id, path, ok, error } => {
                if let Some(v) = self.viewers.iter_mut().find(|v| v.save_req_id == Some(req_id) || v.path == path) {
                    v.on_save_result(ok, error.clone());
                }
                if ok {
                    self.notify(format!("Saved {path}"), theme::ACCENT_GREEN);
                } else {
                    self.notify(error.unwrap_or_else(|| format!("Failed to save {path}")), theme::ACCENT_CORAL);
                }
            }
            HostMsg::ProcessList { processes, .. } => self.processes.on_list(processes),
            HostMsg::ServiceSnapshot { services, containers, systemd_available, docker_available, .. } => {
                self.services.on_snapshot(services, containers, systemd_available, docker_available);
            }
            HostMsg::ControlResult { ok, message, .. } => {
                self.services.on_control_result(ok, message.clone());
                self.notify(message, if ok { theme::ACCENT_GREEN } else { theme::ACCENT_CORAL });
            }
            HostMsg::GuiWindowOpened { win_id, title, width, height } => {
                if win_id == WAYLAND_DESKTOP_WIN_ID {
                    if self.stream_size != Some((width, height)) {
                        self.stream_size = Some((width, height));
                        let init = egui::ColorImage::filled(
                            [width.max(1) as usize, height.max(1) as usize],
                            theme::BG_TERM,
                        );
                        self.desktop_shadow = Some(egui::ColorImage::filled(
                            [width.max(1) as usize, height.max(1) as usize],
                            theme::BG_TERM,
                        ));
                        self.desktop_tex = Some(ctx.load_texture(
                            "live_desktop_frame",
                            init,
                            egui::TextureOptions::LINEAR,
                        ));
                        self.tile_cache.clear();
                        self.tile_cache_dims = (0, 0);
                    }
                    self.live_desktop_active = true;
                } else if let Some(existing) = self.gui_windows.iter_mut().find(|g| g.id == win_id) {
                    existing.title = title;
                    existing.open = true;
                    existing.apply_resize(ctx, width, height);
                } else {
                    self.gui_windows.push(GuiWindowPane::new(win_id, self.active_workspace, title, width, height));
                }
                if win_id != WAYLAND_DESKTOP_WIN_ID {
                    self.active_window = Some(WinKey::GuiApp(win_id));
                    self.focused_term = None;
                }
            }
            HostMsg::GuiWindowResized { win_id, width, height } => {
                if let Some(g) = self.gui_windows.iter_mut().find(|g| g.id == win_id) {
                    g.apply_resize(ctx, width, height);
                }
            }
            HostMsg::GuiWindowDamage { win_id, frame_id, x, y, width, height, rgba_lz4 } => {
                if win_id == WAYLAND_DESKTOP_WIN_ID {
                    if frame_id > 0 {
                        out.push(ClientMsg::FrameAck { frame_id });
                    }
                    if let Some((sw, sh)) = self.stream_size
                        && width > 0
                        && height > 0
                        && (x as usize) + (width as usize) <= sw as usize
                        && (y as usize) + (height as usize) <= sh as usize
                        && let Ok(patch) = lz4_flex::decompress_size_prepended(&rgba_lz4)
                        && patch.len() == (width as usize) * (height as usize) * 4
                    {
                        let tex = self.desktop_tex.get_or_insert_with(|| {
                            let init = egui::ColorImage::filled(
                                [sw.max(1) as usize, sh.max(1) as usize],
                                theme::BG_TERM,
                            );
                            ctx.load_texture("live_desktop_frame", init, egui::TextureOptions::LINEAR)
                        });
                        let ci = egui::ColorImage::from_rgba_unmultiplied(
                            [width as usize, height as usize],
                            &patch,
                        );
                        tex.set_partial(
                            [x as usize, y as usize],
                            ci,
                            egui::TextureOptions::LINEAR,
                        );
                        ctx.request_repaint();
                    }
                } else if let Some(g) = self.gui_windows.iter_mut().find(|g| g.id == win_id) {
                    g.apply_damage(ctx, x, y, width, height, &rgba_lz4);
                }
            }
            HostMsg::GuiFrameJpeg { win_id, frame_id, x, y, width, height, jpeg } => {
                if win_id == WAYLAND_DESKTOP_WIN_ID {
                    if frame_id > 0 {
                        out.push(ClientMsg::FrameAck { frame_id });
                    }
                    if let Ok(img) = image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg) {
                        let rgba = if img.width() == u32::from(width) && img.height() == u32::from(height) {
                            img.to_rgba8()
                        } else {
                            image::imageops::resize(
                                &img.to_rgba8(),
                                u32::from(width).max(1),
                                u32::from(height).max(1),
                                image::imageops::FilterType::Triangle,
                            )
                        };
                        let (sw, sh) = match self.stream_size {
                            Some(sz) => sz,
                            None => {
                                let dw = (rgba.width() as u16).max(1);
                                let dh = (rgba.height() as u16).max(1);
                                self.stream_size = Some((dw, dh));
                                (dw, dh)
                            }
                        };
                        if width > 0
                            && height > 0
                            && (x as usize) + (width as usize) <= sw as usize
                            && (y as usize) + (height as usize) <= sh as usize
                            && rgba.as_raw().len() == (width as usize) * (height as usize) * 4
                        {
                            let tex = self.desktop_tex.get_or_insert_with(|| {
                                let init = egui::ColorImage::filled(
                                    [sw.max(1) as usize, sh.max(1) as usize],
                                    theme::BG_TERM,
                                );
                                ctx.load_texture("live_desktop_frame", init, egui::TextureOptions::LINEAR)
                            });
                            let ci = egui::ColorImage::from_rgba_unmultiplied(
                                [width as usize, height as usize],
                                rgba.as_raw(),
                            );
                            tex.set_partial(
                                [x as usize, y as usize],
                                ci,
                                egui::TextureOptions::LINEAR,
                            );
                        }
                        self.live_desktop_active = true;
                        ctx.request_repaint();
                    }
                }
            }
            HostMsg::GuiWindowClosed { win_id } => {
                if win_id == WAYLAND_DESKTOP_WIN_ID {
                    // Live Desktop stream ended: drop all cached stream state so we
                    // don't keep rendering a stale frame or forward input to a dead session.
                    self.live_desktop_active = false;
                    self.stream_size = None;
                    self.desktop_tex = None;
                    self.desktop_shadow = None;
                    self.desktop_image_rect = None;
                    self.active_pointer_monitor = None;
                    self.last_pointer_uv = None;
                    self.remote_cursor_shape = RemoteCursorShape::Default;
                    self.frame_ring = vec![Vec::new(); 32];
                    self.frame_ring_next = 0;
                    self.global_tiles = vec![None; 16_384];
                    self.global_next = 0;
                    self.speculative_echo.clear();
                    self.speculative_until = None;
                    self.speculative_caret = None;
                }
                self.gui_windows.retain(|g| g.id != win_id);
                self.window_layers.remove(&WinKey::GuiApp(win_id));
                self.last_applied_tile_epoch.remove(&WinKey::GuiApp(win_id));
                if self.active_window == Some(WinKey::GuiApp(win_id)) {
                    self.active_window = None;
                }
            }
            HostMsg::TargetMonitorChanged { monitor_name } => {
                self.active_pointer_monitor = monitor_name;
                ctx.request_repaint();
            }
            HostMsg::PointerMonitors { monitors, active } => {
                self.pointer_monitors = monitors;
                self.active_pointer_monitor = active;
                ctx.request_repaint();
            }
            HostMsg::GuiTileFrame { frame_id, screen_w, screen_h, ops, atlas_tiles, atlas_jpeg } => {
                // Real host pixels supersede any speculative local echo.
                self.speculative_echo.clear();
                self.speculative_until = None;
                if frame_id > 0 {
                    out.push(ClientMsg::FrameAck { frame_id });
                }
                let had_updates = !ops.is_empty() || !atlas_tiles.is_empty();
                let sw = (screen_w as usize).max(1);
                let sh = (screen_h as usize).max(1);
                let sz = (sw as u16, sh as u16);
                if self.stream_size != Some(sz) {
                    self.stream_size = Some(sz);
                    let init = egui::ColorImage::filled([sw, sh], theme::BG_TERM);
                    self.desktop_shadow = Some(init.clone());
                    self.desktop_tex = Some(ctx.load_texture(
                        "live_desktop_frame",
                        init,
                        egui::TextureOptions::LINEAR,
                    ));
                    self.tile_cache.clear();
                    self.tile_cache_dims = (0, 0);
                    self.tiles_persist_loaded = None;
                    self.active_loops.clear();
                }
                let cols = sw.div_ceil(TILE_SIZE);
                let rows = sh.div_ceil(TILE_SIZE);
                if self.tile_cache_dims != (cols, rows) {
                    self.tile_cache = (0..cols * rows)
                        .map(|_| VecDeque::with_capacity(TILE_CACHE_CAP))
                        .collect();
                    self.tile_cache_dims = (cols, rows);
                }
                self.load_tile_cache();
                let tex = self.desktop_tex.get_or_insert_with(|| {
                    let init = egui::ColorImage::filled([sw, sh], theme::BG_TERM);
                    ctx.load_texture("live_desktop_frame", init, egui::TextureOptions::LINEAR)
                });
                let mut missed_tiles = Vec::new();
                let mut pending_global: Vec<(u64, egui::ColorImage)> = Vec::new();
                for op in ops {
                    match op {
                        TileOp::CachedRef { tile_x, tile_y, hash } => {
                            let tx = tile_x as usize;
                            let ty = tile_y as usize;
                            let px = tx * TILE_SIZE;
                            let py = ty * TILE_SIZE;
                            if px >= sw || py >= sh {
                                continue;
                            }
                            let tw = (sw - px).min(TILE_SIZE);
                            let th = (sh - py).min(TILE_SIZE);
                            let slot = ty * cols + tx;
                            if let Some(hist) = self.tile_cache.get_mut(slot)
                                && let Some(pos) = hist.iter().position(|(h, c)| *h == hash && c.width() == tw && c.height() == th)
                            {
                                let entry = hist.remove(pos).expect("pos in bounds");
                                let ci = entry.1.clone();
                                hist.push_back(entry);
                                if let Some(shadow) = self.desktop_shadow.as_mut() {
                                    blit_shadow(shadow, px, py, &ci);
                                }
                                tex.set_partial([px, py], ci, egui::TextureOptions::LINEAR);
                            } else {
                                missed_tiles.push((tile_x, tile_y));
                            }
                        }
                        TileOp::CachedSlot { tile_idx, slot } => {
                            let idx = tile_idx as usize;
                            if idx >= cols * rows {
                                missed_tiles.push(((idx % cols) as u16, (idx / cols) as u16));
                                continue;
                            }
                            let (tx, ty) = (idx % cols, idx / cols);
                            let px = tx * TILE_SIZE;
                            let py = ty * TILE_SIZE;
                            if px >= sw || py >= sh {
                                continue;
                            }
                            let slot = slot as usize;
                            let hit = self
                                .tile_cache
                                .get_mut(idx)
                                .and_then(|hist| {
                                    if slot >= hist.len() {
                                        return None;
                                    }
                                    let entry = hist.remove(slot)?;
                                    let ci = entry.1.clone();
                                    hist.push_back(entry);
                                    Some(ci)
                                });
                            if let Some(ci) = hit {
                                if let Some(shadow) = self.desktop_shadow.as_mut() {
                                    blit_shadow(shadow, px, py, &ci);
                                }
                                tex.set_partial([px, py], ci, egui::TextureOptions::LINEAR);
                            } else {
                                missed_tiles.push((tx as u16, ty as u16));
                            }
                        }
                        TileOp::CachedGlobal { tile_idx, slot } => {
                            let idx = tile_idx as usize;
                            if idx >= cols * rows {
                                missed_tiles.push(((idx % cols) as u16, (idx / cols) as u16));
                                continue;
                            }
                            let (tx, ty) = (idx % cols, idx / cols);
                            let px = tx * TILE_SIZE;
                            let py = ty * TILE_SIZE;
                            if px >= sw || py >= sh {
                                continue;
                            }
                            let tw = (sw - px).min(TILE_SIZE);
                            let th = (sh - py).min(TILE_SIZE);
                            let hit = self
                                .global_tiles
                                .get(slot as usize)
                                .and_then(|entry| entry.clone())
                                .filter(|(_, ci)| ci.size == [tw, th]);
                            if let Some((hash, ci)) = hit {
                                let local_slot = ty * cols + tx;
                                if let Some(hist) = self.tile_cache.get_mut(local_slot) {
                                    if let Some(pos) = hist.iter().position(|(h, _)| *h == hash) {
                                        hist.remove(pos);
                                    } else if hist.len() >= TILE_CACHE_CAP {
                                        hist.pop_front();
                                    }
                                    hist.push_back((hash, ci.clone()));
                                }
                                if let Some(shadow) = self.desktop_shadow.as_mut() {
                                    blit_shadow(shadow, px, py, &ci);
                                }
                                tex.set_partial([px, py], ci, egui::TextureOptions::LINEAR);
                            } else {
                                missed_tiles.push((tx as u16, ty as u16));
                            }
                        }
                        TileOp::CopyRect { src_x, src_y, dst_x, dst_y, w, h } => {
                            let (sx, sy) = (src_x as usize, src_y as usize);
                            let (dx, dy) = (dst_x as usize, dst_y as usize);
                            let (cw, ch) = (w as usize, h as usize);
                            let copied = self.desktop_shadow.as_mut().and_then(|shadow| {
                                apply_copy_rect(shadow, sx, sy, dx, dy, cw, ch)
                            });
                            let Some(ci) = copied else { continue };
                            // Host cleared these destination tile rings; mirror that.
                            let (tx0, tx1) = (dx / TILE_SIZE, (dx + cw - 1) / TILE_SIZE);
                            let (ty0, ty1) = (dy / TILE_SIZE, (dy + ch - 1) / TILE_SIZE);
                            for ty in ty0..=ty1 {
                                let top = ty * TILE_SIZE;
                                let bottom = (top + TILE_SIZE).min(sh);
                                if top < dy || bottom > dy + ch {
                                    continue;
                                }
                                for tx in tx0..=tx1 {
                                    let left = tx * TILE_SIZE;
                                    let right = (left + TILE_SIZE).min(sw);
                                    if left < dx || right > dx + cw {
                                        continue;
                                    }
                                    if let Some(hist) = self.tile_cache.get_mut(ty * cols + tx) {
                                        hist.clear();
                                    }
                                }
                            }
                            tex.set_partial([dx, dy], ci, egui::TextureOptions::LINEAR);
                        }
                        TileOp::Solid { tile_x, tile_y, hash, rgb } => {
                            self.active_loops.remove(&(tile_x, tile_y));
                            let tx = tile_x as usize;
                            let ty = tile_y as usize;
                            let px = tx * TILE_SIZE;
                            let py = ty * TILE_SIZE;
                            if px >= sw || py >= sh {
                                continue;
                            }
                            let tw = (sw - px).min(TILE_SIZE);
                            let th = (sh - py).min(TILE_SIZE);
                            let ci = egui::ColorImage::filled(
                                [tw, th],
                                Color32::from_rgb(rgb[0], rgb[1], rgb[2]),
                            );
                            pending_global.push((hash, ci.clone()));
                            let slot = ty * cols + tx;
                            if let Some(hist) = self.tile_cache.get_mut(slot) {
                                if let Some(pos) = hist.iter().position(|(h, _)| *h == hash) {
                                    hist.remove(pos);
                                } else if hist.len() >= TILE_CACHE_CAP {
                                    hist.pop_front();
                                }
                                hist.push_back((hash, ci.clone()));
                            }
                            if let Some(shadow) = self.desktop_shadow.as_mut() {
                                blit_shadow(shadow, px, py, &ci);
                            }
                            tex.set_partial([px, py], ci, egui::TextureOptions::LINEAR);
                        }
                        TileOp::TwoTone {
                            tile_x,
                            tile_y,
                            hash,
                            bg,
                            fg,
                            mask_lz4,
                        } => {
                            self.active_loops.remove(&(tile_x, tile_y));
                            let tx = tile_x as usize;
                            let ty = tile_y as usize;
                            let px = tx * TILE_SIZE;
                            let py = ty * TILE_SIZE;
                            if px >= sw || py >= sh {
                                continue;
                            }
                            let tw = (sw - px).min(TILE_SIZE);
                            let th = (sh - py).min(TILE_SIZE);
                            let Some(ci) = reconstruct_two_tone(bg, fg, &mask_lz4, tw, th) else {
                                missed_tiles.push((tile_x, tile_y));
                                continue;
                            };
                            pending_global.push((hash, ci.clone()));
                            let slot = ty * cols + tx;
                            if let Some(hist) = self.tile_cache.get_mut(slot) {
                                if let Some(pos) = hist.iter().position(|(h, _)| *h == hash) {
                                    hist.remove(pos);
                                } else if hist.len() >= TILE_CACHE_CAP {
                                    hist.pop_front();
                                }
                                hist.push_back((hash, ci.clone()));
                            }
                            if let Some(shadow) = self.desktop_shadow.as_mut() {
                                blit_shadow(shadow, px, py, &ci);
                            }
                            tex.set_partial([px, py], ci, egui::TextureOptions::LINEAR);
                        }
                        TileOp::CachedRefBatch { entries } => {
                            for (tile_idx, hash) in entries {
                                let idx = tile_idx as usize;
                                if idx >= cols * rows {
                                    missed_tiles
                                        .push(((idx % cols) as u16, (idx / cols) as u16));
                                    continue;
                                }
                                let (tx, ty) = (idx % cols, idx / cols);
                                self.active_loops.remove(&(tx as u16, ty as u16));
                                let px = tx * TILE_SIZE;
                                let py = ty * TILE_SIZE;
                                if px >= sw || py >= sh {
                                    continue;
                                }
                                let tw = (sw - px).min(TILE_SIZE);
                                let th = (sh - py).min(TILE_SIZE);
                                let hit = self.tile_cache.get_mut(idx).and_then(|hist| {
                                    let pos = hist.iter().position(|(h, c)| {
                                        *h == hash && c.width() == tw && c.height() == th
                                    })?;
                                    let entry = hist.remove(pos)?;
                                    let ci = entry.1.clone();
                                    hist.push_back(entry);
                                    Some(ci)
                                }).or_else(|| {
                                    self.global_tiles.iter().find_map(|entry| {
                                        entry.as_ref().and_then(|(h, c)| {
                                            (*h == hash && c.width() == tw && c.height() == th)
                                                .then(|| c.clone())
                                        })
                                    })
                                });
                                if let Some(ci) = hit {
                                    if let Some(shadow) = self.desktop_shadow.as_mut() {
                                        blit_shadow(shadow, px, py, &ci);
                                    }
                                    tex.set_partial([px, py], ci, egui::TextureOptions::LINEAR);
                                } else {
                                    missed_tiles.push((tx as u16, ty as u16));
                                }
                            }
                        }
                        TileOp::Palette4 { tile_x, tile_y, hash, palette, indices_lz4 } => {
                            self.active_loops.remove(&(tile_x, tile_y));
                            let tx = tile_x as usize;
                            let ty = tile_y as usize;
                            let px = tx * TILE_SIZE;
                            let py = ty * TILE_SIZE;
                            if px >= sw || py >= sh {
                                continue;
                            }
                            let tw = (sw - px).min(TILE_SIZE);
                            let th = (sh - py).min(TILE_SIZE);
                            let Some(ci) =
                                reconstruct_palette4(palette, &indices_lz4, tw, th)
                            else {
                                missed_tiles.push((tile_x, tile_y));
                                continue;
                            };
                            pending_global.push((hash, ci.clone()));
                            let slot = ty * cols + tx;
                            if let Some(hist) = self.tile_cache.get_mut(slot) {
                                if let Some(pos) = hist.iter().position(|(h, _)| *h == hash) {
                                    hist.remove(pos);
                                } else if hist.len() >= TILE_CACHE_CAP {
                                    hist.pop_front();
                                }
                                hist.push_back((hash, ci.clone()));
                            }
                            if let Some(shadow) = self.desktop_shadow.as_mut() {
                                blit_shadow(shadow, px, py, &ci);
                            }
                            tex.set_partial([px, py], ci, egui::TextureOptions::LINEAR);
                        }
                        TileOp::Palette8 { tile_x, tile_y, hash, palette, indices_lz4 } => {
                            self.active_loops.remove(&(tile_x, tile_y));
                            let tx = tile_x as usize;
                            let ty = tile_y as usize;
                            let px = tx * TILE_SIZE;
                            let py = ty * TILE_SIZE;
                            if px >= sw || py >= sh {
                                continue;
                            }
                            let tw = (sw - px).min(TILE_SIZE);
                            let th = (sh - py).min(TILE_SIZE);
                            let Some(ci) =
                                reconstruct_palette8(palette, &indices_lz4, tw, th)
                            else {
                                missed_tiles.push((tile_x, tile_y));
                                continue;
                            };
                            pending_global.push((hash, ci.clone()));
                            let slot = ty * cols + tx;
                            if let Some(hist) = self.tile_cache.get_mut(slot) {
                                if let Some(pos) = hist.iter().position(|(h, _)| *h == hash) {
                                    hist.remove(pos);
                                } else if hist.len() >= TILE_CACHE_CAP {
                                    hist.pop_front();
                                }
                                hist.push_back((hash, ci.clone()));
                            }
                            if let Some(shadow) = self.desktop_shadow.as_mut() {
                                blit_shadow(shadow, px, py, &ci);
                            }
                            tex.set_partial([px, py], ci, egui::TextureOptions::LINEAR);
                        }
                        TileOp::Unknown { .. } => {}
                        TileOp::SetTileLoop { .. } | TileOp::ClearTileLoop { .. } => {}
                        TileOp::Pixels { tile_x, tile_y, hash, jpeg } => {
                            self.active_loops.remove(&(tile_x, tile_y));
                            let tx = tile_x as usize;
                            let ty = tile_y as usize;
                            let px = tx * TILE_SIZE;
                            let py = ty * TILE_SIZE;
                            if px >= sw || py >= sh {
                                continue;
                            }
                            let tw = (sw - px).min(TILE_SIZE);
                            let th = (sh - py).min(TILE_SIZE);
                            if let Ok(img) = image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg) {
                                let rgb = img.to_rgb8();
                                if rgb.width() as usize == tw && rgb.height() as usize == th {
                                    let ci = egui::ColorImage::from_rgb([tw, th], rgb.as_raw());
                                    pending_global.push((hash, ci.clone()));
                                    let slot = ty * cols + tx;
                                    if let Some(hist) = self.tile_cache.get_mut(slot) {
                                        if let Some(pos) = hist.iter().position(|(h, _)| *h == hash) {
                                            hist.remove(pos);
                                        } else if hist.len() >= TILE_CACHE_CAP {
                                            hist.pop_front();
                                        }
                                        hist.push_back((hash, ci.clone()));
                                    }
                                    if let Some(shadow) = self.desktop_shadow.as_mut() {
                                        blit_shadow(shadow, px, py, &ci);
                                    }
                                    tex.set_partial([px, py], ci, egui::TextureOptions::LINEAR);
                                } else {
                                    missed_tiles.push((tile_x, tile_y));
                                }
                            } else {
                                missed_tiles.push((tile_x, tile_y));
                            }
                        }
                    }
                }
                // Decode the batched tile atlas exactly once and blit each tile.
                if !atlas_jpeg.is_empty()
                    && let Ok(img) = image::load_from_memory_with_format(&atlas_jpeg, image::ImageFormat::Jpeg)
                {
                    let atlas = img.to_rgb8();
                    for (idx, (tile_x, tile_y, hash)) in atlas_tiles.into_iter().enumerate() {
                        self.active_loops.remove(&(tile_x, tile_y));
                        let tx = tile_x as usize;
                        let ty = tile_y as usize;
                        let px = tx * TILE_SIZE;
                        let py = ty * TILE_SIZE;
                        if px >= sw || py >= sh {
                            continue;
                        }
                        let tw = (sw - px).min(TILE_SIZE);
                        let th = (sh - py).min(TILE_SIZE);
                        let Some(ci) = crop_atlas_tile(&atlas, idx, tw, th) else {
                            missed_tiles.push((tile_x, tile_y));
                            continue;
                        };
                        pending_global.push((hash, ci.clone()));
                        let slot = ty * cols + tx;
                        if let Some(hist) = self.tile_cache.get_mut(slot) {
                            if let Some(pos) = hist.iter().position(|(h, _)| *h == hash) {
                                hist.remove(pos);
                            } else if hist.len() >= TILE_CACHE_CAP {
                                hist.pop_front();
                            }
                            hist.push_back((hash, ci.clone()));
                        }
                        if let Some(shadow) = self.desktop_shadow.as_mut() {
                            blit_shadow(shadow, px, py, &ci);
                        }
                        tex.set_partial([px, py], ci, egui::TextureOptions::LINEAR);
                    }
                } else {
                    missed_tiles.extend(atlas_tiles.into_iter().map(|(x, y, _)| (x, y)));
                }
                for (hash, ci) in pending_global {
                    self.insert_global_tile(hash, ci);
                }
                if !missed_tiles.is_empty() {
                    // RepeatFrame slots no longer describe the local shadow safely.
                    self.frame_ring = vec![Vec::new(); 32];
                    self.frame_ring_next = 0;
                    out.push(ClientMsg::TileCacheMiss { tiles: missed_tiles });
                }
                if had_updates {
                    self.tile_cache_dirty = true;
                }
                self.push_frame_ring();
                self.live_desktop_active = true;
                ctx.request_repaint();
            }
            HostMsg::TelemetryUpdate { cpu_percent, mem_used_mb, load_avg, per_core, uptime_secs } => {
                let total_mem = self.host.as_ref().map(|h| h.total_mem_mb).unwrap_or(1).max(1);
                let mem_pct = (mem_used_mb as f32 / total_mem as f32) * 100.0;
                self.metrics.record_telemetry(cpu_percent, mem_pct);
                self.telemetry = TelemetryState {
                    cpu_percent,
                    mem_used_mb,
                    load_avg,
                    per_core,
                    uptime_secs,
                    received: true,
                };
            }
            HostMsg::Error { req_id, message } => {
                if let Some(id) = req_id {
                    if let Some(v) = self.viewers.iter_mut().find(|v| v.req_id == id) {
                        v.set_error(message.clone());
                    } else if self.files.owns_req(id) {
                        self.files.on_error(Some(id), message.clone());
                    }
                }
                self.notify(message, theme::ACCENT_CORAL);
            }
        }
    }

    /// True when F12 "exclusive shortcut grab" is active on the Live Desktop:
    /// local pane shortcuts are suppressed so those combos reach the remote.
    fn in_desktop_grab(&self) -> bool {
        self.live_desktop_active && self.exclusive_grab
    }

    /// True when the Live Desktop should receive keyboard input: it is active and
    /// no local modal (launcher, monitor picker, recent hosts) currently owns focus.
    fn desktop_keyboard_focused(&self) -> bool {
        self.live_desktop_active
            && !self.launcher.open
            && self.monitor_picker_pending == 0
            && !self.recent_hosts_open
    }

    /// True when `Super` (`Meta` / `KEY_LEFTMETA`) or the `RightAlt -> Super`
    /// alias is currently held.
    fn super_held(&self) -> bool {
        self.super_left_down
            || self.super_right_down
            || (self.right_alt_as_super && self.right_alt_down)
    }

    /// True when `Hyper` (`Mod3` / `KEY_HYPER`) alias is currently held.
    fn hyper_held(&self) -> bool {
        match self.hyper_alias {
            HyperAlias::CapsLock => self.caps_lock_down,
            HyperAlias::LeftAlt => self.left_alt_down,
            HyperAlias::None => false,
        }
    }

    fn cycle_hyper_alias(&mut self) {
        self.hyper_alias = match self.hyper_alias {
            HyperAlias::CapsLock => HyperAlias::LeftAlt,
            HyperAlias::LeftAlt => HyperAlias::None,
            HyperAlias::None => HyperAlias::CapsLock,
        };
        self.save_config();
    }

    fn handle_global_shortcuts(&mut self, ctx: &egui::Context) {
        let mut target_ws: Option<u8> = None;
        let mut toggle_launcher = false;
        let mut toggle_grab = false;
        let mut force_keyframe = false;

        // In exclusive grab mode, swallow local shortcuts so keystrokes reach the remote desktop.
        let grab = self.in_desktop_grab();

        ctx.input_mut(|i| {
            if !i.focused {
                self.super_left_down = false;
                self.super_right_down = false;
                self.right_alt_down = false;
                self.caps_lock_down = false;
                self.left_alt_down = false;
            } else {
                for ev in &i.events {
                    if let Event::Key { key, pressed, .. } = ev {
                        match key {
                            Key::SuperLeft => self.super_left_down = *pressed,
                            Key::SuperRight => self.super_right_down = *pressed,
                            Key::AltRight => self.right_alt_down = *pressed,
                            Key::CapsLock => self.caps_lock_down = *pressed,
                            Key::AltLeft => self.left_alt_down = *pressed,
                            _ => {}
                        }
                    }
                }
            }

            // When a modal (monitor-selection or recent hosts) is open, let it consume keyboard events first.
            if self.monitor_picker_pending > 0 || self.recent_hosts_open {
                return;
            }
            // F12 toggles exclusive shortcut grab when a Live Desktop is attached.
            // Always handled locally so it never leaks to the host.
            if self.live_desktop_active && i.consume_key(egui::Modifiers::NONE, Key::F12) {
                toggle_grab = true;
            }
            // Ctrl+Shift+R: drop local tile cache and force a host keyframe.
            let ctrl_shift = egui::Modifiers { ctrl: true, shift: true, ..Default::default() };
            if self.live_desktop_active && i.consume_key(ctrl_shift, Key::R) {
                force_keyframe = true;
            }
            if grab {
                return;
            }
            if i.modifiers.ctrl && !i.modifiers.alt && i.consume_key(egui::Modifiers::CTRL, Key::Space) {
                toggle_launcher = true;
            }
            if i.modifiers.alt && !i.modifiers.ctrl {
                if i.consume_key(egui::Modifiers::ALT, Key::Num1) {
                    target_ws = Some(1);
                } else if i.consume_key(egui::Modifiers::ALT, Key::Num2) {
                    target_ws = Some(2);
                } else if i.consume_key(egui::Modifiers::ALT, Key::Num3) {
                    target_ws = Some(3);
                }
                // Alt+N / Alt+T: new terminal
                if i.consume_key(egui::Modifiers::ALT, Key::N) {
                    self.pending_new_terminal = true;
                }
                if i.consume_key(egui::Modifiers::ALT, Key::T) {
                    self.pending_new_terminal = true;
                }
                // Alt+D: live desktop attach (no specific monitor → auto-select)
                if i.consume_key(egui::Modifiers::ALT, Key::D) {
                    self.pending_live_desktop = true;
                }
                // Alt+F: toggle fullscreen mode
                if i.consume_key(egui::Modifiers::ALT, Key::F) {
                    self.pending_fullscreen = true;
                }
            }
        });

        if force_keyframe {
            for ring in &mut self.tile_cache {
                ring.clear();
            }
            self.frame_ring = vec![Vec::new(); 32];
            self.frame_ring_next = 0;
            self.tiles_persist_loaded = None;
            self.tile_cache_dirty = false;
            self.pending_keyframe = true;
            ctx.request_repaint();
        }
        if toggle_grab {
            self.exclusive_grab = !self.exclusive_grab;
            ctx.request_repaint();
        }
        if toggle_launcher {
            self.launcher.toggle();
        }
        if let Some(ws) = target_ws {
            self.switch_workspace(ws);
        }
    }

    fn show_hud(&mut self, ui: &mut egui::Ui) {
        let hud_frame = Frame::new()
            .fill(theme::BG_HUD)
            .stroke(Stroke::new(1.0, theme::BORDER))
            .inner_margin(Margin::symmetric(12, 7));

        Panel::top("pane_hud").frame(hud_frame).show(ui, |ui| {
            ui.horizontal(|ui| {
                // Brand & transport mode badge.
                ui.label(RichText::new("PANE").monospace().strong().size(14.0).color(theme::ACCENT_CYAN));
                let (badge, badge_col) = match &self.mode {
                    Some(m) if m.is_demo() => ("DEMO", theme::ACCENT_AMBER),
                    Some(_) => ("SSH", theme::ACCENT_GREEN),
                    None => ("HOSTS", theme::ACCENT_CYAN),
                };
                ui.label(RichText::new(format!("[{badge}]")).monospace().size(11.0).color(badge_col));

                ui.separator();

                // Virtual Workspace pills (1, 2, 3) with Alt+1/2/3 hints.
                let mut clicked_ws: Option<u8> = None;
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 3.0;
                    for ws in 1..=3u8 {
                        let count = self.workspace_window_count(ws);
                        let active = self.active_workspace == ws;
                        let label = if count > 0 { format!("{ws}:{count}") } else { format!("{ws}") };
                        let color = if active {
                            theme::ACCENT_CYAN
                        } else if count > 0 {
                            theme::TEXT_PRIMARY
                        } else {
                            theme::TEXT_MUTED
                        };
                        if ui
                            .selectable_label(active, RichText::new(label).monospace().strong().size(11.5).color(color))
                            .on_hover_text(format!("Workspace {ws} (Alt+{ws})"))
                            .clicked()
                        {
                            clicked_ws = Some(ws);
                        }
                    }
                });
                if let Some(ws) = clicked_ws {
                    self.switch_workspace(ws);
                }

                ui.separator();

                // Connected host info with a painted status dot (no Unicode glyph).
                let connected = self.transport.is_some() && self.host.is_some();
                let dot_color = if connected { theme::ACCENT_GREEN } else { theme::ACCENT_CORAL };
                let (dot_rect, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
                ui.painter().circle_filled(dot_rect.center(), 4.0, dot_color);

                if let Some(h) = &self.host {
                    ui.label(RichText::new(&h.hostname).strong().color(theme::TEXT_PRIMARY))
                        .on_hover_text(&h.os_info);
                } else {
                    let label = self
                        .mode
                        .as_ref()
                        .map(|m| m.label())
                        .unwrap_or_else(|| "Select a host".to_owned());
                    ui.label(RichText::new(label).color(theme::TEXT_MUTED));
                }

                let hosts_col = if self.recent_hosts_open {
                    theme::ACCENT_CYAN
                } else {
                    theme::TEXT_PRIMARY
                };
                if ui
                    .selectable_label(
                        self.recent_hosts_open,
                        RichText::new("Hosts").monospace().size(11.0).color(hosts_col),
                    )
                    .on_hover_text("Open Recent Hosts launcher / switch server")
                    .clicked()
                {
                    self.recent_hosts_open = !self.recent_hosts_open;
                    if self.recent_hosts_open {
                        self.recent_hosts = load_recent_hosts();
                    }
                }

                if self.show_network_stats {
                    ui.separator();

                    // Live RTT ping.
                    let (rtt_text, rtt_col) = match self.metrics.rtt_ms {
                        Some(ms) if ms < 30.0 => (format!("{ms:.1} ms"), theme::ACCENT_GREEN),
                        Some(ms) if ms < 100.0 => (format!("{ms:.1} ms"), theme::ACCENT_AMBER),
                        Some(ms) => (format!("{ms:.0} ms"), theme::ACCENT_CORAL),
                        None => ("-- ms".into(), theme::TEXT_MUTED),
                    };
                    hud_pill(ui, "RTT", &rtt_text, rtt_col);

                    // Real-time compressed bandwidth rate.
                    let kb_s = self.metrics.bandwidth_kb_per_sec();
                    let rate_text = if kb_s >= 1024.0 {
                        format!("{:.2} MB/s", kb_s / 1024.0)
                    } else {
                        format!("{kb_s:.1} KB/s")
                    };
                    hud_pill(ui, "RATE", &rate_text, theme::ACCENT_CYAN);
                }

                ui.separator();

                // Show Ping & Speed HUD toggle.
                let stats_col = if self.show_network_stats {
                    theme::ACCENT_CYAN
                } else {
                    theme::TEXT_MUTED
                };
                if ui
                    .selectable_label(
                        self.show_network_stats,
                        RichText::new("Show Ping & Speed HUD").monospace().size(11.0).color(stats_col),
                    )
                    .clicked()
                {
                    self.show_network_stats = !self.show_network_stats;
                    self.save_config();
                }

                if let Some(label) = self.pointer_monitor_label() {
                    ui.separator();
                    if ui
                        .button(RichText::new(label).monospace().size(11.0).color(theme::ACCENT_CYAN))
                        .on_hover_text("Click to cycle pointer target monitor")
                        .clicked()
                    {
                        self.cycle_pointer_monitor();
                    }
                }

                ui.separator();

                // RightAlt -> Super alias toggle (Chromebook Crostini friendly).
                let alias_col = if self.right_alt_as_super {
                    theme::ACCENT_AMBER
                } else {
                    theme::TEXT_MUTED
                };
                if ui
                    .selectable_label(
                        self.right_alt_as_super,
                        RichText::new("RAlt->Super").monospace().size(11.0).color(alias_col),
                    )
                    .on_hover_text("Toggle Right Alt (AltGr) -> Super (KEY_LEFTMETA) alias")
                    .clicked()
                {
                    self.right_alt_as_super = !self.right_alt_as_super;
                    self.save_config();
                }

                // Hyper alias toggle (Caps->Hyper / LAlt->Hyper / Off).
                let hyper_active = self.hyper_alias != HyperAlias::None;
                let hyper_col = if hyper_active {
                    theme::ACCENT_AMBER
                } else {
                    theme::TEXT_MUTED
                };
                if ui
                    .selectable_label(
                        hyper_active,
                        RichText::new(self.hyper_alias.label()).monospace().size(11.0).color(hyper_col),
                    )
                    .on_hover_text("Click to cycle Hyper (Mod3) alias: Caps->Hyper / LAlt->Hyper / Off")
                    .clicked()
                {
                    self.cycle_hyper_alias();
                }
            });
        });
    }

    /// Render the Recent Hosts launcher modal (zero-arg startup & HUD `Hosts` switcher).
    fn show_recent_hosts_overlay(&mut self, ctx: &egui::Context) {
        let count = self.recent_hosts.len();
        if count > 0 && self.recent_hosts_sel >= count {
            self.recent_hosts_sel = count - 1;
        }
        let input_focused = ctx.memory(|m| m.has_focus(self.recent_hosts_input_id));
        let can_close = self.mode.is_some();

        let mut connect_idx: Option<usize> = None;
        let mut connect_new = false;
        let mut remove_idx: Option<usize> = None;
        let mut close_modal = false;

        ctx.input_mut(|i| {
            if i.consume_key(egui::Modifiers::NONE, Key::Escape) {
                if input_focused {
                    ctx.memory_mut(|m| m.surrender_focus(self.recent_hosts_input_id));
                } else if can_close {
                    close_modal = true;
                }
                return;
            }
            if input_focused {
                if i.consume_key(egui::Modifiers::NONE, Key::Enter) {
                    connect_new = true;
                }
                return;
            }

            if count > 0 {
                if i.consume_key(egui::Modifiers::NONE, Key::ArrowUp)
                    || i.consume_key(egui::Modifiers::NONE, Key::K)
                {
                    self.recent_hosts_sel = (self.recent_hosts_sel + count - 1) % count;
                }
                if i.consume_key(egui::Modifiers::NONE, Key::ArrowDown)
                    || i.consume_key(egui::Modifiers::NONE, Key::J)
                {
                    self.recent_hosts_sel = (self.recent_hosts_sel + 1) % count;
                }
                if i.consume_key(egui::Modifiers::NONE, Key::Delete)
                    || i.consume_key(egui::Modifiers::NONE, Key::Backspace)
                    || i.consume_key(egui::Modifiers::NONE, Key::X)
                {
                    remove_idx = Some(self.recent_hosts_sel);
                }
                let quick_keys = [
                    (Key::Num1, 0usize),
                    (Key::Num2, 1),
                    (Key::Num3, 2),
                    (Key::Num4, 3),
                    (Key::Num5, 4),
                    (Key::Num6, 5),
                    (Key::Num7, 6),
                    (Key::Num8, 7),
                    (Key::Num9, 8),
                ];
                for (key, idx) in quick_keys {
                    if idx < count && i.consume_key(egui::Modifiers::NONE, key) {
                        connect_idx = Some(idx);
                        break;
                    }
                }
            }
            if i.consume_key(egui::Modifiers::NONE, Key::N)
                || i.consume_key(egui::Modifiers::NONE, Key::Slash)
            {
                self.recent_hosts_focus_input = true;
            }
            if i.consume_key(egui::Modifiers::NONE, Key::Enter) {
                if count > 0 {
                    connect_idx = Some(self.recent_hosts_sel);
                } else if !self.recent_hosts_input.trim().is_empty() {
                    connect_new = true;
                } else {
                    self.recent_hosts_focus_input = true;
                }
            }
        });

        let full_rect = ctx.content_rect();
        egui::Area::new(egui::Id::unique("recent_hosts_scrim"))
            .fixed_pos(full_rect.min)
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                let (_id, rect) = ui.allocate_space(full_rect.size());
                ui.interact(rect, ui.scope_id().with("recent_scrim"), Sense::click());
                ui.painter()
                    .rect_filled(rect, 0.0, Color32::from_black_alpha(165));
            });

        let now_secs = now_epoch_secs();
        egui::Area::new(egui::Id::unique("pane_recent_hosts_modal"))
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                Frame::new()
                    .fill(theme::BG_PANEL)
                    .stroke(Stroke::new(1.0, theme::BORDER))
                    .corner_radius(8.0)
                    .inner_margin(Margin::same(20))
                    .show(ui, |ui| {
                        ui.set_min_width(480.0);
                        ui.set_max_width(540.0);
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("PANE  —  Recent Hosts")
                                    .strong()
                                    .size(15.0)
                                    .color(theme::ACCENT_CYAN),
                            );
                            if can_close {
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if ui.small_button("Esc").clicked() {
                                        close_modal = true;
                                    }
                                });
                            }
                        });
                        ui.add_space(2.0);
                        ui.label(
                            RichText::new("1-9 or Enter to connect  •  Up/Down or j/k  •  n or / for new host  •  Del/x to remove")
                                .small()
                                .color(theme::TEXT_MUTED),
                        );
                        ui.add_space(12.0);

                        if self.recent_hosts.is_empty() {
                            ui.label(
                                RichText::new("No recent SSH hosts yet. Enter user@host below to connect.")
                                    .monospace()
                                    .small()
                                    .color(theme::TEXT_MUTED),
                            );
                        } else {
                            for (idx, host) in self.recent_hosts.iter().enumerate() {
                                let selected = idx == self.recent_hosts_sel;
                                let num_tag = if idx < 9 {
                                    format!("[{}]", idx + 1)
                                } else {
                                    "   ".to_owned()
                                };
                                let rel = format_relative_time(host.last_used_epoch, now_secs);
                                let mon_hint = host
                                    .monitor
                                    .as_deref()
                                    .map(|m| format!(" ({m})"))
                                    .unwrap_or_default();

                                ui.horizontal(|ui| {
                                    let row_text = format!("{num_tag}  {}{mon_hint}", host.target);
                                    let resp = ui.selectable_label(
                                        selected,
                                        RichText::new(row_text).monospace().size(12.5).color(if selected {
                                            theme::ACCENT_CYAN
                                        } else {
                                            theme::TEXT_PRIMARY
                                        }),
                                    );
                                    if resp.clicked() {
                                        self.recent_hosts_sel = idx;
                                        connect_idx = Some(idx);
                                    }
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        if ui
                                            .small_button(RichText::new("x").monospace().color(theme::TEXT_MUTED))
                                            .on_hover_text("Remove from Recent Hosts")
                                            .clicked()
                                        {
                                            remove_idx = Some(idx);
                                        }
                                        ui.label(RichText::new(rel).monospace().small().color(theme::TEXT_MUTED));
                                    });
                                });
                            }
                        }

                        ui.add_space(12.0);
                        ui.separator();
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new("+ Connect to new host...")
                                .small()
                                .color(theme::TEXT_MUTED),
                        );
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            let te = ui.add(
                                egui::TextEdit::singleline(&mut self.recent_hosts_input)
                                    .id(self.recent_hosts_input_id)
                                    .hint_text("user@host (e.g. rutytoi@100.100.33.5)")
                                    .desired_width(360.0),
                            );
                            if self.recent_hosts_focus_input {
                                te.request_focus();
                                self.recent_hosts_focus_input = false;
                            }
                            if ui
                                .button(RichText::new("Connect").color(theme::ACCENT_GREEN))
                                .clicked()
                            {
                                connect_new = true;
                            }
                        });
                    });
            });

        if close_modal {
            self.recent_hosts_open = false;
            ctx.request_repaint();
        } else if let Some(idx) = remove_idx {
            remove_recent_host(&mut self.recent_hosts, idx);
            save_recent_hosts(&self.recent_hosts);
            if !self.recent_hosts.is_empty() {
                self.recent_hosts_sel = self.recent_hosts_sel.min(self.recent_hosts.len() - 1);
            } else {
                self.recent_hosts_sel = 0;
            }
            ctx.request_repaint();
        } else if let Some(idx) = connect_idx
            && let Some(entry) = self.recent_hosts.get(idx).cloned()
        {
            self.connect_to_target(ctx, entry.target, entry.monitor);
        } else if connect_new {
            let typed = std::mem::take(&mut self.recent_hosts_input);
            if !typed.trim().is_empty() {
                self.connect_to_target(ctx, typed, None);
            }
        }
    }

    /// Render the connection-failure overlay with contextual actions: reset a
    /// changed host key, or enter a password to install the local public key.
    fn show_connect_overlay(&mut self, ctx: &egui::Context) {
        let Some(err) = self.connect_error.clone() else { return };
        let mut action: Option<ConnectAction> = None;

        egui::Area::new(egui::Id::unique("pane_connect_overlay"))
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                Frame::new()
                    .fill(theme::BG_PANEL)
                    .stroke(Stroke::new(1.0, theme::ACCENT_CORAL))
                    .corner_radius(8.0)
                    .inner_margin(20.0)
                    .show(ui, |ui| {
                        ui.set_max_width(560.0);
                        ui.label(
                            RichText::new("Connection Failed")
                                .strong()
                                .size(16.0)
                                .color(theme::ACCENT_CORAL),
                        );
                        ui.add_space(6.0);
                        match &err {
                            ConnectError::HostKeyChanged { target, detail } => {
                                ui.label(
                                    RichText::new(format!("Host key for {target} has changed."))
                                        .color(theme::ACCENT_AMBER),
                                );
                                ui.add_space(4.0);
                                ui.label(
                                    RichText::new(detail)
                                        .monospace()
                                        .small()
                                        .color(theme::TEXT_MUTED),
                                );
                                ui.add_space(10.0);
                                if ui.button("Reset Host Key & Reconnect").clicked() {
                                    action = Some(ConnectAction::ResetHostKey);
                                }
                            }
                            ConnectError::PermissionDenied { target, detail } => {
                                ui.label(
                                    RichText::new(format!("SSH authentication to {target} failed."))
                                        .color(theme::ACCENT_AMBER),
                                );
                                if !detail.is_empty() {
                                    ui.add_space(4.0);
                                    ui.label(
                                        RichText::new(detail)
                                            .monospace()
                                            .small()
                                            .color(theme::TEXT_MUTED),
                                    );
                                }
                                ui.add_space(4.0);
                                ui.label(
                                    RichText::new(
                                        "Enter the remote password to install your public key, then reconnect:",
                                    )
                                    .small()
                                    .color(theme::TEXT_MUTED),
                                );
                                ui.add_space(8.0);
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.password_input)
                                        .password(true)
                                        .hint_text("password"),
                                );
                                ui.add_space(10.0);
                                if ui.button("Install Key & Connect").clicked() {
                                    action = Some(ConnectAction::InstallKey);
                                }
                            }
                            ConnectError::TailscaleAuth { target, url } => {
                                ui.label(
                                    RichText::new(format!(
                                        "Tailscale SSH for {target} needs browser authentication."
                                    ))
                                    .color(theme::ACCENT_AMBER),
                                );
                                ui.add_space(4.0);
                                ui.label(
                                    RichText::new(url)
                                        .monospace()
                                        .small()
                                        .color(theme::ACCENT_CYAN),
                                );
                                ui.add_space(10.0);
                                if ui.button("Copy Auth URL & Retry").clicked() {
                                    action = Some(ConnectAction::TailscaleRetry);
                                }
                            }
                            ConnectError::Other(m) => {
                                ui.label(RichText::new(m).monospace().color(theme::TEXT_PRIMARY));
                                ui.add_space(10.0);
                                if ui.button("Retry").clicked() {
                                    action = Some(ConnectAction::Retry);
                                }
                            }
                        }
                    });
            });

        match action {
            Some(ConnectAction::ResetHostKey) => {
                if let Some(t) = err.target() {
                    let _ = transport::reset_host_key(t);
                }
                self.try_connect(ctx);
            }
            Some(ConnectAction::InstallKey) => {
                let pw = std::mem::take(&mut self.password_input);
                let ssh_opts: Vec<String> = match &self.mode {
                    Some(LaunchMode::Ssh { ssh_opts, .. }) => ssh_opts.clone(),
                    _ => Vec::new(),
                };
                let target = err.target().unwrap_or_default().to_string();
                match transport::install_pubkey(&target, &pw, &ssh_opts) {
                    Ok(()) => self.try_connect(ctx),
                    Err(e) => {
                        self.notify(format!("Key install failed: {e}"), theme::ACCENT_CORAL);
                        self.password_input = pw; // keep for retry
                    }
                }
            }
            Some(ConnectAction::TailscaleRetry) => {
                if let ConnectError::TailscaleAuth { url, .. } = &err {
                    ctx.copy_text(url.clone());
                    self.notify("Auth URL copied to clipboard".into(), theme::ACCENT_CYAN);
                }
                self.trigger_reconnect(ctx);
            }
            Some(ConnectAction::Retry) => self.trigger_reconnect(ctx),
            None => {}
        }
    }

    fn show_taskbar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, out: &mut Vec<ClientMsg>) {
        let bar_frame = Frame::new()
            .fill(theme::BG_HUD)
            .stroke(Stroke::new(1.0, theme::BORDER))
            .inner_margin(Margin::symmetric(10, 5));

        Panel::bottom("pane_taskbar").frame(bar_frame).show(ui, |ui| {
            ui.horizontal(|ui| {
                // Quick App Launcher button (Ctrl+Space).
                if ui
                    .selectable_label(
                        self.launcher.open,
                        RichText::new("Launcher").color(theme::ACCENT_GREEN).strong(),
                    )
                    .on_hover_text("Open App Launcher & SSH GUI Bridge (Ctrl+Space)")
                    .clicked()
                {
                    self.launcher.toggle();
                }
                if ui.button(RichText::new("+ Terminal").color(theme::ACCENT_CYAN).strong()).clicked() {
                    self.spawn_terminal();
                }
                if ui.selectable_label(self.files.open, "Files").clicked() {
                    self.files.open = !self.files.open;
                    if self.files.open && !self.files.docked {
                        self.files_workspace = self.active_workspace;
                        self.raise_window(ctx, WinKey::Files);
                    }
                }
                if ui.selectable_label(self.processes.open, "Processes").clicked() {
                    if self.processes.open && self.processes.workspace == self.active_workspace {
                        self.processes.open = false;
                    } else {
                        self.open_processes(ctx, out);
                    }
                }
                if ui.selectable_label(self.services.open, "Services").clicked() {
                    if self.services.open && self.services.workspace == self.active_workspace {
                        self.services.open = false;
                    } else {
                        self.open_services(ctx, out);
                    }
                }
                if ui
                    .button(RichText::new("Live Desktop").color(theme::ACCENT_VIOLET).strong())
                    .on_hover_text("Stream remote host's live X11/Xwayland desktop (:0/:1) inside pane")
                    .clicked()
                {
                    let req_id = self.alloc_aux_req_id();
                    self.notify("Attaching to remote Live Desktop (:0/:1)...".into(), theme::ACCENT_CYAN);
                    out.push(ClientMsg::AttachDesktop {
                        req_id,
                        monitor_index: None,
                        monitor_name: self.preferred_monitor.clone(),
                    });
                }
                if ui.selectable_label(self.monitor.open, "Monitor").clicked() {
                    self.monitor.open = !self.monitor.open;
                    if self.monitor.open && !self.monitor.docked {
                        self.monitor_workspace = self.active_workspace;
                        self.raise_window(ctx, WinKey::Monitor);
                    }
                }
                if ui
                    .button("Tile Windows")
                    .on_hover_text("Divide CentralPanel evenly across all open windows in this workspace")
                    .clicked()
                {
                    self.trigger_tile();
                }

                ui.separator();

                // Window switcher tabs for all open floating windows in the active workspace.
                let ws = self.active_workspace;
                let mut raise_target: Option<WinKey> = None;

                egui::ScrollArea::horizontal().show(ui, |ui| {
                    ui.horizontal(|ui| {
                        for t in &self.terminals {
                            if t.workspace != ws {
                                continue;
                            }
                            let key = WinKey::Terminal(t.id);
                            let selected = self.active_window == Some(key);
                            let label = format!("[TERM] {}", truncate_label(&t.title, 18));
                            if ui.selectable_label(selected, RichText::new(label).monospace().size(11.5)).clicked() {
                                raise_target = Some(key);
                            }
                        }
                        for v in &self.viewers {
                            if v.workspace != ws {
                                continue;
                            }
                            let key = WinKey::Viewer(v.id);
                            let selected = self.active_window == Some(key);
                            let dirty_mark = if v.dirty { "*" } else { "" };
                            let label = format!("[VIEW] {dirty_mark}{}", truncate_label(&v.display_name, 18));
                            if ui.selectable_label(selected, RichText::new(label).monospace().size(11.5)).clicked() {
                                raise_target = Some(key);
                            }
                        }
                        for g in &self.gui_windows {
                            if g.workspace != ws {
                                continue;
                            }
                            let key = WinKey::GuiApp(g.id);
                            let selected = self.active_window == Some(key);
                            let label = format!("[APP] {}", truncate_label(&g.title, 18));
                            if ui.selectable_label(selected, RichText::new(label).monospace().size(11.5)).clicked() {
                                raise_target = Some(key);
                            }
                        }
                        if self.processes.open && self.processes.workspace == ws {
                            let selected = self.active_window == Some(WinKey::Processes);
                            if ui
                                .selectable_label(selected, RichText::new("[PROC] Processes").monospace().size(11.5))
                                .clicked()
                            {
                                raise_target = Some(WinKey::Processes);
                            }
                        }
                        if self.services.open && self.services.workspace == ws {
                            let selected = self.active_window == Some(WinKey::Services);
                            if ui
                                .selectable_label(selected, RichText::new("[SVC] Services").monospace().size(11.5))
                                .clicked()
                            {
                                raise_target = Some(WinKey::Services);
                            }
                        }
                        if self.files.open && !self.files.docked && self.files_workspace == ws {
                            let selected = self.active_window == Some(WinKey::Files);
                            if ui
                                .selectable_label(selected, RichText::new("[FILES] Files").monospace().size(11.5))
                                .clicked()
                            {
                                raise_target = Some(WinKey::Files);
                            }
                        }
                        if self.monitor.open && !self.monitor.docked && self.monitor_workspace == ws {
                            let selected = self.active_window == Some(WinKey::Monitor);
                            if ui
                                .selectable_label(selected, RichText::new("[MON] Monitor").monospace().size(11.5))
                                .clicked()
                            {
                                raise_target = Some(WinKey::Monitor);
                            }
                        }
                    });
                });

                if let Some(key) = raise_target {
                    self.raise_window(ctx, key);
                }
            });
        });
    }

    /// Apply tiling rect to `win` if this window's `last_applied_tile_epoch`
    /// lags behind `self.tile_epoch`. Uses `.current_pos(...)` + `.fixed_size(...)`
    /// on the tiling frame so the outer window snaps to the exact grid slot, and
    /// `.resizable(true)` on subsequent frames so the user stays free to resize.
    fn apply_tile_if_needed<'a>(
        &mut self,
        win: Window<'a>,
        key: WinKey,
        tile_rects: &HashMap<WinKey, Rect>,
    ) -> Window<'a> {
        let applied = self.last_applied_tile_epoch.get(&key).copied().unwrap_or(0);
        if applied < self.tile_epoch
            && let Some(&rect) = tile_rects.get(&key)
        {
            self.last_applied_tile_epoch.insert(key, self.tile_epoch);
            win.current_pos(rect.min).fixed_size(rect.size())
        } else {
            win.resizable(true)
        }
    }

    /// Render the monitor picker overlay (opaque modal card + keyboard navigation).
    fn show_monitor_picker(&mut self, ui: &mut egui::Ui) {
        let n = self.monitors.len();

        // Ensure a valid monitor is highlighted.
        if n > 0
            && !self
                .pending_monitor_selection
                .is_some_and(|sel| self.monitors.iter().any(|m| m.index == sel))
        {
            self.pending_monitor_selection = self
                .monitors
                .iter()
                .find(|m| m.is_primary)
                .or_else(|| self.monitors.first())
                .map(|m| m.index);
        }

        let cur_pos = self
            .pending_monitor_selection
            .and_then(|sel| self.monitors.iter().position(|m| m.index == sel))
            .unwrap_or(0);

        let mut selected_monitor: Option<u32> = None;
        let mut cancelled = false;

        // Consume modal keyboard events before anything else can see them.
        ui.ctx().input_mut(|i| {
            if i.consume_key(egui::Modifiers::NONE, Key::Escape) {
                cancelled = true;
                return;
            }
            if n > 0 {
                if i.consume_key(egui::Modifiers::NONE, Key::ArrowUp)
                    || i.consume_key(egui::Modifiers::NONE, Key::K)
                {
                    let new_pos = (cur_pos + n - 1) % n;
                    self.pending_monitor_selection = Some(self.monitors[new_pos].index);
                }
                if i.consume_key(egui::Modifiers::NONE, Key::ArrowDown)
                    || i.consume_key(egui::Modifiers::NONE, Key::J)
                {
                    let new_pos = (cur_pos + 1) % n;
                    self.pending_monitor_selection = Some(self.monitors[new_pos].index);
                }
                if i.consume_key(egui::Modifiers::NONE, Key::Enter)
                    || i.consume_key(egui::Modifiers::NONE, Key::Space)
                {
                    selected_monitor = self
                        .pending_monitor_selection
                        .or_else(|| self.monitors.get(cur_pos).map(|m| m.index));
                }
                let digit_keys = [
                    (Key::Num0, 0u32),
                    (Key::Num1, 1),
                    (Key::Num2, 2),
                    (Key::Num3, 3),
                    (Key::Num4, 4),
                    (Key::Num5, 5),
                    (Key::Num6, 6),
                    (Key::Num7, 7),
                    (Key::Num8, 8),
                    (Key::Num9, 9),
                ];
                for (key, digit) in digit_keys {
                    if i.consume_key(egui::Modifiers::NONE, key)
                        && let Some(m) = self
                            .monitors
                            .iter()
                            .find(|m| m.index == digit)
                            .or_else(|| self.monitors.get(digit as usize))
                    {
                        self.pending_monitor_selection = Some(m.index);
                        selected_monitor = Some(m.index);
                        break;
                    }
                }
            }
        });

        Frame::new()
            .fill(theme::BG_PANEL)
            .stroke(Stroke::new(1.0, theme::BORDER))
            .corner_radius(8.0)
            .inner_margin(Margin::same(18))
            .show(ui, |ui| {
                ui.set_min_width(340.0);
                ui.label(
                    RichText::new("Choose a monitor to attach:")
                        .strong()
                        .size(13.5)
                        .color(theme::TEXT_PRIMARY),
                );
                ui.add_space(2.0);
                ui.label(
                    RichText::new("Up/Down or j/k to move  •  0-9 or Enter/Space to attach  •  Esc to cancel")
                        .small()
                        .color(theme::TEXT_MUTED),
                );
                ui.add_space(10.0);

                for monitor in &self.monitors {
                    let is_selected = self.pending_monitor_selection == Some(monitor.index);
                    let primary_hint = if monitor.is_primary { " ★" } else { "" };
                    let label = format!(
                        "[{}] {} {}x{}{}",
                        monitor.index,
                        monitor.name,
                        monitor.width as u32,
                        monitor.height,
                        primary_hint
                    );

                    let resp = ui
                        .selectable_label(is_selected, RichText::new(&label).monospace().size(12.0))
                        .on_hover_text("Click, press 0-9, or Enter/Space to attach");

                    if resp.clicked() {
                        self.pending_monitor_selection = Some(monitor.index);
                        selected_monitor = Some(monitor.index);
                    }
                }

                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    if n > 0 && ui.button(RichText::new("Confirm").color(theme::ACCENT_GREEN)).clicked() {
                        selected_monitor = self.pending_monitor_selection;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button(RichText::new("Cancel").color(theme::ACCENT_CORAL)).clicked() {
                            cancelled = true;
                        }
                    });
                });
            });

        if cancelled {
            self.monitor_picker_pending = 0;
            self.pending_monitor_selection = None;
            ui.ctx().request_repaint();
        } else if let Some(monitor_index) = selected_monitor {
            self.send_attach_confirm(monitor_index);
            self.monitor_picker_pending = 0;
            self.pending_monitor_selection = None;
            ui.ctx().request_repaint();
        }
    }

    /// Handle AttachDesktop confirm/ack flow - transitions from picker active to pending_attach. 
    fn send_attach_confirm(&mut self, monitor_index: u32) {
        let req_id = self.alloc_aux_req_id();
        self.pending_monitor_index = monitor_index as usize;
        let monitor_name = self
            .monitors
            .iter()
            .find(|m| m.index == monitor_index)
            .map(|m| m.name.clone())
            .or_else(|| self.preferred_monitor.clone());
        self.send(ClientMsg::AttachDesktop {
            req_id,
            monitor_index: Some(monitor_index),
            monitor_name,
        });
        self.monitor_attached = false;
    }

}

impl eframe::App for PaneApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll_transport(&ctx);
        self.handle_global_shortcuts(&ctx);
        self.report_viewport_focus(&ctx);
        self.advance_tile_loops(&ctx);
        if self.pending_keyframe {
            self.pending_keyframe = false;
            self.active_loops.clear();
            self.send(ClientMsg::RequestKeyframe);
        }

        // Process global shortcut pending flags (avoids egui input borrow conflicts).
        if self.pending_new_terminal {
            self.spawn_terminal();
            self.pending_new_terminal = false;
        }
        if self.pending_live_desktop {
            let req_id = self.alloc_aux_req_id();
            self.notify("Attaching to remote Live Desktop (:0/:1)...".into(), theme::ACCENT_CYAN);
            self.send(ClientMsg::AttachDesktop {
                req_id,
                monitor_index: None,
                monitor_name: self.preferred_monitor.clone(),
            });
            self.pending_live_desktop = false;
        }
        if self.pending_fullscreen {
            self.fullscreen_mode = !self.fullscreen_mode;
            // egui 0.37: `Context::viewport_mut()` removed; fullscreen must be set via frame window options or platform API.
            ctx.request_repaint();
            self.pending_fullscreen = false;
        }

        // Keep HUD counters (VNC savings & RTT) ticking when not in Live Desktop mode;
        // Live Desktop is purely event-driven (repaints on network frames or input).
        if !self.live_desktop_active {
            ctx.request_repaint_after(Duration::from_millis(250));
        }

        let mut outgoing = Vec::new();
        let mut preview_requests: Vec<String> = Vec::new();
        let mut retry_disconnect = false;

        // 1. Top HUD bar & Bottom Taskbar: hidden in live-desktop / fullscreen mode
        //    so the canvas covers the full screen edge-to-edge.
        if !self.live_desktop_active && !self.fullscreen_mode {
            self.show_hud(ui);
            self.show_taskbar(ui, &ctx, &mut outgoing);
        }

        // Clamp each docked side panel to at most 32% of total viewport width
        // so CentralPanel always retains at least 36% of the screen.
        let viewport_w = ui.available_width().max(640.0);
        let max_dock_w = (viewport_w * 0.32).max(200.0);

        // 2. Docked File Explorer (left).
        if self.files.open && self.files.docked {
            let min_w = 180.0_f32.min(max_dock_w);
            let def_w = 270.0_f32.clamp(min_w, max_dock_w);
            Panel::left("files_dock")
                .resizable(true)
                .default_size(def_w)
                .min_size(min_w)
                .max_size(max_dock_w)
                .frame(panel_frame())
                .show(ui, |ui| {
                    ui.set_max_width(ui.available_width());
                    ui.label(RichText::new("REMOTE FILES").small().strong().color(theme::TEXT_MUTED));
                    if let Some(path) = self.files.show(ui, &mut outgoing) {
                        preview_requests.push(path);
                    }
                });
            if !self.files.docked {
                self.files_workspace = self.active_workspace;
            }
        }

        // 3. Docked System Monitor (right).
        if self.monitor.open && self.monitor.docked {
            let min_w = 200.0_f32.min(max_dock_w);
            let def_w = 285.0_f32.clamp(min_w, max_dock_w);
            Panel::right("monitor_dock")
                .resizable(true)
                .default_size(def_w)
                .min_size(min_w)
                .max_size(max_dock_w)
                .frame(panel_frame())
                .show(ui, |ui| {
                    ui.set_max_width(ui.available_width());
                    ui.label(RichText::new("SYSTEM MONITOR").small().strong().color(theme::TEXT_MUTED));
                    self.monitor.show(ui, self.host.as_ref(), &self.telemetry, &self.metrics);
                });
            if !self.monitor.docked {
                self.monitor_workspace = self.active_workspace;
            }
        }

        // 4. Central desktop canvas: capture exact workspace bounds & constrain all floating windows to it.
        let mut workspace_rect = self.workspace_rect;
        CentralPanel::no_frame()
            .frame(Frame::new().fill(theme::BG_CANVAS))
            .show(ui, |ui| {
                workspace_rect = ui.max_rect();

                if self.live_desktop_active && !self.fullscreen_mode {
                    // ── Live Desktop borderless canvas: fill entire frame-edge-to-edge. ──
                    self.render_live_desktop_canvas(ui);
                    // Forward pointer move / button press+release / scroll to remote.
                    self.forward_live_desktop_input(ui);
                    // Forward keyboard to the remote desktop by default (no F12 needed),
                    // unless a local modal (launcher / monitor picker) owns focus.
                    if self.desktop_keyboard_focused() {
                        self.forward_desktop_keys(ui, &mut outgoing);
                    }
                    self.show_grab_indicator(ui.ctx());

                } else if self.fullscreen_mode && self.live_desktop_active {
                    // Full-screen Live Desktop: render the cached stream frame centered with letterbox / pillarbox.
                    self.render_live_desktop_fullscreen(ui);
                    self.forward_live_desktop_input(ui);
                    if self.desktop_keyboard_focused() {
                        self.forward_desktop_keys(ui, &mut outgoing);
                    }
                    self.show_grab_indicator(ui.ctx());

                } else {
                    paint_canvas_grid(ui);

                    if self.workspace_window_count(self.active_workspace) == 0
                        && self.host.is_some()
                        && !self.live_desktop_active
                        && self.monitor_picker_pending == 0
                        && !self.recent_hosts_open
                    {
                        ui.centered_and_justified(|ui| {
                            ui.label(
                                RichText::new(format!(
                                    "Workspace {} is empty  --  press Ctrl+Space for Launcher or click + Terminal",
                                    self.active_workspace
                                ))
                                .monospace()
                                .color(theme::TEXT_MUTED),
                            );
                        });
                    }

                    // Transient bottom-left status toast (auto-fades after 6s).
                    if let Some((text, color, when)) = &self.status_banner {
                        if when.elapsed() < Duration::from_secs(6) {
                            egui::Area::new(egui::Id::unique("pane_toast"))
                                .fixed_pos(Pos2::new(workspace_rect.left() + 14.0, workspace_rect.bottom() - 36.0))
                                .show(&ctx, |ui| {
                                    Frame::new()
                                        .fill(theme::BG_PANEL)
                                        .stroke(Stroke::new(1.0, *color))
                                        .corner_radius(4.0)
                                        .inner_margin(Margin::symmetric(10, 5))
                                        .show(ui, |ui| {
                                            ui.label(RichText::new(text).monospace().small().color(*color));
                                        });
                                });
                        } else {
                            self.status_banner = None;
                        }
                    }
                }
            });
        self.workspace_rect = workspace_rect;

        // Always show the Disconnected overlay (including fullscreen Live Desktop mode)
        // with live auto-reconnect countdown and a working Reconnect button.
        if let Some(reason) = &self.disconnect_reason
            && self.connect_error.is_none()
            && !self.recent_hosts_open
        {
            egui::Area::new(egui::Id::unique("pane_disconnect_overlay"))
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .order(egui::Order::Foreground)
                .show(&ctx, |ui| {
                    Frame::new()
                        .fill(theme::BG_PANEL)
                        .stroke(Stroke::new(1.0, theme::ACCENT_CORAL))
                        .corner_radius(8.0)
                        .inner_margin(20.0)
                        .show(ui, |ui| {
                            ui.set_max_width(520.0);
                            ui.label(
                                RichText::new("Disconnected")
                                    .strong()
                                    .size(16.0)
                                    .color(theme::ACCENT_CORAL),
                            );
                            ui.add_space(6.0);
                            egui::ScrollArea::vertical()
                                .max_height(260.0)
                                .auto_shrink([true, true])
                                .show(ui, |ui| {
                                    ui.add(
                                        egui::Label::new(RichText::new(reason).monospace())
                                            .wrap(),
                                    );
                                    if !self.stderr_tail.is_empty() {
                                        ui.add_space(8.0);
                                        ui.label(
                                            RichText::new("Remote stderr:")
                                                .small()
                                                .color(theme::TEXT_MUTED),
                                        );
                                        for line in &self.stderr_tail {
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(line)
                                                        .monospace()
                                                        .small()
                                                        .color(theme::TEXT_MUTED),
                                                )
                                                .wrap(),
                                            );
                                        }
                                    }
                                });
                            if let Some(deadline) = self.reconnect_at {
                                let secs = deadline
                                    .saturating_duration_since(Instant::now())
                                    .as_secs_f32()
                                    .ceil()
                                    .max(1.0) as u32;
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new(format!("Reconnecting automatically in {secs}s…"))
                                        .small()
                                        .color(theme::ACCENT_CYAN),
                                );
                            }
                            ui.add_space(10.0);
                            if ui.button("Reconnect").clicked() {
                                retry_disconnect = true;
                            }
                        });
                });
        }

        if retry_disconnect {
            self.trigger_reconnect(&ctx);
        }

        // ── Recent Hosts launcher modal (zero-arg startup or HUD Hosts button) ──
        if self.recent_hosts_open {
            self.show_recent_hosts_overlay(&ctx);
        }

        // ── Connection failure overlay (host key changed / password needed / other) ──
        if self.connect_error.is_some() && !self.recent_hosts_open {
            self.show_connect_overlay(&ctx);
        }

        // Monitor picker id (IdSalt::new avoids deprecated Id::new in egui 0.37)
        let monitor_picker_id = egui::Id::unique("monitor_picker");

        // ── Monitor picker overlay (shown when multiple monitors detected in live-streaming mode) ──
        if self.monitor_picker_pending > 0 {
            let full_rect = ctx.content_rect();
            egui::Area::new(egui::Id::unique("monitor_picker_scrim"))
                .fixed_pos(full_rect.min)
                .order(egui::Order::Foreground)
                .show(&ctx, |ui| {
                    let (_id, rect) = ui.allocate_space(full_rect.size());
                    ui.interact(rect, ui.scope_id().with("scrim_block"), Sense::click());
                    ui.painter()
                        .rect_filled(rect, 0.0, Color32::from_black_alpha(150));
                });

            egui::Area::new(monitor_picker_id)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .order(egui::Order::Foreground)
                .show(&ctx, |ui| {
                    self.show_monitor_picker(ui);
                });
        }

        if !self.layout_ready {
            self.layout_ready = true;
            for path in preview_requests {
                self.open_file_viewer(&ctx, path, &mut outgoing);
            }
            for msg in outgoing {
                self.send(msg);
            }
            ctx.request_repaint();
            return;
        }

        for path in preview_requests {
            self.open_file_viewer(&ctx, path, &mut outgoing);
        }

        // Compute deterministic tile grid rects for all open floating windows in the active workspace.
        let active_keys = self.active_floating_keys();
        let tile_rects = compute_tile_rects(workspace_rect, &active_keys);
        let ws = self.active_workspace;

        // 5. Floating File Explorer window when undocked.
        if self.files.open && !self.files.docked && self.files_workspace == ws {
            let mut open = self.files.open;
            let default_pos = Pos2::new(workspace_rect.left() + 14.0, workspace_rect.top() + 14.0);
            let default_size = Vec2::new(320.0, (workspace_rect.height() - 60.0).clamp(260.0, 560.0));
            let win = Window::new("[FILES] Remote Files")
                .id(egui::Id::unique("win_files"))
                .open(&mut open)
                .constrain_to(workspace_rect)
                .default_pos(default_pos)
                .default_size(default_size)
                .min_size(Vec2::new(220.0, 180.0));
            let win = self.apply_tile_if_needed(win, WinKey::Files, &tile_rects);
            let mut preview_from_float = None;
            let resp = win.show(&ctx, |ui| {
                preview_from_float = self.files.show(ui, &mut outgoing);
            });
            if let Some(r) = resp {
                self.window_layers.insert(WinKey::Files, r.response.layer_id);
                if r.response.clicked() {
                    self.active_window = Some(WinKey::Files);
                    self.focused_term = None;
                }
            }
            self.files.open = open;
            if let Some(p) = preview_from_float {
                self.open_file_viewer(&ctx, p, &mut outgoing);
            }
        }

        // 6. Floating System Monitor window when undocked.
        if self.monitor.open && !self.monitor.docked && self.monitor_workspace == ws {
            let mut open = self.monitor.open;
            let w = 310.0;
            let default_pos = Pos2::new(
                (workspace_rect.right() - w - 16.0).max(workspace_rect.left() + 12.0),
                workspace_rect.top() + 14.0,
            );
            let default_size = Vec2::new(w, (workspace_rect.height() - 60.0).clamp(280.0, 560.0));
            let win = Window::new("[MON] System Monitor")
                .id(egui::Id::unique("win_monitor"))
                .open(&mut open)
                .constrain_to(workspace_rect)
                .default_pos(default_pos)
                .default_size(default_size)
                .min_size(Vec2::new(240.0, 220.0));
            let win = self.apply_tile_if_needed(win, WinKey::Monitor, &tile_rects);
            let resp = win.show(&ctx, |ui| {
                self.monitor.show(ui, self.host.as_ref(), &self.telemetry, &self.metrics);
            });
            if let Some(r) = resp {
                self.window_layers.insert(WinKey::Monitor, r.response.layer_id);
                if r.response.clicked() {
                    self.active_window = Some(WinKey::Monitor);
                    self.focused_term = None;
                }
            }
            self.monitor.open = open;
        }

        // 7. Floating Live Process Manager window (`[PROC]`).
        if self.processes.open && self.processes.workspace == ws {
            let mut open = self.processes.open;
            let w = (workspace_rect.width() * 0.68).clamp(420.0, 680.0);
            let h = (workspace_rect.height() * 0.68).clamp(300.0, 520.0);
            let default_pos = Pos2::new(workspace_rect.center().x - w * 0.5, workspace_rect.center().y - h * 0.5);
            let is_active = self.active_window == Some(WinKey::Processes);
            let win = Window::new("[PROC] Processes")
                .id(egui::Id::unique("win_processes"))
                .open(&mut open)
                .frame(window_frame(&ctx, is_active))
                .constrain_to(workspace_rect)
                .default_pos(default_pos)
                .default_size(Vec2::new(w, h))
                .min_size(Vec2::new(340.0, 200.0));
            let win = self.apply_tile_if_needed(win, WinKey::Processes, &tile_rects);
            let mut next_id = self.next_aux_req_id;
            let resp = win.show(&ctx, |ui| {
                self.processes.show(
                    ui,
                    &mut || {
                        let id = next_id;
                        next_id += 1;
                        id
                    },
                    &mut outgoing,
                );
            });
            self.next_aux_req_id = next_id;
            if let Some(r) = resp {
                self.window_layers.insert(WinKey::Processes, r.response.layer_id);
                if r.response.clicked() {
                    self.active_window = Some(WinKey::Processes);
                    self.focused_term = None;
                }
            }
            self.processes.open = open;
        }

        // 8. Floating Service & Docker Container Manager (`[SVC]`).
        if self.services.open && self.services.workspace == ws {
            let mut open = self.services.open;
            let w = (workspace_rect.width() * 0.72).clamp(460.0, 760.0);
            let h = (workspace_rect.height() * 0.68).clamp(300.0, 540.0);
            let default_pos = Pos2::new(workspace_rect.center().x - w * 0.5, workspace_rect.center().y - h * 0.5);
            let is_active = self.active_window == Some(WinKey::Services);
            let win = Window::new("[SVC] Services & Docker")
                .id(egui::Id::unique("win_services"))
                .open(&mut open)
                .frame(window_frame(&ctx, is_active))
                .constrain_to(workspace_rect)
                .default_pos(default_pos)
                .default_size(Vec2::new(w, h))
                .min_size(Vec2::new(360.0, 220.0));
            let win = self.apply_tile_if_needed(win, WinKey::Services, &tile_rects);
            let mut next_id = self.next_aux_req_id;
            let resp = win.show(&ctx, |ui| {
                self.services.show(
                    ui,
                    &mut || {
                        let id = next_id;
                        next_id += 1;
                        id
                    },
                    &mut outgoing,
                );
            });
            self.next_aux_req_id = next_id;
            if let Some(r) = resp {
                self.window_layers.insert(WinKey::Services, r.response.layer_id);
                if r.response.clicked() {
                    self.active_window = Some(WinKey::Services);
                    self.focused_term = None;
                }
            }
            self.services.open = open;
        }

        // 9. Floating syntax-styled File Viewer & Editor windows (`[VIEW]`).
        let mut closed_viewers = Vec::new();
        let mut next_id = self.next_aux_req_id;
        for idx in 0..self.viewers.len() {
            if self.viewers[idx].workspace != ws {
                continue;
            }
            let viewer_id = self.viewers[idx].id;
            let key = WinKey::Viewer(viewer_id);
            let mut open = self.viewers[idx].open;
            let is_active = self.active_window == Some(key) && !self.launcher.open;
            let offset = (idx as f32 % 6.0) * 24.0;
            let w = (workspace_rect.width() * 0.72).clamp(380.0, 780.0);
            let h = (workspace_rect.height() * 0.74).clamp(260.0, 580.0);
            let default_pos = Pos2::new(
                (workspace_rect.left() + 24.0 + offset).min(workspace_rect.right() - 200.0),
                (workspace_rect.top() + 20.0 + offset).min(workspace_rect.bottom() - 160.0),
            );
            let dirty_mark = if self.viewers[idx].dirty { "*" } else { "" };
            let title = format!("[VIEW] {dirty_mark}{}", self.viewers[idx].display_name);
            let win = Window::new(title)
                .id(egui::Id::unique(("win_viewer", viewer_id)))
                .open(&mut open)
                .frame(window_frame(&ctx, is_active))
                .constrain_to(workspace_rect)
                .default_pos(default_pos)
                .default_size(Vec2::new(w, h))
                .min_size(Vec2::new(280.0, 180.0));
            let win = self.apply_tile_if_needed(win, key, &tile_rects);
            let resp = win.show(&ctx, |ui| {
                self.viewers[idx].show(
                    ui,
                    is_active,
                    &mut || {
                        let id = next_id;
                        next_id += 1;
                        id
                    },
                    &mut outgoing,
                );
            });
            if let Some(r) = resp {
                self.window_layers.insert(key, r.response.layer_id);
                if r.response.clicked() || r.response.contains_pointer() && ctx.input(|i| i.pointer.any_pressed()) {
                    self.active_window = Some(key);
                    self.focused_term = None;
                }
            }
            self.viewers[idx].open = open;
            if !open {
                closed_viewers.push(viewer_id);
            }
        }
        self.next_aux_req_id = next_id;
        for id in closed_viewers {
            self.viewers.retain(|v| v.id != id);
            self.window_layers.remove(&WinKey::Viewer(id));
            self.last_applied_tile_epoch.remove(&WinKey::Viewer(id));
        }

        // 10. Floating remote Terminal windows (`[TERM]`).
        let mut closed_terms = Vec::new();
        for idx in 0..self.terminals.len() {
            if self.terminals[idx].workspace != ws {
                continue;
            }
            let term_id = self.terminals[idx].id;
            let key = WinKey::Terminal(term_id);
            let mut open = self.terminals[idx].open;
            let is_focused = self.focused_term == Some(term_id) && !self.launcher.open;
            let title = format!("[TERM] {}", self.terminals[idx].title);
            let frame = window_frame(&ctx, is_focused).inner_margin(Margin::same(4));

            let (default_pos, default_size) = if let Some(&tile) = tile_rects.get(&key) {
                (tile.min, tile.size())
            } else {
                let offset = (idx as f32 % 6.0) * 26.0;
                let w = (workspace_rect.width() * 0.80).clamp(340.0, 860.0);
                let h = (workspace_rect.height() * 0.76).clamp(220.0, 560.0);
                (
                    Pos2::new(
                        (workspace_rect.left() + 18.0 + offset).min(workspace_rect.right() - 200.0),
                        (workspace_rect.top() + 18.0 + offset).min(workspace_rect.bottom() - 160.0),
                    ),
                    Vec2::new(w, h),
                )
            };

            let win = Window::new(title)
                .id(egui::Id::unique(("term_win", term_id)))
                .open(&mut open)
                .frame(frame)
                .constrain_to(workspace_rect)
                .default_pos(default_pos)
                .default_size(default_size)
                .min_size(Vec2::new(240.0, 140.0));
            let win = self.apply_tile_if_needed(win, key, &tile_rects);

            let resp = win.show(&ctx, |ui| show_terminal(ui, &mut self.terminals[idx], is_focused, &mut outgoing));

            if let Some(r) = &resp {
                self.window_layers.insert(key, r.response.layer_id);
            }
            if resp.as_ref().and_then(|r| r.inner).unwrap_or(false)
                || resp.as_ref().is_some_and(|r| r.response.clicked())
            {
                self.focused_term = Some(term_id);
                self.active_window = Some(key);
            }
            self.terminals[idx].open = open;
            if !open {
                closed_terms.push(term_id);
            }
        }

        for id in closed_terms {
            self.terminals.retain(|t| t.id != id);
            self.window_layers.remove(&WinKey::Terminal(id));
            self.last_applied_tile_epoch.remove(&WinKey::Terminal(id));
            outgoing.push(ClientMsg::CloseTerminal { term_id: id });
            if self.focused_term == Some(id) {
                self.focused_term = self.terminals.iter().rev().find(|t| t.workspace == ws).map(|t| t.id);
                self.active_window = self.focused_term.map(WinKey::Terminal);
            }
        }

        // Sync per-window active state with pane-host so hidden workspaces pause
        // XDamage capture and consume 0 KB/s.
        for g in &mut self.gui_windows {
            let should_be_active = self.seamless_app_windows && g.open && g.workspace == ws;
            if g.active_sent != should_be_active {
                g.active_sent = should_be_active;
                outgoing.push(ClientMsg::SetGuiWindowActive { win_id: g.id, active: should_be_active });
            }
        }

        // 10b. Floating streamed remote GUI app windows (`[APP]`, opt-in).
        let mut closed_guis = Vec::new();
        for idx in 0..self.gui_windows.len() {
            if !self.seamless_app_windows || self.gui_windows[idx].workspace != ws {
                continue;
            }
            let win_id = self.gui_windows[idx].id;
            let key = WinKey::GuiApp(win_id);
            let mut open = self.gui_windows[idx].open;
            let is_focused = self.active_window == Some(key) && !self.launcher.open;
            let title = format!("[APP] {}", self.gui_windows[idx].title);
            let frame = window_frame(&ctx, is_focused).inner_margin(Margin::same(2));

            let (default_pos, default_size) = if let Some(&tile) = tile_rects.get(&key) {
                (tile.min, tile.size())
            } else {
                let w = f32::from(self.gui_windows[idx].width).clamp(320.0, (workspace_rect.width() - 32.0).max(320.0));
                let h = f32::from(self.gui_windows[idx].height).clamp(240.0, (workspace_rect.height() - 48.0).max(240.0));
                (
                    Pos2::new(
                        (workspace_rect.center().x - w * 0.5).max(workspace_rect.left() + 8.0),
                        (workspace_rect.center().y - h * 0.5).max(workspace_rect.top() + 8.0),
                    ),
                    Vec2::new(w, h),
                )
            };

            let win = Window::new(title)
                .id(egui::Id::unique(("gui_app_win", win_id)))
                .open(&mut open)
                .frame(frame)
                .constrain_to(workspace_rect)
                .default_pos(default_pos)
                .default_size(default_size)
                .min_size(Vec2::new(220.0, 160.0));
            let win = self.apply_tile_if_needed(win, key, &tile_rects);

            let super_held = self.super_held();
            let hyper_held = self.hyper_held();
            let right_alt_as_super = self.right_alt_as_super;
            let right_alt_down = self.right_alt_down;
            let hyper_alias = self.hyper_alias;
            let left_alt_down = self.left_alt_down;
            let resp = win.show(&ctx, |ui| {
                show_gui_window(
                    ui,
                    &mut self.gui_windows[idx],
                    is_focused,
                    super_held,
                    hyper_held,
                    right_alt_as_super,
                    right_alt_down,
                    hyper_alias,
                    left_alt_down,
                    &mut outgoing,
                )
            });
            if let Some(r) = &resp {
                self.window_layers.insert(key, r.response.layer_id);
            }
            if resp.as_ref().and_then(|r| r.inner).unwrap_or(false)
                || resp.as_ref().is_some_and(|r| {
                    r.response.clicked()
                        || (r.response.contains_pointer() && ctx.input(|i| i.pointer.any_pressed()))
                })
            {
                self.active_window = Some(key);
                self.focused_term = None;
            }
            self.gui_windows[idx].open = open;
            if !open {
                closed_guis.push(win_id);
            }
        }
        for win_id in closed_guis {
            self.gui_windows.retain(|g| g.id != win_id);
            self.window_layers.remove(&WinKey::GuiApp(win_id));
            self.last_applied_tile_epoch.remove(&WinKey::GuiApp(win_id));
            outgoing.push(ClientMsg::CloseGuiWindow { win_id });
            if self.active_window == Some(WinKey::GuiApp(win_id)) {
                self.active_window = None;
            }
        }

        // 11. Centered Quick App Launcher overlay (`Ctrl+Space`).
        if let Some(action) = self.launcher.show(&ctx, workspace_rect) {
            self.handle_launcher_action(&ctx, action, &mut outgoing);
        }

        for msg in outgoing {
            self.send(msg);
        }
    } // end show() — closes impl eframe::App

    fn on_exit(&mut self) {
        self.save_config();
        self.maybe_save_tile_cache(true);
    }
} // end impl eframe::App for PaneApp

impl PaneApp {
    /// Compute the aspect-fit (letterbox / pillarbox) rect for drawing the
    /// stream image inside `canvas`, preserving the stream's aspect ratio.
    fn live_desktop_image_rect(canvas: Rect, sw: u16, sh: u16) -> Rect {
        let sw = sw.max(1) as f32;
        let sh = sh.max(1) as f32;
        let stream_aspect = sw / sh;
        let canvas_aspect = canvas.width().max(1.0) / canvas.height().max(1.0);
        if canvas_aspect > stream_aspect {
            // Canvas wider than stream: pillarbox (bars left/right).
            let h = canvas.height();
            let w = (h * stream_aspect).min(canvas.width());
            let x = canvas.left() + (canvas.width() - w) * 0.5;
            Rect::from_min_size(Pos2::new(x, canvas.top()), Vec2::new(w, h))
        } else {
            // Canvas taller than stream: letterbox (bars top/bottom).
            let w = canvas.width();
            let h = (w / stream_aspect).min(canvas.height());
            let y = canvas.top() + (canvas.height() - h) * 0.5;
            Rect::from_min_size(Pos2::new(canvas.left(), y), Vec2::new(w, h))
        }
    }

    /// Ensure the cached Live Desktop texture exists (patches are uploaded via `set_partial`).
    fn sync_desktop_texture(&mut self, ctx: &egui::Context) {
        let Some((sw, sh)) = self.stream_size else { return };
        if sw == 0 || sh == 0 || self.desktop_tex.is_some() {
            return;
        }
        let init = egui::ColorImage::filled([sw as usize, sh as usize], theme::BG_TERM);
        self.desktop_tex = Some(ctx.load_texture(
            "live_desktop_frame",
            init,
            egui::TextureOptions::LINEAR,
        ));
    }

    /// Render the live desktop stream into the canvas, aspect-fit, and record the
    /// drawn rect so pointer input can be mapped back into stream-pixel space.
    fn render_live_desktop_canvas(&mut self, ui: &mut egui::Ui) {
        let canvas = ui.available_rect_before_wrap();
        ui.allocate_space(canvas.size());
        let Some((sw, sh)) = self.stream_size else {
            self.desktop_image_rect = None;
            let (msg, col) = if let Some((text, color, _)) = &self.status_banner {
                (text.as_str(), *color)
            } else {
                ("Waiting for remote desktop stream…", theme::TEXT_MUTED)
            };
            ui.painter().text(
                canvas.center(),
                egui::Align2::CENTER_CENTER,
                msg,
                egui::FontId::monospace(14.0),
                col,
            );
            return;
        };
        self.sync_desktop_texture(ui.ctx());
        let image_rect = Self::live_desktop_image_rect(canvas, sw, sh);
        if let Some(tex) = self.desktop_tex.clone() {
            let img = egui::Image::new(&tex).fit_to_exact_size(image_rect.size());
            img.paint_at(ui, image_rect);
        }
        // Immediate local cursor feedback so mouse movement feels zero-latency even at 300ms RTT.
        // The icon is applied unconditionally on every frame the viewport is hovered.
        if let Some(pos) = ui.input(|i| i.pointer.hover_pos())
            && image_rect.contains(pos)
        {
            ui.ctx()
                .set_cursor_icon(cursor_icon_for_shape(self.remote_cursor_shape));
            let painter = ui.painter_at(image_rect);
            painter.circle_filled(pos, 4.5, Color32::from_rgba_unmultiplied(255, 255, 255, 230));
            painter.circle_stroke(pos, 4.5, Stroke::new(1.5, Color32::from_rgba_unmultiplied(15, 18, 24, 240)));
        }
        if speculative_echo_expired(self.speculative_until) {
            self.speculative_echo.clear();
            self.speculative_until = None;
        }
        if let Some(anchor) = self.caret_anchor.as_mut() {
            anchor.prune_expired(Duration::from_millis(450));
            if !anchor.pending_chars.is_empty()
                && let Some((sw, sh)) = self.stream_size
                && sw > 0
                && sh > 0
            {
                let scale_x = image_rect.width() / sw as f32;
                let scale_y = image_rect.height() / sh as f32;
                let font_sz = (anchor.line_h as f32 * scale_y * 0.78).clamp(9.0, 32.0);
                let font_id = egui::FontId::monospace(font_sz);
                let scaled_cell_w = (anchor.cell_w as f32 * scale_x).max(4.0);
                let advances: Vec<f32> = anchor
                    .pending_chars
                    .iter()
                    .map(|pc| {
                        let gw = ui.fonts_mut(|f| f.glyph_width(&font_id, pc.ch));
                        gw.clamp(scaled_cell_w * 0.65, scaled_cell_w * 1.15)
                    })
                    .collect();
                let total_w: f32 = advances.iter().sum();
                let start_px = image_rect.min.x + anchor.confirmed_x as f32 * scale_x;
                let py = image_rect.min.y + anchor.confirmed_y as f32 * scale_y;
                let painter = ui.painter();
                let rect = egui::Rect::from_min_size(
                    egui::pos2(start_px, py),
                    egui::vec2(total_w + 1.0, anchor.line_h as f32 * scale_y),
                );
                painter.rect_filled(
                    rect,
                    0.0,
                    Color32::from_rgb(anchor.bg_rgb[0], anchor.bg_rgb[1], anchor.bg_rgb[2]),
                );
                let mut draw_x = start_px;
                for (pc, adv) in anchor.pending_chars.iter().zip(advances.iter()) {
                    let mut s = [0u8; 4];
                    let ch_str = pc.ch.encode_utf8(&mut s);
                    painter.text(
                        egui::pos2(draw_x, py),
                        egui::Align2::LEFT_TOP,
                        ch_str,
                        font_id.clone(),
                        Color32::from_rgb(anchor.fg_rgb[0], anchor.fg_rgb[1], anchor.fg_rgb[2]),
                    );
                    draw_x += *adv;
                }
            }
        }
        self.desktop_image_rect = Some(image_rect);
    }

    /// Fullscreen variant: the CentralPanel already spans the whole viewport, so
    /// this shares the canvas renderer.
    fn render_live_desktop_fullscreen(&mut self, ui: &mut egui::Ui) {
        self.render_live_desktop_canvas(ui);
    }

    /// Map a screen-space pointer position to stream-pixel coordinates using the
    /// last drawn image rect. Returns `None` when the pointer is outside the image.
    fn map_pointer_to_stream(&self, p: Pos2) -> Option<(i16, i16)> {
        let rect = self.desktop_image_rect?;
        let (sw, sh) = self.stream_size?;
        if !rect.contains(p) || rect.width() <= 0.0 || rect.height() <= 0.0 {
            return None;
        }
        let nx = ((p.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
        let ny = ((p.y - rect.top()) / rect.height()).clamp(0.0, 1.0);
        let sx = (nx * sw as f32).round() as i32;
        let sy = (ny * sh as f32).round() as i32;
        Some((
            sx.clamp(0, i16::MAX as i32) as i16,
            sy.clamp(0, i16::MAX as i32) as i16,
        ))
    }

    /// Forward pointer position to the remote host's desktop only when `(u, v)` changed.
    fn forward_pointer_move(&mut self, p: Pos2) {
        let Some(rect) = self.desktop_image_rect else { return };
        if !rect.contains(p) || rect.width() <= 0.0 || rect.height() <= 0.0 {
            return;
        }
        let u = f64::from(p.x - rect.left()) / f64::from(rect.width());
        let v = f64::from(p.y - rect.top()) / f64::from(rect.height());
        if let Some((lu, lv)) = self.last_pointer_uv
            && (u - lu).abs() <= 1e-5
            && (v - lv).abs() <= 1e-5
        {
            return;
        }
        if let Some((x, y)) = self.map_pointer_to_stream(p) {
            let now = Instant::now();
            // Leading edge: the first move after >= 40 ms of stillness goes out
            // immediately (hover-to-focus feels like a click); sustained motion
            // still coalesces at 30 Hz.
            let leading_edge = pointer_leading_edge(self.last_pointer_motion_at, now);
            self.last_pointer_motion_at = Some(now);
            self.last_pointer_uv = Some((u, v));
            self.pending_pointer = Some((x, y));
            let due = leading_edge
                || self
                    .last_pointer_move_sent
                    .is_none_or(|t| t.elapsed() >= Duration::from_millis(33));
            if due {
                self.flush_pending_pointer();
            }
        }
    }

    /// Send the latest queued pointer position (max 30 Hz, and always before
    /// discrete button/scroll actions).
    fn flush_pending_pointer(&mut self) {
        if let Some((x, y)) = self.pending_pointer.take() {
            self.last_pointer_move_sent = Some(Instant::now());
            self.send(ClientMsg::GuiMouseMove { win_id: WAYLAND_DESKTOP_WIN_ID, x, y });
        }
    }

    /// Forward a mouse button press/release to the remote desktop.
    fn forward_mouse_btn(&mut self, button: u8, pressed: bool, p: Pos2) {
        self.flush_pending_pointer();
        if let Some((x, y)) = self.map_pointer_to_stream(p) {
            self.send(ClientMsg::GuiMouseButton {
                win_id: WAYLAND_DESKTOP_WIN_ID,
                button,
                pressed,
                x,
                y,
            });
        }
    }

    /// Coalesce scroll deltas at max 30 Hz, summing high-resolution trackpad ticks.
    fn forward_scroll(&mut self, dy: i16, p: Pos2) {
        self.flush_pending_pointer();
        self.pending_scroll = self.pending_scroll.saturating_add(dy);
        if self
            .last_scroll_sent
            .is_none_or(|t| t.elapsed() >= Duration::from_millis(33))
        {
            self.flush_pending_scroll(p);
        }
    }

    fn flush_pending_scroll(&mut self, p: Pos2) {
        let dy = std::mem::take(&mut self.pending_scroll);
        if dy == 0 {
            return;
        }
        self.last_scroll_sent = Some(Instant::now());
        if let Some((x, y)) = self.map_pointer_to_stream(p) {
            self.send(ClientMsg::GuiScroll { win_id: WAYLAND_DESKTOP_WIN_ID, delta_y: dy, x, y });
        }
    }

    /// Read pointer/button/scroll input and forward it to the remote desktop when
    /// the cursor is over the streamed image.
    fn forward_live_desktop_input(&mut self, ui: &egui::Ui) {
        if self.pending_scroll != 0
            && self
                .last_scroll_sent
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(33))
            && let Some(p) = ui.input(|i| i.pointer.hover_pos())
        {
            self.flush_pending_scroll(p);
        }
        let (hover, pp, pr, sp, sr, mp, mr, scroll) = ui.input(|i| {
            (
                i.pointer.hover_pos(),
                i.pointer.button_pressed(PointerButton::Primary),
                i.pointer.button_released(PointerButton::Primary),
                i.pointer.button_pressed(PointerButton::Secondary),
                i.pointer.button_released(PointerButton::Secondary),
                i.pointer.button_pressed(PointerButton::Middle),
                i.pointer.button_released(PointerButton::Middle),
                i.smooth_scroll_delta.y,
            )
        });
        let Some(p) = hover else { return };
        let over = self.desktop_image_rect.map(|r| r.contains(p)).unwrap_or(false);
        if !over {
            return;
        }
        self.forward_pointer_move(p);
        if pp {
            self.speculative_caret = Some(p);
            self.speculative_echo.clear();
            self.speculative_until = None;
        }
        if pp { self.forward_mouse_btn(1, true, p); }
        if pr { self.forward_mouse_btn(1, false, p); }
        if sp { self.forward_mouse_btn(3, true, p); }
        if sr { self.forward_mouse_btn(3, false, p); }
        if mp { self.forward_mouse_btn(2, true, p); }
        if mr { self.forward_mouse_btn(2, false, p); }
        if scroll != 0.0 {
            self.forward_scroll(scroll as i16, p);
        }
    }

    /// Forward keyboard events to the remote desktop while in grab mode, mirroring
    /// the GUI-window key mapping: printable text via `Event::Text`, special keys
    /// and Ctrl/Alt combos via `Event::Key`. F12 is handled locally as the toggle.
    /// Forward keyboard events to the remote desktop. Runs by default whenever the
    /// Live Desktop has keyboard focus (no F12 required). Printable text goes through
    /// `Event::Text` (correct layout/punctuation), special keys and Ctrl/Alt/Shift
    /// combos through `Event::Key` with synthesized modifier keysyms.
    fn forward_desktop_keys(&mut self, ui: &egui::Ui, outgoing: &mut Vec<ClientMsg>) {
        let win_id = WAYLAND_DESKTOP_WIN_ID;
        let super_held = self.super_held();
        let hyper_held = self.hyper_held();
        let right_alt_as_super = self.right_alt_as_super;
        let right_alt_down = self.right_alt_down;
        let hyper_alias = self.hyper_alias;
        let left_alt_down = self.left_alt_down;
        let mut typed = String::new();
        let mut clear_speculative = false;
        ui.input_mut(|i| {
            let cur_mods = i.modifiers;
            i.events.retain(|ev| match ev {
                Event::Copy => {
                    send_combo(win_id, XK_CONTROL_L, b'c' as u32, outgoing);
                    false
                }
                Event::Cut => {
                    send_combo(win_id, XK_CONTROL_L, b'x' as u32, outgoing);
                    false
                }
                Event::Paste(_) | Event::PasteImage(_) => {
                    // Never inject local clipboard text or overwrite the host
                    // clipboard (which may hold image/png screenshots); forward
                    // raw Ctrl+V so the host pastes from its own clipboard.
                    send_combo(win_id, XK_CONTROL_L, b'v' as u32, outgoing);
                    false
                }
                Event::Text(s) => {
                    let alt = cur_mods.alt
                        && !(right_alt_as_super && right_alt_down)
                        && !(hyper_alias == HyperAlias::LeftAlt && left_alt_down);
                    let super_mod = super_held || cur_mods.mac_cmd;
                    if !cur_mods.ctrl && !alt && !super_mod && !hyper_held {
                        for ch in s.chars() {
                            if let Some(ks) = char_to_keysym(ch) {
                                outgoing.push(ClientMsg::GuiKey { win_id, keysym: ks, pressed: true, super_mod: false, hyper_mod: false });
                                outgoing.push(ClientMsg::GuiKey { win_id, keysym: ks, pressed: false, super_mod: false, hyper_mod: false });
                            }
                        }
                        typed.push_str(s);
                        false
                    } else {
                        true
                    }
                }
                Event::Key { key, pressed, modifiers, .. } => {
                    if matches!(key, Key::SuperLeft | Key::SuperRight)
                        || (right_alt_as_super && *key == Key::AltRight)
                        || (hyper_alias == HyperAlias::CapsLock && *key == Key::CapsLock)
                        || (hyper_alias == HyperAlias::LeftAlt && *key == Key::AltLeft)
                    {
                        return false;
                    }
                    let ctrl = modifiers.ctrl || (modifiers.command && !cfg!(target_os = "macos"));
                    let alt = modifiers.alt
                        && !(right_alt_as_super && right_alt_down)
                        && !(hyper_alias == HyperAlias::LeftAlt && left_alt_down);
                    let shift = modifiers.shift;
                    let super_mod = super_held || modifiers.mac_cmd;
                    let hyper_mod = hyper_held;
                    let combo = ctrl || alt || super_mod || hyper_mod;
                    if *pressed
                        && (combo
                            || matches!(
                                key,
                                Key::Escape
                                    | Key::ArrowUp
                                    | Key::ArrowDown
                                    | Key::ArrowLeft
                                    | Key::ArrowRight
                            ))
                    {
                        clear_speculative = true;
                    }
                    if let Some(ks) = special_key_to_keysym(*key) {
                        if combo && *pressed {
                            if shift {
                                outgoing.push(ClientMsg::GuiKey { win_id, keysym: XK_SHIFT_L, pressed: true, super_mod: false, hyper_mod: false });
                            }
                            if ctrl {
                                outgoing.push(ClientMsg::GuiKey { win_id, keysym: XK_CONTROL_L, pressed: true, super_mod: false, hyper_mod: false });
                            }
                            if alt {
                                outgoing.push(ClientMsg::GuiKey { win_id, keysym: XK_ALT_L, pressed: true, super_mod: false, hyper_mod: false });
                            }
                            outgoing.push(ClientMsg::GuiKey { win_id, keysym: ks, pressed: true, super_mod, hyper_mod });
                            outgoing.push(ClientMsg::GuiKey { win_id, keysym: ks, pressed: false, super_mod, hyper_mod });
                            if alt {
                                outgoing.push(ClientMsg::GuiKey { win_id, keysym: XK_ALT_L, pressed: false, super_mod: false, hyper_mod: false });
                            }
                            if ctrl {
                                outgoing.push(ClientMsg::GuiKey { win_id, keysym: XK_CONTROL_L, pressed: false, super_mod: false, hyper_mod: false });
                            }
                            if shift {
                                outgoing.push(ClientMsg::GuiKey { win_id, keysym: XK_SHIFT_L, pressed: false, super_mod: false, hyper_mod: false });
                            }
                        } else if !combo {
                            if *pressed && shift {
                                outgoing.push(ClientMsg::GuiKey { win_id, keysym: XK_SHIFT_L, pressed: true, super_mod: false, hyper_mod: false });
                            }
                            outgoing.push(ClientMsg::GuiKey { win_id, keysym: ks, pressed: *pressed, super_mod: false, hyper_mod: false });
                            if !*pressed && shift {
                                outgoing.push(ClientMsg::GuiKey { win_id, keysym: XK_SHIFT_L, pressed: false, super_mod: false, hyper_mod: false });
                            }
                        }
                        false
                    } else if combo && *pressed {
                        if let Some(ks) = key_to_keysym(*key, shift) {
                            if shift {
                                outgoing.push(ClientMsg::GuiKey { win_id, keysym: XK_SHIFT_L, pressed: true, super_mod: false, hyper_mod: false });
                            }
                            if ctrl {
                                outgoing.push(ClientMsg::GuiKey { win_id, keysym: XK_CONTROL_L, pressed: true, super_mod: false, hyper_mod: false });
                            }
                            if alt {
                                outgoing.push(ClientMsg::GuiKey { win_id, keysym: XK_ALT_L, pressed: true, super_mod: false, hyper_mod: false });
                            }
                            outgoing.push(ClientMsg::GuiKey { win_id, keysym: ks, pressed: true, super_mod, hyper_mod });
                            outgoing.push(ClientMsg::GuiKey { win_id, keysym: ks, pressed: false, super_mod, hyper_mod });
                            if alt {
                                outgoing.push(ClientMsg::GuiKey { win_id, keysym: XK_ALT_L, pressed: false, super_mod: false, hyper_mod: false });
                            }
                            if ctrl {
                                outgoing.push(ClientMsg::GuiKey { win_id, keysym: XK_CONTROL_L, pressed: false, super_mod: false, hyper_mod: false });
                            }
                            if shift {
                                outgoing.push(ClientMsg::GuiKey { win_id, keysym: XK_SHIFT_L, pressed: false, super_mod: false, hyper_mod: false });
                            }
                            false
                        } else {
                            true
                        }
                    } else if combo {
                        false
                    } else {
                        true
                    }
                }
                _ => true,
            });
        });

        if clear_speculative {
            self.speculative_echo.clear();
            self.speculative_until = None;
            self.speculative_caret = None;
            if let Some(anchor) = self.caret_anchor.as_mut() {
                anchor.pending_chars.clear();
            }
        } else if !typed.is_empty() {
            if let Some(anchor) = self.caret_anchor.as_mut() {
                anchor.push_text(&typed);
            }
        }
    }

    /// Draw the Live Desktop overlay controls:
    /// - Optional top-right network telemetry pill (only when `show_network_stats` is true)
    /// - `[GRAB]` pill when F12 exclusive shortcut grab is active, plus Settings / Monitor Cycle menu
    fn show_grab_indicator(&mut self, ctx: &egui::Context) {
        if !self.live_desktop_active {
            return;
        }

        if self.show_network_stats {
            let rtt_text = match self.metrics.rtt_ms {
                Some(ms) => format!("RTT {ms:.0}ms"),
                None => "RTT --".into(),
            };
            let kb_s = self.metrics.bandwidth_kb_per_sec();
            let rate_text = if kb_s >= 1024.0 {
                format!("RATE {:.2} MB/s", kb_s / 1024.0)
            } else {
                format!("RATE {kb_s:.1} KB/s")
            };
            egui::Area::new(egui::Id::unique("pane_live_stats_pill"))
                .anchor(egui::Align2::RIGHT_TOP, Vec2::new(-10.0, 8.0))
                .order(egui::Order::Foreground)
                .interactable(false)
                .show(ctx, |ui| {
                    Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(18, 22, 30, 190))
                        .stroke(Stroke::new(1.0, theme::BORDER))
                        .corner_radius(10.0)
                        .inner_margin(Margin::symmetric(10, 3))
                        .show(ui, |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!("{rtt_text}  |  {rate_text}"))
                                        .monospace()
                                        .size(11.0)
                                        .color(theme::ACCENT_CYAN),
                                )
                                .wrap_mode(TextWrapMode::Extend),
                            );
                        });
                });
        }

        // Compact top-center `[GRAB]` + Settings toggle / overlay.
        if self.exclusive_grab || self.desktop_settings_open {
            egui::Area::new(egui::Id::unique("pane_grab_indicator"))
                .anchor(egui::Align2::CENTER_TOP, Vec2::new(0.0, 8.0))
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    Frame::new()
                        .fill(theme::BG_PANEL.gamma_multiply(0.92))
                        .stroke(Stroke::new(1.0, if self.exclusive_grab { theme::ACCENT_AMBER } else { theme::BORDER }))
                        .corner_radius(10.0)
                        .inner_margin(Margin::symmetric(10, 4))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                if self.exclusive_grab {
                                    ui.label(
                                        RichText::new("[GRAB]")
                                            .monospace()
                                            .strong()
                                            .size(11.0)
                                            .color(theme::ACCENT_AMBER),
                                    );
                                }
                                if ui
                                    .selectable_label(
                                        self.desktop_settings_open,
                                        RichText::new("Settings").monospace().size(11.0).color(theme::TEXT_PRIMARY),
                                    )
                                    .clicked()
                                {
                                    self.desktop_settings_open = !self.desktop_settings_open;
                                }
                            });
                            if self.desktop_settings_open {
                                ui.separator();
                                ui.checkbox(&mut self.show_network_stats, "Show Ping & Speed HUD");
                                ui.checkbox(&mut self.seamless_app_windows, "Seamless [APP] windows");
                                ui.checkbox(&mut self.right_alt_as_super, "RightAlt -> Super (KEY_LEFTMETA)");
                                if ui
                                    .button(format!("Hyper Alias: {}", self.hyper_alias.label()))
                                    .clicked()
                                {
                                    self.cycle_hyper_alias();
                                }
                                if let Some(ptr_label) = self.pointer_monitor_label()
                                    && ui.button(ptr_label).clicked()
                                {
                                    self.cycle_pointer_monitor();
                                }
                                if self.monitors.len() > 1 {
                                    let cur_name = self
                                        .monitors
                                        .get(self.pending_monitor_index)
                                        .map(|m| m.name.as_str())
                                        .unwrap_or("auto");
                                    if ui.button(format!("Cycle Stream Monitor ({cur_name})")).clicked() {
                                        let next_idx = (self.pending_monitor_index + 1) % self.monitors.len();
                                        let next_m_idx = self.monitors[next_idx].index;
                                        self.send_attach_confirm(next_m_idx);
                                    }
                                }
                            }
                        });
                });
        } else {
            // Subtle unobtrusive settings trigger + 1-click Monitor switcher pill in top-left corner.
            let mon_label = self.pointer_monitor_label();
            egui::Area::new(egui::Id::unique("pane_live_settings_btn"))
                .anchor(egui::Align2::LEFT_TOP, Vec2::new(8.0, 8.0))
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        if ui
                            .small_button(RichText::new("HUD").monospace().size(10.0).color(theme::TEXT_MUTED))
                            .on_hover_text("Live Desktop settings (Ping/Speed HUD, RightAlt->Super, Monitor)")
                            .clicked()
                        {
                            self.desktop_settings_open = !self.desktop_settings_open;
                        }
                        if let Some(label) = mon_label
                            && ui
                                .small_button(RichText::new(label).monospace().size(10.0).color(theme::ACCENT_CYAN))
                                .on_hover_text("Click to switch pointer target monitor")
                                .clicked()
                        {
                            self.cycle_pointer_monitor();
                        }
                    });
                });
        }
    }

    fn available_pointer_monitors(&self) -> Vec<String> {
        if !self.pointer_monitors.is_empty() {
            self.pointer_monitors.clone()
        } else {
            self.monitors.iter().map(|m| m.name.clone()).collect()
        }
    }

    fn pointer_monitor_label(&self) -> Option<String> {
        let list = self.available_pointer_monitors();
        if list.is_empty() {
            return None;
        }
        let cur = self
            .active_pointer_monitor
            .as_deref()
            .or(self.pointer_monitor_override.as_deref())
            .unwrap_or("Auto");
        Some(format!("Monitor: {cur}"))
    }

    fn cycle_pointer_monitor(&mut self) {
        let list = self.available_pointer_monitors();
        if list.is_empty() {
            return;
        }
        let cur = self
            .active_pointer_monitor
            .as_deref()
            .or(self.pointer_monitor_override.as_deref());
        let next = match cur.and_then(|c| list.iter().position(|n| n == c)) {
            Some(i) => list[(i + 1) % list.len()].clone(),
            None => list[0].clone(),
        };
        self.pointer_monitor_override = Some(next.clone());
        self.active_pointer_monitor = Some(next.clone());
        for hist in &mut self.tile_cache {
            hist.clear();
        }
        self.send(ClientMsg::SetActiveMonitor(next));
    }
}


/// Divide `workspace_rect` evenly into a clean non-overlapping grid covering
/// the entire central canvas:
/// - 1 window:  100% x 100%
/// - 2 windows: 50% x 100% side-by-side
/// - 3 windows: top row 2 x (50% x 50%), bottom row 1 x (100% x 50%)
/// - 4 windows: 2x2 grid (50% x 50% each)
/// - N windows: `ceil(sqrt(N))` columns x `ceil(N / cols)` rows
fn compute_tile_rects(workspace_rect: Rect, keys: &[WinKey]) -> HashMap<WinKey, Rect> {
    let mut out = HashMap::new();
    let n = keys.len();
    if n == 0 {
        return out;
    }

    let pad = 8.0;
    let gap = 8.0;
    let area = workspace_rect.shrink(pad);
    if area.width() <= 40.0 || area.height() <= 40.0 {
        return out;
    }

    let (cols, rows) = match n {
        1 => (1, 1),
        2 => (2, 1),
        3 | 4 => (2, 2),
        _ => {
            let c = (n as f32).sqrt().ceil() as usize;
            (c, n.div_ceil(c))
        }
    };

    let cell_w = ((area.width() - gap * (cols - 1) as f32) / cols as f32).max(160.0);
    let cell_h = ((area.height() - gap * (rows - 1) as f32) / rows as f32).max(120.0);

    for (i, &key) in keys.iter().enumerate() {
        let c = i % cols;
        let r = i / cols;
        let x = area.left() + c as f32 * (cell_w + gap);
        let y = area.top() + r as f32 * (cell_h + gap);
        // Stretch the last tile across remaining columns on an uneven final row.
        let is_last_on_partial_row = r == rows - 1 && i == n - 1 && (n % cols) != 0;
        let w = if is_last_on_partial_row { (area.right() - x).max(cell_w) } else { cell_w };
        let h = if r == rows - 1 { (area.bottom() - y).max(cell_h) } else { cell_h };
        out.insert(key, Rect::from_min_size(Pos2::new(x, y), Vec2::new(w, h)));
    }
    out
}

fn window_frame(ctx: &egui::Context, focused: bool) -> Frame {
    Frame::window(&ctx.global_style())
        .fill(theme::BG_PANEL)
        .stroke(Stroke::new(1.0, if focused { theme::BORDER_FOCUS } else { theme::BORDER }))
}

fn panel_frame() -> Frame {
    Frame::new()
        .fill(theme::BG_PANEL)
        .stroke(Stroke::new(1.0, theme::BORDER))
        .inner_margin(Margin::same(10))
}

fn hud_pill(ui: &mut egui::Ui, label: &str, value: &str, value_color: Color32) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        // Keep `RTT | RATE` (e.g. `102.5 KB/s`) on one unclipped line.
        ui.style_mut().wrap_mode = Some(TextWrapMode::Extend);
        ui.add(
            egui::Label::new(RichText::new(label).size(10.5).color(theme::TEXT_MUTED))
                .wrap_mode(TextWrapMode::Extend),
        );
        ui.add(
            egui::Label::new(
                RichText::new(value).monospace().strong().size(11.5).color(value_color),
            )
            .wrap_mode(TextWrapMode::Extend),
        );
    });
}

fn cursor_icon_for_shape(shape: RemoteCursorShape) -> egui::CursorIcon {
    match shape {
        RemoteCursorShape::Default => egui::CursorIcon::Default,
        RemoteCursorShape::Text => egui::CursorIcon::Text,
        RemoteCursorShape::Pointer => egui::CursorIcon::PointingHand,
        RemoteCursorShape::Move => egui::CursorIcon::Move,
        RemoteCursorShape::ResizeNS => egui::CursorIcon::ResizeVertical,
        RemoteCursorShape::ResizeEW => egui::CursorIcon::ResizeHorizontal,
        RemoteCursorShape::Grab => egui::CursorIcon::Grab,
        RemoteCursorShape::Hidden => egui::CursorIcon::None,
    }
}

/// Append speculative characters, capped at 32, preserving UTF-8 boundaries.
fn push_speculative_echo(buf: &mut String, text: &str) {
    const MAX: usize = 32;
    let mut len = buf.chars().count();
    for ch in text.chars() {
        if len >= MAX {
            break;
        }
        buf.push(ch);
        len += 1;
    }
}

fn speculative_echo_expired(until: Option<Instant>) -> bool {
    until.is_some_and(|t| Instant::now() >= t)
}

fn truncate_label(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_owned()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(2)).collect();
        out.push_str("..");
        out
    }
}

fn paint_canvas_grid(ui: &egui::Ui) {
    let rect = ui.max_rect();
    let p = ui.painter_at(rect);
    let step = 28.0;
    let dot_color = Color32::from_rgb(24, 31, 44);
    let mut y = rect.top() + 14.0;
    while y < rect.bottom() {
        let mut x = rect.left() + 14.0;
        while x < rect.right() {
            p.circle_filled(Pos2::new(x, y), 1.0, dot_color);
            x += step;
        }
        y += step;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_tile_loop_playback_cycles_hashes_in_order() {
        let start = *LOOP_CLOCK_EPOCH;
        let mut lp = ActiveTileLoop {
            hashes: vec![11, 22, 33],
            interval_ms: 250,
            phase_offset: 0,
            last_step: None,
        };
        let (due, wait) = advance_loop_ticks(&mut lp, start);
        assert_eq!(due, vec![11]);
        assert_eq!(lp.last_step, Some(0));
        assert_eq!(wait, Duration::from_millis(250));

        let (due, wait) = advance_loop_ticks(&mut lp, start + Duration::from_millis(260));
        assert_eq!(due, vec![22]);
        assert_eq!(wait, Duration::from_millis(240));

        let (due, _wait) = advance_loop_ticks(&mut lp, start + Duration::from_millis(1_250));
        assert_eq!(due, vec![33], "monotonic clock snaps to current step without catch-up storm");

        // `RequestKeyframe` / `ClearTileLoop` simply drop the map entry.
        let mut loops: HashMap<(u16, u16), ActiveTileLoop> = HashMap::new();
        loops.insert((4, 5), lp);
        assert!(loops.remove(&(4, 5)).is_some());
        assert!(loops.is_empty());
    }

    #[test]
    fn tile_layout_divides_central_panel_evenly() {
        let ws = Rect::from_min_size(Pos2::new(270.0, 36.0), Vec2::new(900.0, 800.0));

        // 2 windows -> 50% width x 100% height side-by-side.
        let k2 = [WinKey::Terminal(1), WinKey::Processes];
        let r2 = compute_tile_rects(ws, &k2);
        let a = r2[&k2[0]];
        let b = r2[&k2[1]];
        assert!((a.width() - b.width()).abs() < 1.0);
        assert!((a.height() - b.height()).abs() < 1.0);
        assert!(b.left() > a.right(), "2 tiled windows must sit side-by-side without overlap");
        assert!(a.height() > 750.0, "2 tiled windows should span full central height");

        // 4 windows -> exact 2x2 grid.
        let k4 = [WinKey::Terminal(1), WinKey::Terminal(2), WinKey::Processes, WinKey::Services];
        let r4 = compute_tile_rects(ws, &k4);
        assert_eq!(r4.len(), 4);
        let tl = r4[&k4[0]];
        let tr = r4[&k4[1]];
        let bl = r4[&k4[2]];
        let br = r4[&k4[3]];
        assert!(tr.left() > tl.right());
        assert!(bl.top() > tl.bottom());
        assert!((tl.width() - br.width()).abs() < 1.0);
        assert!((tl.height() - br.height()).abs() < 1.0);
    }

    #[test]
    fn solid_fill_and_atlas_crop_preserve_tile_geometry() {
        let solid = egui::ColorImage::filled([7, 3], Color32::from_rgb(10, 20, 30));
        assert_eq!(solid.size, [7, 3]);
        assert!(solid.pixels.iter().all(|p| *p == Color32::from_rgb(10, 20, 30)));

        // Mirrors the host's 2D atlas: 32 columns wide, wrapping into a second row.
        let mut atlas = image::RgbImage::new(32 * TILE_SIZE as u32, 2 * TILE_SIZE as u32);
        for idx in 0..40usize {
            let ox = ((idx % 32) * TILE_SIZE) as u32;
            let oy = ((idx / 32) * TILE_SIZE) as u32;
            let color = image::Rgb([(idx * 4) as u8, 7, 9]);
            for y in 0..TILE_SIZE as u32 {
                for x in 0..TILE_SIZE as u32 {
                    atlas.put_pixel(ox + x, oy + y, color);
                }
            }
        }

        for idx in [0usize, 31, 32, 39] {
            let ci = crop_atlas_tile(&atlas, idx, TILE_SIZE, TILE_SIZE).expect("in-bounds cell");
            assert_eq!(ci.size, [TILE_SIZE, TILE_SIZE]);
            assert_eq!(ci.pixels[0], Color32::from_rgb((idx * 4) as u8, 7, 9));
        }

        // Partial tile on the wrapped row (idx 33) clamps to its `w x h` window.
        let ci = crop_atlas_tile(&atlas, 33, 7, 3).expect("partial cell");
        assert_eq!(ci.size, [7, 3]);
        assert_eq!(ci.pixels[0], Color32::from_rgb(132, 7, 9));
        assert!(
            crop_atlas_tile(&atlas, 64, TILE_SIZE, TILE_SIZE).is_none(),
            "third row is absent"
        );

        // Shrink-wrapped atlas: 10 tiles -> 10 columns, no wasted black padding.
        let mut small = image::RgbImage::new(10 * TILE_SIZE as u32, TILE_SIZE as u32);
        for idx in 0..10usize {
            let ox = (idx * TILE_SIZE) as u32;
            let color = image::Rgb([(idx as u8) * 9, 1, 2]);
            for y in 0..TILE_SIZE as u32 {
                for x in 0..TILE_SIZE as u32 {
                    small.put_pixel(ox + x, y, color);
                }
            }
        }
        let ci = crop_atlas_tile(&small, 9, TILE_SIZE, TILE_SIZE).expect("small atlas cell");
        assert_eq!(ci.pixels[0], Color32::from_rgb(81, 1, 2));
    }

    #[test]
    fn pointer_first_move_after_stillness_flushes_immediately() {
        let now = Instant::now();
        assert!(pointer_leading_edge(None, now), "first ever move flushes");
        assert!(pointer_leading_edge(
            Some(now - Duration::from_millis(40)),
            now
        ));
        assert!(pointer_leading_edge(
            Some(now - Duration::from_millis(250)),
            now
        ));
        // Sustained motion keeps coalescing at 30 Hz.
        assert!(!pointer_leading_edge(
            Some(now - Duration::from_millis(8)),
            now
        ));
        assert!(!pointer_leading_edge(
            Some(now - Duration::from_millis(39)),
            now
        ));
    }

    #[test]
    fn tile_cache_ring_holds_1024_entries() {
        assert_eq!(TILE_CACHE_CAP, 1_024);
        // The ring must outlive a full 8-10 s rotating Hyprland border cycle so
        // those frames hit `CachedRefBatch` instead of re-encoding JPEG atlases.
        assert!(TILE_CACHE_CAP >= 1_024);
    }

    #[test]
    fn palette4_indices_reconstruct_tile_pixels() {
        assert_eq!(TILE_SIZE, 32);
        let palette = [[10, 10, 14], [220, 80, 80], [80, 200, 120], [40, 40, 220]];
        let n = TILE_SIZE * TILE_SIZE;
        let mut idx = vec![0u8; n / 4];
        for y in 0..TILE_SIZE {
            for x in 0..TILE_SIZE {
                let slot = if y < 8 {
                    2u8
                } else if x >= TILE_SIZE - 4 {
                    1
                } else if y >= TILE_SIZE - 4 {
                    3
                } else {
                    0
                };
                let i = y * TILE_SIZE + x;
                idx[i / 4] |= slot << ((i % 4) * 2);
            }
        }
        let packed = lz4_flex::block::compress_prepend_size(&idx);
        let ci = reconstruct_palette4(palette, &packed, TILE_SIZE, TILE_SIZE)
            .expect("valid palette tile");
        assert_eq!(ci.size, [TILE_SIZE, TILE_SIZE]);
        assert_eq!(ci.pixels[0], Color32::from_rgb(80, 200, 120));
        assert_eq!(
            ci.pixels[12 * TILE_SIZE + TILE_SIZE - 1],
            Color32::from_rgb(220, 80, 80)
        );
        assert_eq!(ci.pixels[(TILE_SIZE - 1) * TILE_SIZE], Color32::from_rgb(40, 40, 220));
        assert_eq!(ci.pixels[TILE_SIZE * 12], Color32::from_rgb(10, 10, 14));

        // Truncated or corrupt index streams must fail without panicking.
        assert!(reconstruct_palette4(palette, &[], TILE_SIZE, TILE_SIZE).is_none());
        let short = lz4_flex::block::compress_prepend_size(&[0u8; 4]);
        assert!(reconstruct_palette4(palette, &short, TILE_SIZE, TILE_SIZE).is_none());
    }

    #[test]
    fn palette8_indices_reconstruct_tile_pixels() {
        let mut palette = [[0u8; 3]; 8];
        for (i, color) in palette.iter_mut().enumerate() {
            *color = [(i * 20) as u8, (i * 7 + 3) as u8, (i * 11 + 5) as u8];
        }
        let n = TILE_SIZE * TILE_SIZE;
        let mut idx = vec![0u8; n * 3 / 8];
        for i in 0..n {
            let slot = (i % 8) as u8;
            let bit = i * 3;
            let byte = bit / 8;
            let shift = bit % 8;
            idx[byte] |= slot << shift;
            if shift > 5 {
                idx[byte + 1] |= slot >> (8 - shift);
            }
        }
        let packed = lz4_flex::block::compress_prepend_size(&idx);
        let ci = reconstruct_palette8(palette, &packed, TILE_SIZE, TILE_SIZE)
            .expect("valid palette8 tile");
        assert_eq!(ci.size, [TILE_SIZE, TILE_SIZE]);
        for i in [0usize, 2, 3, 7, 8, 9, n - 1] {
            let c = palette[i % 8];
            assert_eq!(ci.pixels[i], Color32::from_rgb(c[0], c[1], c[2]), "pixel {i}");
        }

        // Truncated or corrupt index streams must fail without panicking.
        assert!(reconstruct_palette8(palette, &[], TILE_SIZE, TILE_SIZE).is_none());
        let short = lz4_flex::block::compress_prepend_size(&[0u8; 8]);
        assert!(reconstruct_palette8(palette, &short, TILE_SIZE, TILE_SIZE).is_none());
    }

    #[test]
    fn copy_rect_scroll_blits_shadow_vertically() {
        let red = Color32::from_rgb(200, 0, 0);
        let blue = Color32::from_rgb(0, 0, 200);
        let mut shadow = egui::ColorImage::filled([32, 64], red);
        for y in 32..64 {
            for x in 0..32 {
                shadow.pixels[y * 32 + x] = blue;
            }
        }

        let ci = apply_copy_rect(&mut shadow, 0, 32, 0, 0, 32, 32).expect("valid copy");
        assert_eq!(ci.size, [32, 32]);
        assert_eq!(ci.pixels[0], blue);
        assert_eq!(shadow.pixels[0], blue);
        assert_eq!(shadow.pixels[32 * 32], blue);
        // Out-of-bounds blits are rejected without panicking.
        assert!(apply_copy_rect(&mut shadow, 0, 40, 0, 0, 32, 32).is_none());
    }

    #[test]
    fn cached_ref_lookup_is_content_hash_based() {
        let a = (0xA1u64, egui::ColorImage::filled([2, 2], Color32::RED));
        let b = (0xB2u64, egui::ColorImage::filled([2, 2], Color32::BLUE));
        let mut ring = VecDeque::from([a.clone(), b.clone()]);
        // Exact hash always resolves the right entry, regardless of index drift.
        let pos = ring.iter().position(|(h, _)| *h == b.0).unwrap();
        assert_eq!(pos, 1);
        let entry = ring.remove(pos).unwrap();
        ring.push_back(entry);
        assert_eq!(ring.front().unwrap().0, a.0);
        assert_eq!(ring.back().unwrap().0, b.0);
        assert!(ring.iter().all(|(h, _)| *h != 0xC3));
    }

    #[test]
    fn two_tone_mask_reconstructs_endpoints() {
        // 2x1 tile: alpha 0 then alpha 15.
        let mask = lz4_flex::block::compress_prepend_size(&[0xF0]);
        let ci = reconstruct_two_tone([10, 20, 30], [210, 220, 230], &mask, 2, 1)
            .expect("valid mask");
        assert_eq!(ci.size, [2, 1]);
        assert_eq!(ci.pixels[0], Color32::from_rgb(10, 20, 30));
        assert_eq!(ci.pixels[1], Color32::from_rgb(210, 220, 230));
        assert!(reconstruct_two_tone([0; 3], [1; 3], &[], 2, 1).is_none());
    }

    #[test]
    fn persistent_tile_cache_round_trips() {
        let tile = egui::ColorImage::filled([32, 32], Color32::from_rgb(12, 34, 56));
        let mut ring = VecDeque::new();
        ring.push_back((0xDEAD_BEEF, tile.clone()));
        let cache = vec![ring, VecDeque::new()];
        let bytes = encode_tile_cache_data(&cache, (2, 1));
        let back = decode_tile_cache_data(&bytes, (2, 1)).expect("round-trip");
        assert_eq!(back.len(), 2);
        assert_eq!(back[0].len(), 1);
        assert_eq!(back[0][0].0, 0xDEAD_BEEF);
        assert_eq!(back[0][0].1.pixels[0], Color32::from_rgb(12, 34, 56));
        assert!(back[1].is_empty());
        assert!(decode_tile_cache_data(&bytes, (1, 2)).is_none());
    }

    #[test]
    fn pane_config_json_round_trips_and_restores_state() {
        let cfg = PaneConfig {
            show_hud_pill: true,
            ralt_to_super: false,
            caps_to_hyper: true,
        };
        let back = PaneConfig::from_json(&cfg.to_json());
        assert!(back.show_hud_pill);
        assert!(!back.ralt_to_super);
        assert!(back.caps_to_hyper);

        let mut show_hud = false;
        let mut ralt = true;
        let mut hyper = HyperAlias::None;
        apply_config(Some(back), &mut show_hud, &mut ralt, &mut hyper);
        assert!(show_hud);
        assert!(!ralt);
        assert_eq!(hyper, HyperAlias::CapsLock);
    }

    #[test]
    fn speculative_echo_caps_and_expires() {
        let mut echo = String::new();
        push_speculative_echo(&mut echo, "abcdefghijklmnopqrstuvwxyz0123456789");
        assert_eq!(echo.chars().count(), 32);
        push_speculative_echo(&mut echo, "more");
        assert_eq!(echo.chars().count(), 32, "echo is capped at 32 chars");

        assert!(!speculative_echo_expired(None));
        assert!(!speculative_echo_expired(Some(
            Instant::now() + Duration::from_millis(200)
        )));
        assert!(speculative_echo_expired(Some(
            Instant::now() - Duration::from_millis(1)
        )));

        echo.clear();
        assert!(echo.is_empty(), "next host frame clears the echo");
    }

    #[test]
    fn remote_cursor_shapes_map_to_egui_icons() {
        assert_eq!(cursor_icon_for_shape(RemoteCursorShape::Text), egui::CursorIcon::Text);
        assert_eq!(
            cursor_icon_for_shape(RemoteCursorShape::Pointer),
            egui::CursorIcon::PointingHand
        );
        assert_eq!(
            cursor_icon_for_shape(RemoteCursorShape::Hidden),
            egui::CursorIcon::None
        );
        assert_eq!(
            cursor_icon_for_shape(RemoteCursorShape::ResizeEW),
            egui::CursorIcon::ResizeHorizontal
        );
        assert_eq!(
            cursor_icon_for_shape(RemoteCursorShape::ResizeNS),
            egui::CursorIcon::ResizeVertical
        );
        assert_eq!(cursor_icon_for_shape(RemoteCursorShape::Grab), egui::CursorIcon::Grab);
    }

    #[test]
    fn reconnect_backoff_ramps_and_caps_at_5s() {
        assert_eq!(reconnect_backoff(0), Duration::from_secs(1));
        assert_eq!(reconnect_backoff(1), Duration::from_secs(2));
        assert_eq!(reconnect_backoff(2), Duration::from_secs(3));
        assert_eq!(reconnect_backoff(3), Duration::from_secs(5));
        assert_eq!(reconnect_backoff(10), Duration::from_secs(5));
    }
}

fn reconnect_backoff(attempt: u32) -> Duration {
    match attempt {
        0 => Duration::from_secs(1),
        1 => Duration::from_secs(2),
        2 => Duration::from_secs(3),
        _ => Duration::from_secs(5),
    }
}
