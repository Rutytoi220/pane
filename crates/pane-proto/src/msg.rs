//! Strongly typed protocol messages.
//!
//! `ClientMsg` flows client → host (over the child's / ssh's stdin),
//! `HostMsg` flows host → client (over stdout). Both are serialized with
//! `postcard` and wrapped in a [`crate::frame`] envelope.

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::diff::DirtyRow;

/// Bumped whenever the wire format changes (`4`: 32x32 grid + batched refs +
/// 4-color palette tiles).
pub const PROTOCOL_VERSION: u16 = 4;

/// Capability bitmask negotiated during the `Hello` handshake.
pub type Caps = u64;

pub const CAP_FRAME_ACK: u64 = 1 << 0;
pub const CAP_HYPER_MOD: u64 = 1 << 1;
pub const CAP_TILE_SOLID: u64 = 1 << 2;
pub const CAP_TILE_ATLAS_JPEG: u64 = 1 << 3;
pub const CAP_TILE_COMPACT_REF: u64 = 1 << 4;
pub const CAP_TILE_COPY_RECT: u64 = 1 << 5;
pub const CAP_TILE_TWO_TONE: u64 = 1 << 6;
pub const CAP_REPEAT_FRAME: u64 = 1 << 7;
pub const CAP_TILE_GLOBAL_CACHE: u64 = 1 << 8;
/// Batched `TileOp::CachedRefBatch` cache hits (10 bytes per hit).
pub const CAP_TILE_BATCH_REF: u64 = 1 << 9;
/// 4-color LZ4 `TileOp::Palette4` tiles for syntax-highlighted text.
pub const CAP_TILE_PALETTE4: u64 = 1 << 10;
/// 8-color LZ4 `TileOp::Palette8` tiles for richer syntax highlighting.
pub const CAP_TILE_PALETTE8: u64 = 1 << 11;
/// Autonomous client-side tile loops (`TileOp::SetTileLoop` / `ClearTileLoop`).
pub const CAP_TILE_LOOP: u64 = 1 << 12;
pub const CAP_ALL: u64 = CAP_FRAME_ACK
    | CAP_HYPER_MOD
    | CAP_TILE_SOLID
    | CAP_TILE_ATLAS_JPEG
    | CAP_TILE_COMPACT_REF
    | CAP_TILE_COPY_RECT
    | CAP_TILE_TWO_TONE
    | CAP_REPEAT_FRAME
    | CAP_TILE_GLOBAL_CACHE
    | CAP_TILE_BATCH_REF
    | CAP_TILE_PALETTE4
    | CAP_TILE_PALETTE8
    | CAP_TILE_LOOP;

/// Capabilities understood by clients predating the `Hello` capability handshake.
pub const CAP_LEGACY: u64 = CAP_FRAME_ACK | CAP_HYPER_MOD;

/// Intersection of what both peers support (`CAP_ALL` masked by the peer's caps).
pub const fn negotiate_caps(peer_caps: Caps) -> Caps {
    CAP_ALL & peer_caps
}

/// True when the negotiated capability set enables `flag`.
pub const fn has_cap(caps: Caps, flag: u64) -> bool {
    caps & flag != 0
}

