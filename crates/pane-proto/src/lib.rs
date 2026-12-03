//! # pane-proto
//!
//! The shared wire protocol for **pane**: strongly typed messages, a
//! deterministic length-prefixed binary frame format, and the retained-mode
//! terminal state-diff engine used by both the headless host and the GPU
//! client.
//!
//! ```text
//! +----------------------+------------+--------------------------------+
//! | u32 LE payload length| u8 flags   | payload (postcard, maybe LZ4)  |
//! +----------------------+------------+--------------------------------+
//!   bit 0 of flags = payload is LZ4 block-compressed (size-prepended)
//! ```

pub mod diff;
pub mod frame;
pub mod msg;

pub use diff::{CellStyle, Color, DirtyRow, Row, RowBuilder, Screen, Span, StyleFlags, diff_rows};
pub use frame::{
    COMPRESS_THRESHOLD, FLAG_LZ4, FrameDecoder, FrameError, HEADER_LEN, MAX_FRAME_LEN, decode_payload,
    encode_frame, read_frame, write_frame,
};
pub use msg::{
    ClientMsg, ContainerInfo, DirEntry, HostMsg, MonitorInfo, PROTOCOL_VERSION, ProcessInfo,
    ServiceAction, ServiceInfo, TILE_CACHE_CAP, TILE_SIZE, TileOp,
};

/// Reserved window ID for the full Wayland desktop stream. Both client and host
/// use this sentinel to route input to `WaylandDesktop` (EIS inject) or the
/// root display XID on the host side.
pub const WAYLAND_DESKTOP_WIN_ID: u32 = 0xFFFF_FFFE;

/// Size of a single file-transfer chunk sent in [`HostMsg::FileChunk`].
pub const FILE_CHUNK_SIZE: usize = 64 * 1024;
/// Maximum UTF-8 bytes returned by [`ClientMsg::ReadTextFile`] (256 KiB).
pub const MAX_TEXT_PREVIEW_BYTES: usize = 256 * 1024;