/// Messages sent from the local GPU client to the remote headless host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ClientMsg {
    /// First message on the wire. The host replies with [`HostMsg::Hello`] +
    /// [`HostMsg::Welcome`].
    Hello { proto_version: u16, caps: Caps, client_version: String },
    /// Latency probe; echoed back verbatim as [`HostMsg::Pong`].
    Ping { timestamp_micros: u64 },

    /// Spawn a new interactive shell on a fresh PTY.
    OpenTerminal { term_id: u32, cols: u16, rows: u16 },
    /// Raw keyboard / paste bytes destined for the PTY.
    TermInput { term_id: u32, data: Vec<u8> },
    /// The client-side viewport changed size.
    TermResize { term_id: u32, cols: u16, rows: u16 },
    /// Scroll the host-side scrollback viewport (positive = further back in history).
    TermScroll { term_id: u32, delta: i32 },
    /// Kill the shell and release the PTY.
    CloseTerminal { term_id: u32 },

    /// List a remote directory. An empty path or `~` means the host user's home.
    ListDir { req_id: u64, path: String },
    /// Stream a remote file back in [`crate::FILE_CHUNK_SIZE`] chunks.
    DownloadFile { req_id: u64, path: String },
    /// Read up to [`crate::MAX_TEXT_PREVIEW_BYTES`] of a remote UTF-8 text file for preview.
    ReadTextFile { req_id: u64, path: String },
    /// Save edited UTF-8 text back to a remote file.
    WriteTextFile { req_id: u64, path: String, content: String },

    /// Request a snapshot of top running processes on the remote host.
    ListProcesses { req_id: u64 },
    /// Send a POSIX signal (e.g. `15` = SIGTERM, `9` = SIGKILL) to a remote PID.
    KillProcess { req_id: u64, pid: u32, signal: i32 },

    /// Query running systemd services and Docker containers on the remote host.
    ListServices { req_id: u64 },
    /// Restart, stop, or start a systemd service unit.
    ControlService { req_id: u64, name: String, action: ServiceAction },
    /// Restart, stop, or start a Docker container by ID or name.
    ControlContainer { req_id: u64, id: String, action: ServiceAction },

    /// Launch a remote X11 GUI application inside the headless Xvfb bridge.
    LaunchGuiApp { req_id: u64, command: String },
    /// Move pointer relative to a streamed GUI window's top-left corner.
    GuiMouseMove { win_id: u32, x: i16, y: i16 },
    /// Press or release a mouse button (`1`=left, `2`=middle, `3`=right).
    GuiMouseButton { win_id: u32, button: u8, pressed: bool, x: i16, y: i16 },
    /// Scroll wheel event (`delta_y > 0` = scroll up / button 4, `< 0` = down / button 5).
    GuiScroll { win_id: u32, delta_y: i16, x: i16, y: i16 },
    /// Key press or release identified by X11 keysym (`super_mod` = Super/Meta, `hyper_mod` = Hyper/Mod3).
    GuiKey { win_id: u32, keysym: u32, pressed: bool, super_mod: bool, hyper_mod: bool },
    /// Request closing a streamed GUI window (`WM_DELETE_WINDOW` / destroy).
    CloseGuiWindow { win_id: u32 },
    /// Pause or resume XDamage capture (e.g. when switching virtual workspaces).
    SetGuiWindowActive { win_id: u32, active: bool },
    /// Request the host enumerate its connected monitors (before attaching).
    ListMonitors { req_id: u64 },
    /// Attach to the host's live X11/Xwayland root display (`:0`/`:1`, or fallback `Xvfb :99`).
    AttachDesktop { req_id: u64, monitor_index: Option<u32>, monitor_name: Option<String> },
    /// Notify the host of the client's desktop viewport size hint.
    ResizeDesktopView { win_id: u32, width: u16, height: u16 },
    /// Acknowledge receipt of a desktop frame for in-flight credit flow control.
    FrameAck { frame_id: u64 },
    /// Switch the active monitor (both video output and pointer target) by connector name.
    SetActiveMonitor(String),
    /// Report missed `CachedRef` tile coordinates so the host re-sends `TileOp::Pixels`.
    TileCacheMiss { tiles: Vec<(u16, u16)> },
    /// Force a clean full-screen keyframe (host clears its pattern ring).
    RequestKeyframe,
    /// Local viewport focus changed; an unfocused `pane` window pauses capture.
    WindowFocus { focused: bool },
}

/// Messages sent from the remote headless host to the local GPU client.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum HostMsg {
    /// Handshake reply describing the remote machine.
    Welcome {
        protocol_version: u32,
        hostname: String,
        os_info: String,
        cpu_cores: u32,
        total_mem_mb: u64,
        home_dir: String,
    },
    /// Echo of [`ClientMsg::Ping`].
    Pong { timestamp_micros: u64 },

    /// Retained-mode terminal update: only rows whose text or attributes
    /// changed since the previous tick are included.
    TermDiff {
        term_id: u32,
        /// Current grid width in cells.
        screen_cols: u16,
        /// Current grid height in rows. Rows `>= screen_rows` must be dropped by the client.
        screen_rows: u16,
        cursor_row: u16,
        cursor_col: u16,
        cursor_visible: bool,
        /// DECCKM: arrow keys should be sent as `ESC O x` instead of `ESC [ x`.
        app_cursor: bool,
        /// Bracketed paste mode requested by the remote application.
        bracketed_paste: bool,
        /// How many rows the viewport is scrolled back into history (0 = live).
        scrollback: u32,
        rows: Vec<DirtyRow>,
    },
    /// The terminal's window title changed (OSC 0/2).
    TermTitle { term_id: u32, title: String },
    /// The shell exited or the PTY was closed.
    TermClosed { term_id: u32, exit_code: Option<u32> },

    /// Reply to [`ClientMsg::ListDir`]. `path` is the canonical absolute path.
    DirListing { req_id: u64, path: String, entries: Vec<DirEntry> },
    /// One chunk of a file requested with [`ClientMsg::DownloadFile`].
    FileChunk { req_id: u64, offset: u64, total_size: u64, data: Vec<u8>, eof: bool },

    /// Periodic (1 Hz) system telemetry.
    TelemetryUpdate {
        cpu_percent: f32,
        mem_used_mb: u64,
        load_avg: [f32; 3],
        /// Per-core utilisation, 0..=100.
        per_core: Vec<f32>,
        uptime_secs: u64,
    },

    /// A request failed. `req_id` refers to the originating request, if any.
    Error { req_id: Option<u64>, message: String },

    /// Reply to [`ClientMsg::ReadTextFile`].
    TextFileContent { req_id: u64, path: String, content: String, truncated: bool },
    /// Reply to [`ClientMsg::WriteTextFile`].
    WriteFileResult { req_id: u64, path: String, ok: bool, error: Option<String> },
    /// Reply to [`ClientMsg::ListProcesses`].
    ProcessList { req_id: u64, processes: Vec<ProcessInfo> },
    /// Reply to [`ClientMsg::ListServices`].
    ServiceSnapshot {
        req_id: u64,
        services: Vec<ServiceInfo>,
        containers: Vec<ContainerInfo>,
        systemd_available: bool,
        docker_available: bool,
    },
    /// Reply to [`ClientMsg::ControlService`] or [`ClientMsg::ControlContainer`].
    ControlResult { req_id: u64, target: String, ok: bool, message: String },

    /// Available monitors on the remote host (reply to `ListMonitors`).
    MonitorList { req_id: u64, monitors: Vec<MonitorInfo> },
    /// A top-level GUI window was mapped on the host's headless Xvfb server.
    GuiWindowOpened { win_id: u32, title: String, width: u16, height: u16 },
    /// A streamed GUI window changed dimensions.
    GuiWindowResized { win_id: u32, width: u16, height: u16 },
    /// LZ4-compressed RGBA pixel patch for a damaged sub-rectangle of a GUI window.
    GuiWindowDamage { win_id: u32, frame_id: u64, x: u16, y: u16, width: u16, height: u16, rgba_lz4: Vec<u8> },
    /// JPEG-encoded pixel patch (or full frame) for a streamed desktop / GUI window.
    GuiFrameJpeg { win_id: u32, frame_id: u64, x: u16, y: u16, width: u16, height: u16, jpeg: Vec<u8> },
    /// Batched 16x16 dirty-tile update for Live Desktop.
    ///
    /// New dirty tiles that are not solid colors are packed left-to-right into a
    /// single 2D `JPEG` atlas (`atlas_jpeg`), avoiding per-tile JPEG header
    /// overhead. Text glyphs and cursors fit one tile and travel as
    /// `TileOp::TwoTone` instead.
    GuiTileFrame {
        frame_id: u64,
        screen_w: u32,
        screen_h: u32,
        ops: Vec<TileOp>,
        /// `(tile_x, tile_y, hash)` for each new dirty tile in strip order.
        atlas_tiles: Vec<(u16, u16, u64)>,
        /// Single JPEG encoding of all `atlas_tiles`, wrapped into a 2D atlas grid.
        /// Empty when `atlas_tiles` is empty.
        atlas_jpeg: Vec<u8>,
    },
    /// A streamed GUI window was unmapped or destroyed.
    GuiWindowClosed { win_id: u32 },
    /// Active target monitor name for Wayland virtual pointer scoping (`None` if unscoped).
    TargetMonitorChanged { monitor_name: Option<String> },
    /// Available monitor names and currently active pointer monitor on Live Desktop attach/switch.
    PointerMonitors { monitors: Vec<String>, active: Option<String> },
    /// Capability handshake sent immediately on connect (appended last to keep
    /// earlier variant indices stable).
    Hello { proto_version: u16, caps: Caps, host_version: String },
    /// Host-side hovered cursor shape for zero-latency local hardware cursor.
    CursorShape { shape: RemoteCursorShape },
    /// Replay a whole recent frame from the client's 32-entry LTR ring.
    RepeatFrame { slot: u8 },
    /// Live host-tracked text caret hint for zero-latency inline predictive echo.
    CaretHint {
        seq: u64,
        x: u16,
        y: u16,
        cell_w: u16,
        line_h: u16,
        fg_rgb: [u8; 3],
        bg_rgb: [u8; 3],
    },
}

/// Host cursor shape mirrored by the local client cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RemoteCursorShape {
    Default,
    Text,
    Pointer,
    Move,
    ResizeNS,
    ResizeEW,
    Grab,
    Hidden,
}

/// Spatial tile edge length (`32x32` pixels) for [`HostMsg::GuiTileFrame`].
///
/// `32x32 = 1024 px` makes border animations touch 4x fewer tiles than a 16x16
/// grid, while `TileOp::TwoTone` (4-bit alpha) and `TileOp::Palette4` (2-bit
/// palette indices) still carry text glyphs without per-tile JPEG headers.
pub const TILE_SIZE: usize = 32;
/// Per-tile temporal pattern ring capacity (`128` entries = >4s at 30 FPS).
pub const TILE_CACHE_CAP: usize = 128;

const TILE_OP_CACHED_REF: u8 = 0;
const TILE_OP_SOLID: u8 = 1;
const TILE_OP_PIXELS: u8 = 2;
const TILE_OP_CACHED_SLOT: u8 = 3;
const TILE_OP_COPY_RECT: u8 = 4;
const TILE_OP_TWO_TONE: u8 = 5;
const TILE_OP_CACHED_GLOBAL: u8 = 6;
const TILE_OP_CACHED_REF_BATCH: u8 = 7;
const TILE_OP_PALETTE4: u8 = 8;
const TILE_OP_PALETTE8: u8 = 9;
const TILE_OP_SET_TILE_LOOP: u8 = 10;
const TILE_OP_CLEAR_TILE_LOOP: u8 = 11;

/// One autonomous client-side replay loop: the ordered content hashes of a
/// tile's period, encoded once and then blitted locally at `interval_ms`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TileLoopEntry {
    pub tile_x: u16,
    pub tile_y: u16,
    pub hashes: Vec<u64>,
}

/// One 32x32 tile update inside [`HostMsg::GuiTileFrame`].
///
/// Wire format per item: `[u8 tag][u16_le payload_len][payload]`. Unknown future
/// tags are surfaced as [`TileOp::Unknown`] after consuming their payload, so
/// newer hosts cannot desynchronise older decoders.
#[derive(Debug, Clone, PartialEq)]
pub enum TileOp {
    /// Reuse a tile from this slot's recent 128-entry temporal quantized hash cache.
    CachedRef { tile_x: u16, tile_y: u16, hash: u64 },
    /// Compact cache hit: reuse ring entry `slot` for tile `tile_idx` (3-byte payload).
    CachedSlot { tile_idx: u16, slot: u8 },
    /// Uniform-color tile (all pixels within `±2` of `rgb` per channel).
    Solid { tile_x: u16, tile_y: u16, hash: u64, rgb: [u8; 3] },
    /// New JPEG-compressed RGB tile pixels (`<= 32x32`).
    Pixels { tile_x: u16, tile_y: u16, hash: u64, jpeg: Vec<u8> },
    /// Vertical scroll blit: copy an already-rendered region on the client.
    CopyRect { src_x: u16, src_y: u16, dst_x: u16, dst_y: u16, w: u16, h: u16 },
    /// Two-color anti-aliased text tile: 4-bit alpha ramp compressed with LZ4.
    TwoTone {
        tile_x: u16,
        tile_y: u16,
        hash: u64,
        bg: [u8; 3],
        fg: [u8; 3],
        mask_lz4: Vec<u8>,
    },
    /// Position-independent cache hit from the shared 2048-slot dictionary.
    CachedGlobal { tile_idx: u16, slot: u16 },
    /// Batched content-addressed cache hits: `(tile_idx, hash)` at 10 bytes per
    /// hit instead of 15 bytes of individual `CachedRef` framing.
    CachedRefBatch { entries: Vec<(u16, u64)> },
    /// 4-color palette text tile: 2-bit indices packed 4 px/byte, LZ4-compressed.
    Palette4 {
        tile_x: u16,
        tile_y: u16,
        hash: u64,
        palette: [[u8; 3]; 4],
        indices_lz4: Vec<u8>,
    },
    /// 8-color palette text tile: 3-bit indices packed 8 px / 3 bytes, LZ4.
    Palette8 {
        tile_x: u16,
        tile_y: u16,
        hash: u64,
        palette: [[u8; 3]; 8],
        indices_lz4: Vec<u8>,
    },
    /// Start autonomous client-side replay for these tiles at `interval_ms`.
    SetTileLoop { interval_ms: u16, entries: Vec<TileLoopEntry> },
    /// Stop autonomous replay for these tile coordinates.
    ClearTileLoop { coords: Vec<(u16, u16)> },
    /// Forward-compatibility sentinel for a tag this build does not understand.
    Unknown { tag: u8 },
}

impl TileOp {
    fn frame_bytes(&self) -> Vec<u8> {
        let mut payload = Vec::new();
        let tag = match self {
            Self::CachedRef { tile_x, tile_y, hash } => {
                payload.extend_from_slice(&tile_x.to_le_bytes());
                payload.extend_from_slice(&tile_y.to_le_bytes());
                payload.extend_from_slice(&hash.to_le_bytes());
                TILE_OP_CACHED_REF
            }
            Self::CachedSlot { tile_idx, slot } => {
                payload.extend_from_slice(&tile_idx.to_le_bytes());
                payload.push(*slot);
                TILE_OP_CACHED_SLOT
            }
            Self::Solid { tile_x, tile_y, hash, rgb } => {
                payload.extend_from_slice(&tile_x.to_le_bytes());
                payload.extend_from_slice(&tile_y.to_le_bytes());
                payload.extend_from_slice(&hash.to_le_bytes());
                payload.extend_from_slice(rgb);
                TILE_OP_SOLID
            }
            Self::Pixels { tile_x, tile_y, hash, jpeg } => {
                payload.extend_from_slice(&tile_x.to_le_bytes());
                payload.extend_from_slice(&tile_y.to_le_bytes());
                payload.extend_from_slice(&hash.to_le_bytes());
                payload.extend_from_slice(jpeg);
                TILE_OP_PIXELS
            }
            Self::CopyRect { src_x, src_y, dst_x, dst_y, w, h } => {
                for v in [src_x, src_y, dst_x, dst_y, w, h] {
                    payload.extend_from_slice(&v.to_le_bytes());
                }
                TILE_OP_COPY_RECT
            }
            Self::CachedGlobal { tile_idx, slot } => {
                payload.extend_from_slice(&tile_idx.to_le_bytes());
                payload.extend_from_slice(&slot.to_le_bytes());
                TILE_OP_CACHED_GLOBAL
            }
            Self::CachedRefBatch { entries } => {
                payload.reserve(entries.len() * 10);
                for (tile_idx, hash) in entries {
                    payload.extend_from_slice(&tile_idx.to_le_bytes());
                    payload.extend_from_slice(&hash.to_le_bytes());
                }
                TILE_OP_CACHED_REF_BATCH
            }
            Self::Palette4 { tile_x, tile_y, hash, palette, indices_lz4 } => {
                payload.extend_from_slice(&tile_x.to_le_bytes());
                payload.extend_from_slice(&tile_y.to_le_bytes());
                payload.extend_from_slice(&hash.to_le_bytes());
                for color in palette {
                    payload.extend_from_slice(color);
                }
                payload.extend_from_slice(indices_lz4);
                TILE_OP_PALETTE4
            }
            Self::Palette8 { tile_x, tile_y, hash, palette, indices_lz4 } => {
                payload.extend_from_slice(&tile_x.to_le_bytes());
                payload.extend_from_slice(&tile_y.to_le_bytes());
                payload.extend_from_slice(&hash.to_le_bytes());
                for color in palette {
                    payload.extend_from_slice(color);
                }
                payload.extend_from_slice(indices_lz4);
                TILE_OP_PALETTE8
            }
            Self::TwoTone { tile_x, tile_y, hash, bg, fg, mask_lz4 } => {
                payload.extend_from_slice(&tile_x.to_le_bytes());
                payload.extend_from_slice(&tile_y.to_le_bytes());
                payload.extend_from_slice(&hash.to_le_bytes());
                payload.extend_from_slice(bg);
                payload.extend_from_slice(fg);
                payload.extend_from_slice(mask_lz4);
                TILE_OP_TWO_TONE
            }
            Self::SetTileLoop { interval_ms, entries } => {
                payload.extend_from_slice(&interval_ms.to_le_bytes());
                payload.extend_from_slice(&(entries.len() as u16).to_le_bytes());
                for entry in entries {
                    payload.extend_from_slice(&entry.tile_x.to_le_bytes());
                    payload.extend_from_slice(&entry.tile_y.to_le_bytes());
                    payload.extend_from_slice(&(entry.hashes.len() as u16).to_le_bytes());
                    for hash in &entry.hashes {
                        payload.extend_from_slice(&hash.to_le_bytes());
                    }
                }
                TILE_OP_SET_TILE_LOOP
            }
            Self::ClearTileLoop { coords } => {
                payload.extend_from_slice(&(coords.len() as u16).to_le_bytes());
                for (tile_x, tile_y) in coords {
                    payload.extend_from_slice(&tile_x.to_le_bytes());
                    payload.extend_from_slice(&tile_y.to_le_bytes());
                }
                TILE_OP_CLEAR_TILE_LOOP
            }
            Self::Unknown { tag } => {
                let tag = *tag;
                payload.clear();
                tag
            }
        };

        let mut out = Vec::with_capacity(3 + payload.len());
        out.push(tag);
        out.extend_from_slice(&(payload.len() as u16).to_le_bytes());
        out.extend_from_slice(&payload);
        out
    }
}

impl Serialize for TileOp {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(&self.frame_bytes())
    }
}

impl<'de> Deserialize<'de> for TileOp {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let buf = Vec::<u8>::deserialize(deserializer)?;
        if buf.len() < 3 {
            return Err(D::Error::custom("truncated TileOp frame"));
        }
        let tag = buf[0];
        let len = usize::from(u16::from_le_bytes([buf[1], buf[2]]));
        if buf.len() < 3 + len {
            return Err(D::Error::custom("TileOp payload shorter than declared length"));
        }
        let p = &buf[3..3 + len];
        let u16_at = |i: usize| u16::from_le_bytes([p[i], p[i + 1]]);
        let u64_at = |i: usize| {
            u64::from_le_bytes([
                p[i], p[i + 1], p[i + 2], p[i + 3], p[i + 4], p[i + 5], p[i + 6], p[i + 7],
            ])
        };
        match tag {
            TILE_OP_CACHED_REF if len == 12 => Ok(Self::CachedRef {
                tile_x: u16_at(0),
                tile_y: u16_at(2),
                hash: u64_at(4),
            }),
            TILE_OP_CACHED_SLOT if len == 3 => {
                Ok(Self::CachedSlot { tile_idx: u16_at(0), slot: p[2] })
            }
            TILE_OP_SOLID if len == 15 => Ok(Self::Solid {
                tile_x: u16_at(0),
                tile_y: u16_at(2),
                hash: u64_at(4),
                rgb: [p[12], p[13], p[14]],
            }),
            TILE_OP_PIXELS if len >= 12 => Ok(Self::Pixels {
                tile_x: u16_at(0),
                tile_y: u16_at(2),
                hash: u64_at(4),
                jpeg: p[12..].to_vec(),
            }),
            TILE_OP_COPY_RECT if len == 12 => Ok(Self::CopyRect {
                src_x: u16_at(0),
                src_y: u16_at(2),
                dst_x: u16_at(4),
                dst_y: u16_at(6),
                w: u16_at(8),
                h: u16_at(10),
            }),
            TILE_OP_CACHED_GLOBAL if len == 4 => {
                Ok(Self::CachedGlobal { tile_idx: u16_at(0), slot: u16_at(2) })
            }
            TILE_OP_CACHED_REF_BATCH if len % 10 == 0 => Ok(Self::CachedRefBatch {
                entries: (0..len / 10)
                    .map(|i| (u16_at(i * 10), u64_at(i * 10 + 2)))
                    .collect(),
            }),
            TILE_OP_PALETTE4 if len >= 24 => Ok(Self::Palette4 {
                tile_x: u16_at(0),
                tile_y: u16_at(2),
                hash: u64_at(4),
                palette: [
                    [p[12], p[13], p[14]],
                    [p[15], p[16], p[17]],
                    [p[18], p[19], p[20]],
                    [p[21], p[22], p[23]],
                ],
                indices_lz4: p[24..].to_vec(),
            }),
            TILE_OP_PALETTE8 if len >= 36 => Ok(Self::Palette8 {
                tile_x: u16_at(0),
                tile_y: u16_at(2),
                hash: u64_at(4),
                palette: [
                    [p[12], p[13], p[14]],
                    [p[15], p[16], p[17]],
                    [p[18], p[19], p[20]],
                    [p[21], p[22], p[23]],
                    [p[24], p[25], p[26]],
                    [p[27], p[28], p[29]],
                    [p[30], p[31], p[32]],
                    [p[33], p[34], p[35]],
                ],
                indices_lz4: p[36..].to_vec(),
            }),
            TILE_OP_TWO_TONE if len >= 18 => Ok(Self::TwoTone {
                tile_x: u16_at(0),
                tile_y: u16_at(2),
                hash: u64_at(4),
                bg: [p[12], p[13], p[14]],
                fg: [p[15], p[16], p[17]],
                mask_lz4: p[18..].to_vec(),
            }),
            TILE_OP_SET_TILE_LOOP if len >= 4 => {
                let interval_ms = u16_at(0);
                let count = u16_at(2) as usize;
                let mut pos = 4usize;
                let mut entries = Vec::with_capacity(count.min(64));
                let mut ok = true;
                for _ in 0..count {
                    if pos + 6 > len {
                        ok = false;
                        break;
                    }
                    let tile_x = u16_at(pos);
                    let tile_y = u16_at(pos + 2);
                    let n = u16_at(pos + 4) as usize;
                    pos += 6;
                    if pos + n * 8 > len {
                        ok = false;
                        break;
                    }
                    let mut hashes = Vec::with_capacity(n);
                    for _ in 0..n {
                        hashes.push(u64_at(pos));
                        pos += 8;
                    }
                    entries.push(TileLoopEntry { tile_x, tile_y, hashes });
                }
                if ok && pos == len {
                    Ok(Self::SetTileLoop { interval_ms, entries })
                } else {
                    Err(D::Error::custom("malformed SetTileLoop payload"))
                }
            }
            TILE_OP_CLEAR_TILE_LOOP if len >= 2 && (len - 2) % 4 == 0 => {
                let count = u16_at(0) as usize;
                if 2 + count * 4 != len {
                    return Err(D::Error::custom("malformed ClearTileLoop payload"));
                }
                Ok(Self::ClearTileLoop {
                    coords: (0..count)
                        .map(|i| (u16_at(2 + i * 4), u16_at(4 + i * 4)))
                        .collect(),
                })
            }
            TILE_OP_CACHED_REF
            | TILE_OP_CACHED_SLOT
            | TILE_OP_SOLID
            | TILE_OP_PIXELS
            | TILE_OP_COPY_RECT
            | TILE_OP_TWO_TONE
            | TILE_OP_CACHED_GLOBAL
            | TILE_OP_CACHED_REF_BATCH
            | TILE_OP_PALETTE4
            | TILE_OP_PALETTE8
            | TILE_OP_SET_TILE_LOOP
            | TILE_OP_CLEAR_TILE_LOOP => {
                Err(D::Error::custom("malformed known TileOp payload"))
            }
            _ => Ok(Self::Unknown { tag }),
        }
    }
}

/// Summary of one remote process from `/proc`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProcessInfo {
    pub pid: u32,
    pub name: String,
    pub cpu_percent: f32,
    pub rss_mb: f32,
    pub state: String,
}

/// Action to perform on a remote systemd service or Docker container.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServiceAction {
    Start,
    Restart,
    Stop,
}

impl ServiceAction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Restart => "restart",
            Self::Stop => "stop",
        }
    }
}

/// Summary of one systemd service unit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceInfo {
    pub name: String,
    pub active_state: String,
    pub sub_state: String,
    pub description: String,
}

/// Summary of one Docker container.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerInfo {
    pub id: String,
    pub name: String,
    pub image: String,
    pub status: String,
    pub state: String,
}

/// Information about one connected monitor on the remote host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub index: u32,
    pub name: String,
    /// Physical width in pixels (region within the virtual screen).
    pub width: u32,
    /// Physical height in pixels.
    pub height: u32,
    /// Whether this monitor holds the primary cursor / panels.
    pub is_primary: bool,
}

/// One entry of a remote directory listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirEntry {
    pub name: String,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub size: u64,
    /// Seconds since the Unix epoch, when available.
    pub modified_unix: Option<i64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn solid_tile_and_batched_atlas_fields() {
        let solid = TileOp::Solid {
            tile_x: 3,
            tile_y: 4,
            hash: 0xDEAD_BEEF,
            rgb: [12, 34, 56],
        };
        assert_eq!(
            solid,
            TileOp::Solid { tile_x: 3, tile_y: 4, hash: 0xDEAD_BEEF, rgb: [12, 34, 56] }
        );

        let frame = HostMsg::GuiTileFrame {
            frame_id: 7,
            screen_w: 1920,
            screen_h: 1080,
            ops: vec![solid, TileOp::CachedRef { tile_x: 0, tile_y: 0, hash: 1 }],
            atlas_tiles: vec![(1, 2, 9)],
            atlas_jpeg: vec![0xFF, 0xD8, 0xFF, 0xD9],
        };
        match frame {
            HostMsg::GuiTileFrame { atlas_tiles, atlas_jpeg, ops, .. } => {
                assert_eq!(atlas_tiles, vec![(1, 2, 9)]);
                assert_eq!(atlas_jpeg, vec![0xFF, 0xD8, 0xFF, 0xD9]);
                assert_eq!(ops.len(), 2);
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }

    #[test]
    fn repeat_frame_round_trips() {
        let msg = HostMsg::RepeatFrame { slot: 17 };
        let wire = postcard::to_allocvec(&msg).unwrap();
        assert_eq!(postcard::from_bytes::<HostMsg>(&wire).unwrap(), msg);
        assert!(wire.len() <= 4, "repeat frame should be ~2 bytes");
    }

    #[test]
    fn cursor_shape_round_trips() {
        for shape in [
            RemoteCursorShape::Default,
            RemoteCursorShape::Text,
            RemoteCursorShape::Pointer,
            RemoteCursorShape::Move,
            RemoteCursorShape::ResizeNS,
            RemoteCursorShape::ResizeEW,
            RemoteCursorShape::Grab,
            RemoteCursorShape::Hidden,
        ] {
            let msg = HostMsg::CursorShape { shape };
            let wire = postcard::to_allocvec(&msg).unwrap();
            assert_eq!(postcard::from_bytes::<HostMsg>(&wire).unwrap(), msg);
        }
    }

    #[test]
    fn tile_grid_is_32px_with_compact_palette_encoding() {
        assert_eq!(TILE_SIZE, 32);
        // 1024 px -> 512 TwoTone nibble-mask bytes before LZ4.
        assert_eq!(TILE_SIZE * TILE_SIZE, 1024);
        assert_eq!(TILE_SIZE * TILE_SIZE / 2, 512);
        // 1024 px -> 2-bit indices packed 4 px/byte = 256 bytes before LZ4.
        assert_eq!(TILE_SIZE * TILE_SIZE / 4, 256);
        // 1024 px -> 3-bit indices packed 8 px / 3 bytes = 384 bytes before LZ4.
        assert_eq!(TILE_SIZE * TILE_SIZE * 3 / 8, 384);
        // 32 atlas columns of 32 px stay at 1024 px, under JPEG's u16 row limit.
        assert_eq!(32 * TILE_SIZE, 1024);
    }

    #[test]
    fn capability_negotiation_disables_newer_opcodes_for_older_peers() {
        assert_eq!(negotiate_caps(CAP_ALL), CAP_ALL);
        assert_eq!(negotiate_caps(u64::MAX), CAP_ALL);

        let legacy = negotiate_caps(CAP_LEGACY);
        assert!(has_cap(legacy, CAP_FRAME_ACK));
        assert!(has_cap(legacy, CAP_HYPER_MOD));
        assert!(!has_cap(legacy, CAP_TILE_SOLID));
        assert!(!has_cap(legacy, CAP_TILE_ATLAS_JPEG));

        let no_atlas = negotiate_caps(CAP_TILE_SOLID);
        assert!(has_cap(no_atlas, CAP_TILE_SOLID));
        assert!(!has_cap(no_atlas, CAP_TILE_ATLAS_JPEG));
        assert!(has_cap(CAP_ALL, CAP_TILE_COMPACT_REF));
        assert!(has_cap(CAP_ALL, CAP_TILE_COPY_RECT));
        assert!(has_cap(CAP_ALL, CAP_TILE_BATCH_REF));
        assert!(has_cap(CAP_ALL, CAP_TILE_PALETTE4));
        assert!(has_cap(CAP_ALL, CAP_TILE_PALETTE8));
        assert!(has_cap(CAP_ALL, CAP_TILE_LOOP));
        assert!(!has_cap(legacy, CAP_TILE_COMPACT_REF));
        assert!(!has_cap(legacy, CAP_TILE_COPY_RECT));
        assert!(!has_cap(legacy, CAP_TILE_BATCH_REF));
        assert!(!has_cap(legacy, CAP_TILE_PALETTE4));
        assert!(!has_cap(legacy, CAP_TILE_PALETTE8));
    }

    #[test]
    fn tile_loop_ops_round_trip_through_postcard() {
        let set = TileOp::SetTileLoop {
            interval_ms: 250,
            entries: vec![
                TileLoopEntry { tile_x: 3, tile_y: 4, hashes: vec![10, 20, 30, 10] },
                TileLoopEntry { tile_x: 7, tile_y: 0, hashes: vec![u64::MAX, 0, 1] },
            ],
        };
        let clear = TileOp::ClearTileLoop { coords: vec![(3, 4), (7, 0), (65535, 65535)] };
        let ops = vec![set, clear];
        let wire = postcard::to_allocvec(&ops).unwrap();
        assert_eq!(postcard::from_bytes::<Vec<TileOp>>(&wire).unwrap(), ops);
        // 16 B of hashes + 6 B header per entry, plus loop interval/count and
        // postcard's small blob-length prefix.
        let encoded = postcard::to_allocvec(&ops[0]).unwrap();
        assert!(encoded.len() < 90, "encoded={}", encoded.len());
    }

    #[test]
    fn window_focus_client_message_round_trips() {
        for focused in [true, false] {
            let msg = ClientMsg::WindowFocus { focused };
            let wire = postcard::to_allocvec(&msg).unwrap();
            assert_eq!(postcard::from_bytes::<ClientMsg>(&wire).unwrap(), msg);
        }
    }

    #[test]
    fn unknown_future_tile_op_tags_are_skipped() {
        let known = TileOp::Solid { tile_x: 1, tile_y: 2, hash: 7, rgb: [3, 4, 5] };
        // A future tag with an arbitrary 7-byte payload.
        let mut unknown = vec![250u8];
        unknown.extend_from_slice(&7u16.to_le_bytes());
        unknown.extend_from_slice(&[0xAA; 7]);

        // Vec<TileOp> = postcard sequence count + per-op length-prefixed bytes.
        let mut wire = vec![2u8];
        wire.extend(postcard::to_allocvec(&known).unwrap());
        wire.extend(postcard::to_allocvec(&unknown).unwrap());

        let ops: Vec<TileOp> = postcard::from_bytes(&wire).unwrap();
        assert_eq!(ops.len(), 2);
        assert_eq!(ops[0], known);
        assert_eq!(ops[1], TileOp::Unknown { tag: 250 });
        assert!(matches!(ops[0], TileOp::Solid { .. }));
    }

    #[test]
    fn tile_ops_round_trip_through_postcard() {
        let ops = vec![
            TileOp::CachedRef { tile_x: 1, tile_y: 2, hash: 3 },
            TileOp::CachedSlot { tile_idx: 17, slot: 42 },
            TileOp::Solid { tile_x: 4, tile_y: 5, hash: 6, rgb: [7, 8, 9] },
            TileOp::Pixels { tile_x: 10, tile_y: 11, hash: 12, jpeg: vec![1, 2, 3, 4] },
            TileOp::CopyRect { src_x: 0, src_y: 32, dst_x: 0, dst_y: 0, w: 1280, h: 720 },
            TileOp::TwoTone {
                tile_x: 2,
                tile_y: 3,
                hash: 99,
                bg: [8, 9, 10],
                fg: [200, 210, 220],
                mask_lz4: vec![1, 2, 3],
            },
            TileOp::CachedGlobal { tile_idx: 7, slot: 1234 },
            TileOp::CachedRefBatch {
                entries: vec![(1, 0xDEAD_BEEF_1234_5678), (7, 42), (1023, u64::MAX)],
            },
            TileOp::Palette4 {
                tile_x: 5,
                tile_y: 6,
                hash: 0xABCD_EF01_2345_6789,
                palette: [[0, 0, 0], [200, 40, 40], [40, 200, 40], [240, 240, 240]],
                indices_lz4: vec![9, 8, 7, 6],
            },
            TileOp::Palette8 {
                tile_x: 9,
                tile_y: 10,
                hash: 0x1122_3344_5566_7788,
                palette: [
                    [1, 2, 3],
                    [4, 5, 6],
                    [7, 8, 9],
                    [10, 11, 12],
                    [13, 14, 15],
                    [16, 17, 18],
                    [19, 20, 21],
                    [22, 23, 24],
                ],
                indices_lz4: vec![5, 4, 3, 2, 1],
            },
        ];
        let wire = postcard::to_allocvec(&ops).unwrap();
        assert_eq!(postcard::from_bytes::<Vec<TileOp>>(&wire).unwrap(), ops);
    }

    #[test]
    fn batched_refs_cost_10_bytes_per_hit() {
        let entries: Vec<(u16, u64)> = (0..8).map(|i| (i, 1000 + u64::from(i))).collect();
        let batch = TileOp::CachedRefBatch { entries: entries.clone() };
        let wire = postcard::to_allocvec(&batch).unwrap();
        // postcard seq header + tag + u16 len + 8 x (u16 idx + u64 hash)
        assert!(wire.len() <= 4 + 3 + 80, "wire={wire:?}");
        let singles: usize = entries
            .iter()
            .map(|(idx, hash)| {
                postcard::to_allocvec(&TileOp::CachedRef { tile_x: *idx, tile_y: 0, hash: *hash })
                    .unwrap()
                    .len()
            })
            .sum();
        assert!(singles > wire.len(), "singles={singles} batch={}", wire.len());
        // tag + u16 len + 10 B/hit, plus small postcard blob framing.
        assert!(wire.len() <= 6 + entries.len() * 10);
    }

    #[test]
    fn caret_hint_round_trips() {
        let msg = HostMsg::CaretHint {
            seq: 42,
            x: 120,
            y: 340,
            cell_w: 9,
            line_h: 18,
            fg_rgb: [230, 230, 235],
            bg_rgb: [24, 24, 30],
        };
        let bytes = postcard::to_stdvec(&msg).unwrap();
        let back: HostMsg = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(back, msg);
    }
}
