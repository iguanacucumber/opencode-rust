//! Pure `StreamWire` framing codec + stream-id demux state for the
//! browser tunnel (`docs/r23-browser-tunnel.md` §6 recipe step 6).
//!
//! # Wire format (sourced)
//!
//! Upstream `packages/plugin-browser/src/stream-wire.ts`:
//!
//! - Header 10 bytes, big-endian (`FRAME_HEADER_BYTES = 10`, `:4`;
//!   `allocHeader` `:279-287`, decode `:194-200`): byte 0 = protocol
//!   version (`STREAM_PROTOCOL_VERSION = 1`, `:3`), byte 1 = frame
//!   type (`:37-47`: OPEN=1, OPENED=2, DATA=3, WINDOW_UPDATE=4,
//!   FIN=5, RESET=6, PING=7, PONG=8, GOAWAY=9), bytes 2-5 = streamID
//!   (`u32`), bytes 6-9 = payload length (`u32`).
//! - Payloads (`encodeFrame` `:115-187`): OPEN = `u16` port +
//!   `u32` initialWindow + host UTF-8 (6 + host bytes, `:125-131`);
//!   OPENED = `u32` initialWindow (`:136-139`); DATA = raw bytes
//!   (`:143-148`); WINDOW_UPDATE = `u32` delta (`:153-155`);
//!   FIN = empty (`:159-160`); RESET = `u16` code + reason UTF-8
//!   (`:164-168`); PING/PONG = 8-byte token, streamID 0 (`:173-176`);
//!   GOAWAY = `u16` code + reason, streamID 0 (`:179-184`).
//! - Reset codes (`:49-57`): CANCELLED=0, CONNECT_FAILED=1,
//!   POLICY_DENIED=2, LIMIT_EXCEEDED=3, PROTOCOL_ERROR=4,
//!   ATTACHMENT_CLOSED=5, INTERNAL_ERROR=6. Unknown codes on decode
//!   normalize to INTERNAL_ERROR (`normalizeResetCode` `:307-320`).
//! - Limits (`:5-31`): DATA chunk target 16 KiB, max frame payload
//!   64 KiB, max WS frame = payload + header + 1024, server window
//!   1.5 MiB, client window 512 KiB, max window 4 MiB, max streams
//!   128, max pending connects 32, host ≤ 253 bytes, reason ≤ 256
//!   bytes. Host pattern `^[a-zA-Z0-9._:%-]+$` (`:33`).
//! - Validation (`:289-305`): streamID in `1..=u32::MAX`, port in
//!   `1..=65535`, window/credit in `1..=4 MiB`. Error messages mirror
//!   the upstream `WireProtocolError` throws in `encodeFrame`
//!   (`:115-187`) and `decodeFrame` (`:189-277`) exactly; see
//!   [`WireError`]. Reason truncation: upstream slices the string to
//!   256 chars then byte-truncates to 256 (`:164`, `:179`); here the
//!   cut is at a char boundary ≤ 256 bytes so emitted frames stay
//!   valid UTF-8 — identical for ASCII reasons.
//!
//! [`decode_frame`] preserves upstream WS semantics: exactly one
//! frame per message (`raw.len() == 10 + declared`, `:204-206`, the
//! shape `browser-tunnel.test.ts:181-199` exchanges: OPEN{1,
//! "127.0.0.1", port, 4096} → OPENED{1}, DATA[120] echo). The
//! incremental [`FrameDecoder`] additionally tolerates arbitrary
//! chunk boundaries (partial reads), like `machine_carrier`: version
//! and the 64 KiB payload cap are rejected as soon as the 10-byte
//! header is complete, in upstream precedence order (`:194-203`).
//!
//! # Demux state (sourced)
//!
//! [`Demux`] mirrors the server-mux handlers in
//! `packages/plugin-browser/src/stream-mux.ts`: stream creation on
//! OPEN with peer send window + local receive window (`:404-419`,
//! OPENED advertises the receive window `:470-474`), DATA debiting
//! the receive window and batched credit replenishment
//! (`:537-569`; credit batch `min(256 KiB, window/4)` `:87-90`),
//! WINDOW_UPDATE overflow past 4 MiB (`:578-581`), half-close FIN in
//! both directions finishing the stream (`:357-361`, `:592-599`),
//! RESET cleanup (`:601-605`), duplicate OPEN and stream cap
//! (`:370-382`). Protocol violations that upstream answers with
//! RESET(PROTOCOL_ERROR) cleanup (`:533-541`, `:578-581`) return a
//! typed [`DemuxError`] and drop the stream; the caller maps them to
//! frames. Window clamping follows `resolveConfig` (`:82-97`).
//!
//! # Not done here (intentional)
//!
//! Library-only groundwork, **not reachable from any route** (no
//! wiring in `tunnel_ws.rs`/`routes_misc.rs` this round): ticket
//! gateway (issue/consume/revoke, `tunnel-host.ts:27-55`,
//! `core/src/experimental/browser-tunnel.ts:80-133`), RPC attach
//! parking + attachment registry, `attached` control events,
//! legacy `tunnel.open/read/write/close` relays, egress-policy TCP
//! connect, WS transport, heartbeat, and the frame-writer scheduler
//! (`stream-mux.ts:135-267`). Those are `docs/r23-browser-tunnel.md`
//! §6 steps 1-5, 7-8. This module has 0 new crates and performs no
//! I/O.

use std::collections::HashMap;
use std::fmt;

/// Stream protocol version (`stream-wire.ts:3`).
#[allow(dead_code)]
pub const STREAM_PROTOCOL_VERSION: u8 = 1;
/// Header size in bytes (`stream-wire.ts:4`).
#[allow(dead_code)]
pub const FRAME_HEADER_BYTES: usize = 10;
/// Target outbound DATA payload size (`stream-wire.ts:6`).
#[allow(dead_code)]
pub const FRAME_DATA_CHUNK_BYTES: usize = 16 * 1024;
/// Maximum payload in any single frame (`stream-wire.ts:8`).
#[allow(dead_code)]
pub const MAX_FRAME_PAYLOAD_BYTES: usize = 64 * 1024;
/// Hard WebSocket maxPayload including header (`stream-wire.ts:10`).
#[allow(dead_code)]
pub const MAX_WS_FRAME_BYTES: usize = MAX_FRAME_PAYLOAD_BYTES + FRAME_HEADER_BYTES + 1024;
/// Default server per-stream receive window, 1.5 MiB (`stream-wire.ts:12`).
#[allow(dead_code)]
pub const DEFAULT_STREAM_WINDOW_BYTES: u32 = 1536 * 1024;
/// Default client per-stream receive window, 512 KiB (`stream-wire.ts:18`).
#[allow(dead_code)]
pub const DEFAULT_CLIENT_STREAM_WINDOW_BYTES: u32 = 512 * 1024;
/// Hard upper bound on any stream window (`stream-wire.ts:20`).
#[allow(dead_code)]
pub const MAX_STREAM_WINDOW_BYTES: u32 = 4 * 1024 * 1024;
/// Bound WS library write buffer (`stream-wire.ts:22`).
#[allow(dead_code)]
pub const MAX_WS_BUFFERED_BYTES: usize = 256 * 1024;
/// Hard cap on total buffered bytes per attachment (`stream-wire.ts:24`).
#[allow(dead_code)]
pub const MAX_ATTACHMENT_BUFFERED_BYTES: usize = 8 * 1024 * 1024;
/// Hard cap on concurrent streams per attachment (`stream-wire.ts:26`).
#[allow(dead_code)]
pub const MAX_STREAMS_PER_ATTACHMENT: usize = 128;
/// Hard cap on concurrent in-flight connects (`stream-wire.ts:28`).
#[allow(dead_code)]
pub const MAX_PENDING_CONNECTS_PER_ATTACHMENT: usize = 32;
/// Maximum OPEN host length in bytes (`stream-wire.ts:30`).
#[allow(dead_code)]
pub const MAX_HOST_BYTES: usize = 253;
/// Maximum RESET/GOAWAY reason length in bytes (`stream-wire.ts:31`).
#[allow(dead_code)]
pub const MAX_REASON_BYTES: usize = 256;

/// Frame type byte (`stream-wire.ts:37-47`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(dead_code)]
pub enum FrameType {
    Open = 0x01,
    Opened = 0x02,
    Data = 0x03,
    WindowUpdate = 0x04,
    Fin = 0x05,
    Reset = 0x06,
    Ping = 0x07,
    Pong = 0x08,
    GoAway = 0x09,
}

#[allow(dead_code)]
impl FrameType {
    #[must_use]
    pub fn as_u8(self) -> u8 {
        self as u8
    }

    #[must_use]
    pub fn from_u8(value: u8) -> Option<Self> {
        Some(match value {
            0x01 => Self::Open,
            0x02 => Self::Opened,
            0x03 => Self::Data,
            0x04 => Self::WindowUpdate,
            0x05 => Self::Fin,
            0x06 => Self::Reset,
            0x07 => Self::Ping,
            0x08 => Self::Pong,
            0x09 => Self::GoAway,
            _ => return None,
        })
    }
}

/// RESET/GOAWAY code (`stream-wire.ts:49-57`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(dead_code)]
pub enum ResetCode {
    Cancelled = 0x0000,
    ConnectFailed = 0x0001,
    PolicyDenied = 0x0002,
    LimitExceeded = 0x0003,
    ProtocolError = 0x0004,
    AttachmentClosed = 0x0005,
    InternalError = 0x0006,
}

#[allow(dead_code)]
impl ResetCode {
    #[must_use]
    pub fn as_u16(self) -> u16 {
        self as u16
    }

    /// Unknown codes normalize to `InternalError` (`stream-wire.ts:307-320`).
    #[must_use]
    pub fn from_u16_normalized(value: u16) -> Self {
        match value {
            0x0000 => Self::Cancelled,
            0x0001 => Self::ConnectFailed,
            0x0002 => Self::PolicyDenied,
            0x0003 => Self::LimitExceeded,
            0x0004 => Self::ProtocolError,
            0x0005 => Self::AttachmentClosed,
            _ => Self::InternalError,
        }
    }
}

/// One decoded tunnel frame (`stream-wire.ts:61-106`). PING/PONG/
/// GOAWAY carry no stream id (streamID 0 on the wire, `:171-185`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub enum Frame {
    Open {
        stream_id: u32,
        host: String,
        port: u16,
        initial_window: u32,
    },
    Opened {
        stream_id: u32,
        initial_window: u32,
    },
    Data {
        stream_id: u32,
        data: Vec<u8>,
    },
    WindowUpdate {
        stream_id: u32,
        delta: u32,
    },
    Fin {
        stream_id: u32,
    },
    Reset {
        stream_id: u32,
        code: ResetCode,
        reason: String,
    },
    Ping {
        token: [u8; 8],
    },
    Pong {
        token: [u8; 8],
    },
    GoAway {
        code: ResetCode,
        reason: String,
    },
}

#[allow(dead_code)]
impl Frame {
    #[must_use]
    pub fn frame_type(&self) -> FrameType {
        match self {
            Self::Open { .. } => FrameType::Open,
            Self::Opened { .. } => FrameType::Opened,
            Self::Data { .. } => FrameType::Data,
            Self::WindowUpdate { .. } => FrameType::WindowUpdate,
            Self::Fin { .. } => FrameType::Fin,
            Self::Reset { .. } => FrameType::Reset,
            Self::Ping { .. } => FrameType::Ping,
            Self::Pong { .. } => FrameType::Pong,
            Self::GoAway { .. } => FrameType::GoAway,
        }
    }

    /// Wire streamID: 0 for PING/PONG/GOAWAY (`stream-wire.ts:174-180`).
    #[must_use]
    pub fn stream_id(&self) -> u32 {
        match self {
            Self::Open { stream_id, .. }
            | Self::Opened { stream_id, .. }
            | Self::Data { stream_id, .. }
            | Self::WindowUpdate { stream_id, .. }
            | Self::Fin { stream_id }
            | Self::Reset { stream_id, .. } => *stream_id,
            Self::Ping { .. } | Self::Pong { .. } | Self::GoAway { .. } => 0,
        }
    }
}

/// Codec errors. Protocol variants mirror the upstream
/// `WireProtocolError` throw sites (`stream-wire.ts:115-277`) with
/// identical messages. [`WireError::Truncated`] / [`WireError::Closed`]
/// are incremental-decoder-only (upstream has no streaming decoder:
/// WS gives whole messages, `stream-mux.ts:607-620`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub enum WireError {
    /// `Frame too short: {len} bytes.` (`:191`)
    FrameTooShort { len: usize },
    /// `Unsupported stream protocol version: {version}.` (`:196`)
    UnsupportedVersion { version: u8 },
    /// `Frame payload exceeds limit: {length} bytes.` (`:202`)
    PayloadTooLarge { length: u32 },
    /// `Frame length mismatch: header declares {declared}, actual {actual}.` (`:205`)
    LengthMismatch { declared: u32, actual: usize },
    /// `Unknown stream frame type: {ty}.` (`:275`)
    UnknownFrameType { ty: u8 },
    /// `Invalid streamID: {stream_id}.` (`:291`)
    InvalidStreamId { stream_id: u32 },
    /// `Invalid port: {port}.` (`:297`)
    InvalidPort { port: u16 },
    /// `Invalid window/credit size: {bytes}.` (`:303`)
    InvalidWindow { bytes: u32 },
    /// `Invalid OPEN host: {host}` — encode (`:123`, no trailing period)
    InvalidOpenHost { host: String },
    /// `Invalid OPEN target host.` — decode (`:221`)
    InvalidOpenTargetHost,
    /// `Invalid OPEN payload length: {length}.` (`:213`)
    InvalidOpenPayloadLength { length: u32 },
    /// `Invalid OPENED payload length: {length}.` (`:227`)
    InvalidOpenedPayloadLength { length: u32 },
    /// `Invalid DATA length: {length}` — encode (`:144`, no trailing period)
    InvalidDataLength { length: usize },
    /// `DATA frame must carry at least 1 byte.` — decode (`:234`)
    EmptyData,
    /// `Invalid WINDOW_UPDATE payload length: {length}.` (`:240`)
    InvalidWindowUpdatePayloadLength { length: u32 },
    /// `Invalid FIN payload length: {length}.` (`:247`)
    InvalidFinPayloadLength { length: u32 },
    /// `Invalid RESET payload length: {length}.` (`:253`)
    InvalidResetPayloadLength { length: u32 },
    /// `PING/PONG must use streamID 0.` (`:261`)
    InvalidPingPongStreamId,
    /// `Invalid PING/PONG payload length: {length}.` (`:262`)
    InvalidPingPongPayloadLength { length: u32 },
    /// `GOAWAY must use streamID 0.` (`:266`)
    InvalidGoAwayStreamId,
    /// `Invalid GOAWAY payload length: {length}.` (`:268`)
    InvalidGoAwayPayloadLength { length: u32 },
    /// `Frame contains invalid UTF-8.` (`:326`)
    InvalidUtf8,
    /// Decoder EOF mid-frame: `have` of `want` bytes buffered.
    Truncated { have: usize, want: usize },
    /// Decoder already finished or poisoned by a protocol error.
    Closed,
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FrameTooShort { len } => write!(f, "Frame too short: {len} bytes."),
            Self::UnsupportedVersion { version } => write!(f, "Unsupported stream protocol version: {version}."),
            Self::PayloadTooLarge { length } => write!(f, "Frame payload exceeds limit: {length} bytes."),
            Self::LengthMismatch { declared, actual } => {
                write!(f, "Frame length mismatch: header declares {declared}, actual {actual}.")
            }
            Self::UnknownFrameType { ty } => write!(f, "Unknown stream frame type: {ty}."),
            Self::InvalidStreamId { stream_id } => write!(f, "Invalid streamID: {stream_id}."),
            Self::InvalidPort { port } => write!(f, "Invalid port: {port}."),
            Self::InvalidWindow { bytes } => write!(f, "Invalid window/credit size: {bytes}."),
            Self::InvalidOpenHost { host } => write!(f, "Invalid OPEN host: {host}"),
            Self::InvalidOpenTargetHost => write!(f, "Invalid OPEN target host."),
            Self::InvalidOpenPayloadLength { length } => write!(f, "Invalid OPEN payload length: {length}."),
            Self::InvalidOpenedPayloadLength { length } => write!(f, "Invalid OPENED payload length: {length}."),
            Self::InvalidDataLength { length } => write!(f, "Invalid DATA length: {length}"),
            Self::EmptyData => write!(f, "DATA frame must carry at least 1 byte."),
            Self::InvalidWindowUpdatePayloadLength { length } => {
                write!(f, "Invalid WINDOW_UPDATE payload length: {length}.")
            }
            Self::InvalidFinPayloadLength { length } => write!(f, "Invalid FIN payload length: {length}."),
            Self::InvalidResetPayloadLength { length } => write!(f, "Invalid RESET payload length: {length}."),
            Self::InvalidPingPongStreamId => write!(f, "PING/PONG must use streamID 0."),
            Self::InvalidPingPongPayloadLength { length } => write!(f, "Invalid PING/PONG payload length: {length}."),
            Self::InvalidGoAwayStreamId => write!(f, "GOAWAY must use streamID 0."),
            Self::InvalidGoAwayPayloadLength { length } => write!(f, "Invalid GOAWAY payload length: {length}."),
            Self::InvalidUtf8 => write!(f, "Frame contains invalid UTF-8."),
            Self::Truncated { have, want } => write!(f, "truncated stream frame: {have} of {want} bytes buffered"),
            Self::Closed => write!(f, "stream frame decoder is closed"),
        }
    }
}

impl std::error::Error for WireError {}

fn assert_stream_id(stream_id: u32) -> Result<(), WireError> {
    if stream_id == 0 {
        return Err(WireError::InvalidStreamId { stream_id });
    }
    Ok(())
}

fn assert_port(port: u16) -> Result<(), WireError> {
    if port == 0 {
        return Err(WireError::InvalidPort { port });
    }
    Ok(())
}

fn assert_window(bytes: u32) -> Result<(), WireError> {
    if bytes == 0 || bytes > MAX_STREAM_WINDOW_BYTES {
        return Err(WireError::InvalidWindow { bytes });
    }
    Ok(())
}

fn host_bytes_valid(bytes: &[u8]) -> bool {
    !bytes.is_empty()
        && bytes.len() <= MAX_HOST_BYTES
        && bytes
            .iter()
            .all(|&b| matches!(b, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'.' | b'_' | b':' | b'%' | b'-'))
}

/// Reason bytes for RESET/GOAWAY encode: upstream takes the first
/// 256 chars then 256 bytes (`stream-wire.ts:164`, `:179`); here the
/// byte cut lands on a char boundary so the frame stays decodable.
fn reason_bytes(reason: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(MAX_REASON_BYTES.min(reason.len()));
    for ch in reason.chars().take(MAX_REASON_BYTES) {
        let mut buf = [0u8; 4];
        let encoded = ch.encode_utf8(&mut buf).as_bytes();
        if out.len() + encoded.len() > MAX_REASON_BYTES {
            break;
        }
        out.extend_from_slice(encoded);
    }
    out
}

fn alloc_header(ty: FrameType, stream_id: u32, payload_len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(FRAME_HEADER_BYTES + payload_len);
    out.push(STREAM_PROTOCOL_VERSION);
    out.push(ty.as_u8());
    out.extend_from_slice(&stream_id.to_be_bytes());
    out.extend_from_slice(&u32::try_from(payload_len).unwrap_or(u32::MAX).to_be_bytes());
    out
}

/// Encode one frame (`stream-wire.ts:115-187`). Validation order
/// mirrors upstream per type (OPEN: streamID, port, window, host).
#[allow(dead_code)]
pub fn encode_frame(frame: &Frame) -> Result<Vec<u8>, WireError> {
    match frame {
        Frame::Open {
            stream_id,
            host,
            port,
            initial_window,
        } => {
            assert_stream_id(*stream_id)?;
            assert_port(*port)?;
            assert_window(*initial_window)?;
            let host_bytes = host.as_bytes();
            if !host_bytes_valid(host_bytes) {
                return Err(WireError::InvalidOpenHost { host: host.clone() });
            }
            let mut out = alloc_header(FrameType::Open, *stream_id, 6 + host_bytes.len());
            out.extend_from_slice(&port.to_be_bytes());
            out.extend_from_slice(&initial_window.to_be_bytes());
            out.extend_from_slice(host_bytes);
            Ok(out)
        }
        Frame::Opened { stream_id, initial_window } => {
            assert_stream_id(*stream_id)?;
            assert_window(*initial_window)?;
            let mut out = alloc_header(FrameType::Opened, *stream_id, 4);
            out.extend_from_slice(&initial_window.to_be_bytes());
            Ok(out)
        }
        Frame::Data { stream_id, data } => {
            assert_stream_id(*stream_id)?;
            if data.is_empty() || data.len() > MAX_FRAME_PAYLOAD_BYTES {
                return Err(WireError::InvalidDataLength { length: data.len() });
            }
            let mut out = alloc_header(FrameType::Data, *stream_id, data.len());
            out.extend_from_slice(data);
            Ok(out)
        }
        Frame::WindowUpdate { stream_id, delta } => {
            assert_stream_id(*stream_id)?;
            assert_window(*delta)?;
            let mut out = alloc_header(FrameType::WindowUpdate, *stream_id, 4);
            out.extend_from_slice(&delta.to_be_bytes());
            Ok(out)
        }
        Frame::Fin { stream_id } => {
            assert_stream_id(*stream_id)?;
            Ok(alloc_header(FrameType::Fin, *stream_id, 0))
        }
        Frame::Reset { stream_id, code, reason } => {
            assert_stream_id(*stream_id)?;
            let reason = reason_bytes(reason);
            let mut out = alloc_header(FrameType::Reset, *stream_id, 2 + reason.len());
            out.extend_from_slice(&code.as_u16().to_be_bytes());
            out.extend_from_slice(&reason);
            Ok(out)
        }
        Frame::Ping { token } => {
            let mut out = alloc_header(FrameType::Ping, 0, 8);
            out.extend_from_slice(token);
            Ok(out)
        }
        Frame::Pong { token } => {
            let mut out = alloc_header(FrameType::Pong, 0, 8);
            out.extend_from_slice(token);
            Ok(out)
        }
        Frame::GoAway { code, reason } => {
            let reason = reason_bytes(reason);
            let mut out = alloc_header(FrameType::GoAway, 0, 2 + reason.len());
            out.extend_from_slice(&code.as_u16().to_be_bytes());
            out.extend_from_slice(&reason);
            Ok(out)
        }
    }
}

/// Append one encoded frame to `out`; `out` is unchanged on error.
#[allow(dead_code)]
pub fn encode_frame_into(frame: &Frame, out: &mut Vec<u8>) -> Result<(), WireError> {
    let encoded = encode_frame(frame)?;
    out.extend_from_slice(&encoded);
    Ok(())
}

fn read_u16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_be_bytes([bytes[offset], bytes[offset + 1]])
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes([bytes[offset], bytes[offset + 1], bytes[offset + 2], bytes[offset + 3]])
}

fn decode_utf8(bytes: &[u8]) -> Result<String, WireError> {
    std::str::from_utf8(bytes).map(str::to_owned).map_err(|_| WireError::InvalidUtf8)
}

/// Decode exactly one frame from a whole WS message
/// (`stream-wire.ts:189-277`): header checks run in upstream order
/// (too short → version → payload cap → exact length), then the
/// per-type branch validates streamID, payload length, and fields.
#[allow(dead_code)]
pub fn decode_frame(raw: &[u8]) -> Result<Frame, WireError> {
    if raw.len() < FRAME_HEADER_BYTES {
        return Err(WireError::FrameTooShort { len: raw.len() });
    }
    let version = raw[0];
    if version != STREAM_PROTOCOL_VERSION {
        return Err(WireError::UnsupportedVersion { version });
    }
    let ty = raw[1];
    let stream_id = read_u32(raw, 2);
    let length = read_u32(raw, 6);
    if length as usize > MAX_FRAME_PAYLOAD_BYTES {
        return Err(WireError::PayloadTooLarge { length });
    }
    if raw.len() != FRAME_HEADER_BYTES + length as usize {
        return Err(WireError::LengthMismatch {
            declared: length,
            actual: raw.len() - FRAME_HEADER_BYTES,
        });
    }
    let payload = &raw[FRAME_HEADER_BYTES..];
    let at = FRAME_HEADER_BYTES;
    match FrameType::from_u8(ty) {
        Some(FrameType::Open) => {
            assert_stream_id(stream_id)?;
            if length < 7 || length as usize > 6 + MAX_HOST_BYTES {
                return Err(WireError::InvalidOpenPayloadLength { length });
            }
            let port = read_u16(raw, at);
            assert_port(port)?;
            let initial_window = read_u32(raw, at + 2);
            assert_window(initial_window)?;
            let host = decode_utf8(&payload[6..])?;
            if !host_bytes_valid(host.as_bytes()) {
                return Err(WireError::InvalidOpenTargetHost);
            }
            Ok(Frame::Open {
                stream_id,
                host,
                port,
                initial_window,
            })
        }
        Some(FrameType::Opened) => {
            assert_stream_id(stream_id)?;
            if length != 4 {
                return Err(WireError::InvalidOpenedPayloadLength { length });
            }
            let initial_window = read_u32(raw, at);
            assert_window(initial_window)?;
            Ok(Frame::Opened { stream_id, initial_window })
        }
        Some(FrameType::Data) => {
            assert_stream_id(stream_id)?;
            if length < 1 {
                return Err(WireError::EmptyData);
            }
            Ok(Frame::Data {
                stream_id,
                data: payload.to_vec(),
            })
        }
        Some(FrameType::WindowUpdate) => {
            assert_stream_id(stream_id)?;
            if length != 4 {
                return Err(WireError::InvalidWindowUpdatePayloadLength { length });
            }
            let delta = read_u32(raw, at);
            assert_window(delta)?;
            Ok(Frame::WindowUpdate { stream_id, delta })
        }
        Some(FrameType::Fin) => {
            assert_stream_id(stream_id)?;
            if length != 0 {
                return Err(WireError::InvalidFinPayloadLength { length });
            }
            Ok(Frame::Fin { stream_id })
        }
        Some(FrameType::Reset) => {
            assert_stream_id(stream_id)?;
            if length < 2 || length as usize > 2 + MAX_REASON_BYTES {
                return Err(WireError::InvalidResetPayloadLength { length });
            }
            let code = ResetCode::from_u16_normalized(read_u16(raw, at));
            let reason = if length > 2 { decode_utf8(&payload[2..])? } else { String::new() };
            Ok(Frame::Reset { stream_id, code, reason })
        }
        Some(FrameType::Ping) | Some(FrameType::Pong) => {
            if stream_id != 0 {
                return Err(WireError::InvalidPingPongStreamId);
            }
            if length != 8 {
                return Err(WireError::InvalidPingPongPayloadLength { length });
            }
            let mut token = [0u8; 8];
            token.copy_from_slice(payload);
            if ty == FrameType::Ping.as_u8() {
                Ok(Frame::Ping { token })
            } else {
                Ok(Frame::Pong { token })
            }
        }
        Some(FrameType::GoAway) => {
            if stream_id != 0 {
                return Err(WireError::InvalidGoAwayStreamId);
            }
            if length < 2 || length as usize > 2 + MAX_REASON_BYTES {
                return Err(WireError::InvalidGoAwayPayloadLength { length });
            }
            let code = ResetCode::from_u16_normalized(read_u16(raw, at));
            let reason = if length > 2 { decode_utf8(&payload[2..])? } else { String::new() };
            Ok(Frame::GoAway { code, reason })
        }
        None => Err(WireError::UnknownFrameType { ty }),
    }
}

/// Incremental decoder for arbitrary chunk boundaries. Feed chunks
/// via [`FrameDecoder::push`]; each call returns every frame the
/// chunk completes, in wire order. Version and payload-cap errors
/// fire as soon as the 10-byte header is buffered (upstream
/// precedence `:194-203`); per-type validation fires via
/// [`decode_frame`] at frame completion. Any protocol error poisons
/// the decoder (upstream `protocolFail` GOAWAYs and shuts down,
/// `stream-mux.ts:615-620`): later calls return
/// [`WireError::Closed`]. [`FrameDecoder::finish`] validates EOF on
/// a frame boundary and is terminal either way.
#[derive(Debug, Default)]
#[allow(dead_code)]
pub struct FrameDecoder {
    buf: Vec<u8>,
    closed: bool,
}

#[allow(dead_code)]
impl FrameDecoder {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn pending_len(&self) -> usize {
        self.buf.len()
    }

    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    fn fail<T>(&mut self, error: WireError) -> Result<T, WireError> {
        self.closed = true;
        Err(error)
    }

    /// Feed one chunk; return all frames it completes, in order.
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<Frame>, WireError> {
        if self.closed {
            return Err(WireError::Closed);
        }
        self.buf.extend_from_slice(chunk);
        let mut frames = Vec::new();
        let mut cursor = 0;
        while self.buf.len() - cursor >= FRAME_HEADER_BYTES {
            let base = cursor;
            let version = self.buf[base];
            if version != STREAM_PROTOCOL_VERSION {
                return self.fail(WireError::UnsupportedVersion { version });
            }
            let length = u32::from_be_bytes([self.buf[base + 6], self.buf[base + 7], self.buf[base + 8], self.buf[base + 9]]);
            if length as usize > MAX_FRAME_PAYLOAD_BYTES {
                return self.fail(WireError::PayloadTooLarge { length });
            }
            let end = base + FRAME_HEADER_BYTES + length as usize;
            if self.buf.len() < end {
                break;
            }
            match decode_frame(&self.buf[base..end]) {
                Ok(frame) => frames.push(frame),
                Err(error) => return self.fail(error),
            }
            cursor = end;
        }
        if cursor > 0 {
            self.buf.drain(..cursor);
        }
        Ok(frames)
    }

    /// Signal EOF. `Ok(())` iff the stream ended on a frame boundary.
    pub fn finish(&mut self) -> Result<(), WireError> {
        if self.closed {
            return Err(WireError::Closed);
        }
        self.closed = true;
        if self.buf.is_empty() {
            return Ok(());
        }
        let want = if self.buf.len() < FRAME_HEADER_BYTES {
            FRAME_HEADER_BYTES
        } else {
            FRAME_HEADER_BYTES + read_u32(&self.buf, 6) as usize
        };
        Err(WireError::Truncated {
            have: self.buf.len(),
            want,
        })
    }
}

/// One-shot decode of a concatenated frame stream (incremental
/// semantics). For single-message semantics use [`decode_frame`].
#[allow(dead_code)]
pub fn decode_all(bytes: &[u8]) -> Result<Vec<Frame>, WireError> {
    let mut decoder = FrameDecoder::new();
    let frames = decoder.push(bytes)?;
    decoder.finish()?;
    Ok(frames)
}

/// Lifecycle of a demuxed stream (`stream-mux.ts:284`, `:726`).
/// Closed streams are removed from the table, upstream-style
/// (`cleanupStream` `:324-355`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum StreamStatus {
    /// OPEN exchanged, local connect / OPENED still pending.
    Opening,
    /// OPENED exchanged; DATA may flow both ways.
    Open,
}

/// Per-stream demux accounting (server-mux fields `:287-297`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub struct StreamState {
    stream_id: u32,
    status: StreamStatus,
    send_window: u32,
    recv_window: u32,
    consumed_since_credit: u32,
    inbound_fin: bool,
    outbound_fin: bool,
}

#[allow(dead_code)]
impl StreamState {
    #[must_use]
    pub fn stream_id(&self) -> u32 {
        self.stream_id
    }

    #[must_use]
    pub fn status(&self) -> StreamStatus {
        self.status
    }

    /// Credit the peer may still send us (`sendWindow`, `:287`).
    #[must_use]
    pub fn send_window(&self) -> u32 {
        self.send_window
    }

    /// Credit we have advertised minus DATA not yet credited back
    /// (`recvWindow`, `:288`).
    #[must_use]
    pub fn recv_window(&self) -> u32 {
        self.recv_window
    }

    /// DATA bytes delivered locally, awaiting a credit flush (`:289`).
    #[must_use]
    pub fn consumed_since_credit(&self) -> u32 {
        self.consumed_since_credit
    }

    #[must_use]
    pub fn inbound_fin(&self) -> bool {
        self.inbound_fin
    }

    #[must_use]
    pub fn outbound_fin(&self) -> bool {
        self.outbound_fin
    }
}

/// Demux failures. Where upstream cleans the stream up with
/// RESET(PROTOCOL_ERROR) / LIMIT_EXCEEDED (`stream-mux.ts:533-545`,
/// `:578-581`, `:374-401`), the demux drops the stream and returns
/// the kind; mapping kinds to wire frames is the future mux's job.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub enum DemuxError {
    /// `Duplicate streamID {stream_id}.` (`stream-mux.ts:371`)
    DuplicateStreamId { stream_id: u32 },
    /// Stream cap hit (`:374-382`); upstream RESET reason
    /// "Browser attachment stream limit exceeded."
    TooManyStreams { max_streams: usize },
    /// No such stream in the table.
    UnknownStream { stream_id: u32 },
    /// `Invalid streamID: {stream_id}.` (defensive; the codec
    /// layer enforces this first, `stream-wire.ts:291`)
    InvalidStreamId { stream_id: u32 },
    /// `Invalid window/credit size: {bytes}.` (defensive,
    /// `stream-wire.ts:303`)
    InvalidWindow { bytes: u32 },
    /// Operation needs an `Open` stream (DATA/note_sent/flush on an
    /// `Opening` stream, OPENED/complete on an `Open` one is
    /// [`DemuxError::InvalidTransition`]). DATA here mirrors
    /// "DATA on non-writable stream." (`stream-mux.ts:534`).
    StreamNotOpen { stream_id: u32 },
    /// OPENED/complete_open on a stream already `Open`.
    InvalidTransition { stream_id: u32, status: StreamStatus },
    /// DATA after peer FIN; upstream folds this into
    /// "DATA on non-writable stream." (`stream-mux.ts:533-536`)
    DataAfterFin { stream_id: u32 },
    /// Zero-length DATA accounting (codec forbids it, `:143-145`).
    EmptyData { stream_id: u32 },
    /// `len` exceeds the receive window (`stream-mux.ts:538-541`):
    /// "Stream receive window exceeded."
    RecvWindowExceeded { stream_id: u32, len: usize, recv_window: u32 },
    /// Local send beyond the peer's credit (writer-side guard;
    /// upstream only ever sends `min(chunk, sendWindow)`, `:428`).
    SendWindowExceeded { stream_id: u32, len: usize, send_window: u32 },
    /// WINDOW_UPDATE past the 4 MiB cap (`stream-mux.ts:578-581`):
    /// "Send window overflow."
    SendWindowOverflow { stream_id: u32, send_window: u32, delta: u32 },
    /// Demux closed (`close_all` called).
    Closed,
}

impl fmt::Display for DemuxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateStreamId { stream_id } => write!(f, "Duplicate streamID {stream_id}."),
            Self::TooManyStreams { max_streams } => {
                write!(f, "Browser attachment stream limit exceeded. (max {max_streams})")
            }
            Self::UnknownStream { stream_id } => write!(f, "unknown streamID: {stream_id}"),
            Self::InvalidStreamId { stream_id } => write!(f, "Invalid streamID: {stream_id}."),
            Self::InvalidWindow { bytes } => write!(f, "Invalid window/credit size: {bytes}."),
            Self::StreamNotOpen { stream_id } => write!(f, "stream {stream_id} is not open"),
            Self::InvalidTransition { stream_id, status } => {
                write!(f, "invalid transition for stream {stream_id} in status {status:?}")
            }
            Self::DataAfterFin { stream_id } => write!(f, "DATA on non-writable stream {stream_id}."),
            Self::EmptyData { stream_id } => write!(f, "DATA frame must carry at least 1 byte. (stream {stream_id})"),
            Self::RecvWindowExceeded {
                stream_id,
                len,
                recv_window,
            } => write!(
                f,
                "Stream receive window exceeded. (stream {stream_id}, len {len}, recvWindow {recv_window})"
            ),
            Self::SendWindowExceeded {
                stream_id,
                len,
                send_window,
            } => write!(f, "send window exceeded. (stream {stream_id}, len {len}, sendWindow {send_window})"),
            Self::SendWindowOverflow {
                stream_id,
                send_window,
                delta,
            } => write!(
                f,
                "Send window overflow. (stream {stream_id}, sendWindow {send_window}, delta {delta})"
            ),
            Self::Closed => write!(f, "stream demux is closed"),
        }
    }
}

impl std::error::Error for DemuxError {}

/// Multiplexed stream-id table with credit accounting. Generic over
/// role at the frame level; method semantics follow the server mux
/// (`stream-mux.ts:369-605`) — e.g. WINDOW_UPDATE is accepted while
/// `Opening` (server `:577` checks only closed; the client mux
/// requires `open`, `:1035`). The pending-connect cap
/// (`MAX_PENDING_CONNECTS_PER_ATTACHMENT`, `:374-401`) is not
/// modelled: `Opening` streams count toward `max_streams` only.
#[derive(Debug)]
#[allow(dead_code)]
pub struct Demux {
    streams: HashMap<u32, StreamState>,
    max_streams: usize,
    recv_window: u32,
    credit_batch_bytes: u32,
    closed: bool,
}

#[allow(dead_code)]
impl Demux {
    /// Server defaults: receive window 1.5 MiB, 128 streams
    /// (`stream-wire.ts:12`, `:26`).
    #[must_use]
    pub fn new() -> Self {
        Self::with_limits(DEFAULT_STREAM_WINDOW_BYTES, MAX_STREAMS_PER_ATTACHMENT)
    }

    /// Custom limits, clamped like `resolveConfig`
    /// (`stream-mux.ts:82-97`): window into `[4096, 4 MiB]`, batch =
    /// `min(256 KiB, window / 4)` (≥ 1), streams ≥ 1.
    #[must_use]
    pub fn with_limits(recv_window: u32, max_streams: usize) -> Self {
        let recv_window = recv_window.clamp(4096, MAX_STREAM_WINDOW_BYTES);
        let credit_batch_bytes = (256 * 1024).min(recv_window / 4).max(1);
        Self {
            streams: HashMap::new(),
            max_streams: max_streams.max(1),
            recv_window,
            credit_batch_bytes,
            closed: false,
        }
    }

    #[must_use]
    pub fn active_streams(&self) -> usize {
        self.streams.len()
    }

    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Local receive window advertised in OPEN/OPENED.
    #[must_use]
    pub fn recv_window(&self) -> u32 {
        self.recv_window
    }

    #[must_use]
    pub fn credit_batch_bytes(&self) -> u32 {
        self.credit_batch_bytes
    }

    #[must_use]
    pub fn max_streams(&self) -> usize {
        self.max_streams
    }

    #[must_use]
    pub fn stream(&self, stream_id: u32) -> Option<&StreamState> {
        self.streams.get(&stream_id)
    }

    fn ensure_open(&self) -> Result<(), DemuxError> {
        if self.closed { Err(DemuxError::Closed) } else { Ok(()) }
    }

    /// Register a stream on OPEN (`stream-mux.ts:404-419`): status
    /// `Opening`, send window = peer's advertised window, receive
    /// window = local. Duplicate ids and the stream cap are checked
    /// in upstream order (`:370-382`). The caller completes the open
    /// ([`Demux::complete_open`] server-side after connect, or
    /// [`Demux::handle_opened`] client-side on OPENED `:991-1000`).
    pub fn register_open(&mut self, stream_id: u32, peer_initial_window: u32) -> Result<(), DemuxError> {
        self.ensure_open()?;
        assert_stream_id(stream_id).map_err(|_| DemuxError::InvalidStreamId { stream_id })?;
        assert_window(peer_initial_window).map_err(|_| DemuxError::InvalidWindow {
            bytes: peer_initial_window,
        })?;
        if self.streams.contains_key(&stream_id) {
            return Err(DemuxError::DuplicateStreamId { stream_id });
        }
        if self.streams.len() >= self.max_streams {
            return Err(DemuxError::TooManyStreams {
                max_streams: self.max_streams,
            });
        }
        self.streams.insert(
            stream_id,
            StreamState {
                stream_id,
                status: StreamStatus::Opening,
                send_window: peer_initial_window,
                recv_window: self.recv_window,
                consumed_since_credit: 0,
                inbound_fin: false,
                outbound_fin: false,
            },
        );
        Ok(())
    }

    /// Server-side: local target connected, stream now `Open`
    /// (send window already set from OPEN, `stream-mux.ts:467`).
    pub fn complete_open(&mut self, stream_id: u32) -> Result<(), DemuxError> {
        self.ensure_open()?;
        let stream = self.streams.get_mut(&stream_id).ok_or(DemuxError::UnknownStream { stream_id })?;
        if stream.status != StreamStatus::Opening {
            return Err(DemuxError::InvalidTransition {
                stream_id,
                status: stream.status,
            });
        }
        stream.status = StreamStatus::Open;
        Ok(())
    }

    /// Client-side OPENED (`stream-mux.ts:991-1000`): `Opening` →
    /// `Open`, send window = OPENED's initial window.
    pub fn handle_opened(&mut self, stream_id: u32, initial_window: u32) -> Result<(), DemuxError> {
        self.ensure_open()?;
        assert_window(initial_window).map_err(|_| DemuxError::InvalidWindow { bytes: initial_window })?;
        let stream = self.streams.get_mut(&stream_id).ok_or(DemuxError::UnknownStream { stream_id })?;
        if stream.status != StreamStatus::Opening {
            return Err(DemuxError::InvalidTransition {
                stream_id,
                status: stream.status,
            });
        }
        stream.status = StreamStatus::Open;
        stream.send_window = initial_window;
        Ok(())
    }

    /// Inbound DATA accounting (`stream-mux.ts:530-549`): the stream
    /// must be `Open` with no inbound FIN, and `len` must fit the
    /// receive window. Violations drop the stream (upstream
    /// RESET(PROTOCOL_ERROR) cleanup, `:533-541`); unknown streams
    /// error without side effects (upstream silently returns, `:532`).
    pub fn handle_data(&mut self, stream_id: u32, len: usize) -> Result<(), DemuxError> {
        self.ensure_open()?;
        let Some(stream) = self.streams.get(&stream_id) else {
            return Err(DemuxError::UnknownStream { stream_id });
        };
        if len == 0 {
            return Err(DemuxError::EmptyData { stream_id });
        }
        if stream.status != StreamStatus::Open {
            self.streams.remove(&stream_id);
            return Err(DemuxError::StreamNotOpen { stream_id });
        }
        if stream.inbound_fin {
            self.streams.remove(&stream_id);
            return Err(DemuxError::DataAfterFin { stream_id });
        }
        let recv_window = stream.recv_window;
        if len as u64 > u64::from(recv_window) {
            self.streams.remove(&stream_id);
            return Err(DemuxError::RecvWindowExceeded {
                stream_id,
                len,
                recv_window,
            });
        }
        let stream = self.streams.get_mut(&stream_id).expect("checked above");
        stream.recv_window -= len as u32;
        stream.consumed_since_credit += len as u32;
        Ok(())
    }

    /// After the local side drained delivered DATA (target write /
    /// reader consumption, `stream-mux.ts:563-569`, `:858-868`):
    /// once `consumed_since_credit` reaches the credit batch, return
    /// the delta to advertise in WINDOW_UPDATE and restore the
    /// receive window; otherwise 0. No credit after inbound FIN.
    pub fn flush_credit(&mut self, stream_id: u32) -> Result<u32, DemuxError> {
        self.ensure_open()?;
        let stream = self.streams.get_mut(&stream_id).ok_or(DemuxError::UnknownStream { stream_id })?;
        if stream.status != StreamStatus::Open {
            return Err(DemuxError::StreamNotOpen { stream_id });
        }
        if stream.inbound_fin || stream.consumed_since_credit < self.credit_batch_bytes {
            return Ok(0);
        }
        let delta = stream.consumed_since_credit;
        stream.consumed_since_credit = 0;
        stream.recv_window = stream.recv_window.saturating_add(delta);
        Ok(delta)
    }

    /// Inbound WINDOW_UPDATE (`stream-mux.ts:573-590`): credit past
    /// the 4 MiB cap drops the stream ("Send window overflow.").
    pub fn handle_window_update(&mut self, stream_id: u32, delta: u32) -> Result<(), DemuxError> {
        self.ensure_open()?;
        let Some(stream) = self.streams.get(&stream_id) else {
            return Err(DemuxError::UnknownStream { stream_id });
        };
        if delta == 0 || delta > MAX_STREAM_WINDOW_BYTES {
            let send_window = stream.send_window;
            self.streams.remove(&stream_id);
            return Err(DemuxError::SendWindowOverflow {
                stream_id,
                send_window,
                delta,
            });
        }
        if u64::from(stream.send_window) + u64::from(delta) > u64::from(MAX_STREAM_WINDOW_BYTES) {
            let send_window = stream.send_window;
            self.streams.remove(&stream_id);
            return Err(DemuxError::SendWindowOverflow {
                stream_id,
                send_window,
                delta,
            });
        }
        if let Some(stream) = self.streams.get_mut(&stream_id) {
            stream.send_window += delta;
        }
        Ok(())
    }

    /// Local send accounting: debit `len` from the peer's credit
    /// (`stream-mux.ts:428-433` sends at most the credit). Errors
    /// leave the stream in place.
    pub fn note_sent(&mut self, stream_id: u32, len: usize) -> Result<(), DemuxError> {
        self.ensure_open()?;
        let stream = self.streams.get_mut(&stream_id).ok_or(DemuxError::UnknownStream { stream_id })?;
        if len == 0 {
            return Err(DemuxError::EmptyData { stream_id });
        }
        if stream.status != StreamStatus::Open {
            return Err(DemuxError::StreamNotOpen { stream_id });
        }
        if len as u64 > u64::from(stream.send_window) {
            return Err(DemuxError::SendWindowExceeded {
                stream_id,
                len,
                send_window: stream.send_window,
            });
        }
        stream.send_window -= len as u32;
        Ok(())
    }

    /// Inbound FIN (`stream-mux.ts:592-599`): sets the half-close
    /// flag. Returns `true` when both FINs are in and the stream
    /// was finished/removed (`maybeFinishStream` `:357-361`).
    /// Duplicate FINs are ignored (`Ok(false)`); FIN while
    /// `Opening` is ignored upstream (`:594`) and errors here
    /// without side effects.
    pub fn handle_fin(&mut self, stream_id: u32) -> Result<bool, DemuxError> {
        self.ensure_open()?;
        let stream = self.streams.get_mut(&stream_id).ok_or(DemuxError::UnknownStream { stream_id })?;
        if stream.status != StreamStatus::Open {
            return Err(DemuxError::StreamNotOpen { stream_id });
        }
        if stream.inbound_fin {
            return Ok(false);
        }
        stream.inbound_fin = true;
        if stream.outbound_fin {
            self.streams.remove(&stream_id);
            return Ok(true);
        }
        Ok(false)
    }

    /// Local FIN sent (caller sends it after its outbound queue
    /// drains, `stream-mux.ts:444-449`). Returns `true` when both
    /// FINs are in and the stream was finished/removed.
    pub fn mark_outbound_fin(&mut self, stream_id: u32) -> Result<bool, DemuxError> {
        self.ensure_open()?;
        let stream = self.streams.get_mut(&stream_id).ok_or(DemuxError::UnknownStream { stream_id })?;
        if stream.status != StreamStatus::Open {
            return Err(DemuxError::StreamNotOpen { stream_id });
        }
        if stream.outbound_fin {
            return Ok(false);
        }
        stream.outbound_fin = true;
        if stream.inbound_fin {
            self.streams.remove(&stream_id);
            return Ok(true);
        }
        Ok(false)
    }

    /// Inbound RESET (`stream-mux.ts:601-605`): drop the stream.
    /// Returns whether it existed (upstream silently returns when
    /// absent).
    #[must_use]
    pub fn handle_reset(&mut self, stream_id: u32) -> bool {
        self.streams.remove(&stream_id).is_some()
    }

    /// Remove a stream without a wire reply; returns whether it
    /// existed.
    #[must_use]
    pub fn remove(&mut self, stream_id: u32) -> bool {
        self.streams.remove(&stream_id).is_some()
    }

    /// GOAWAY / shutdown (`stream-mux.ts:659-681`): drop every
    /// stream and close the demux. Later registrations fail with
    /// [`DemuxError::Closed`].
    pub fn close_all(&mut self) {
        self.streams.clear();
        self.closed = true;
    }
}

impl Default for Demux {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Seeded LCG (Numerical Recipes constants, carrier-style);
    /// deterministic, no rand dependency.
    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            self.0 >> 33
        }
    }

    fn stream_of(frames: &[Frame]) -> Vec<u8> {
        let mut out = Vec::new();
        for frame in frames {
            encode_frame_into(frame, &mut out).unwrap();
        }
        out
    }

    fn sample_frames() -> Vec<Frame> {
        vec![
            Frame::Open {
                stream_id: 1,
                host: "127.0.0.1".to_owned(),
                port: 41_234,
                initial_window: 4096,
            },
            Frame::Opened {
                stream_id: 1,
                initial_window: DEFAULT_STREAM_WINDOW_BYTES,
            },
            Frame::Data {
                stream_id: 1,
                data: vec![120],
            },
            Frame::Data {
                stream_id: 3,
                data: vec![0xaa; 300],
            },
            Frame::WindowUpdate { stream_id: 1, delta: 1024 },
            Frame::Ping {
                token: [1, 2, 3, 4, 5, 6, 7, 8],
            },
            Frame::Pong {
                token: [8, 7, 6, 5, 4, 3, 2, 1],
            },
            Frame::Fin { stream_id: 1 },
            Frame::Reset {
                stream_id: 3,
                code: ResetCode::ProtocolError,
                reason: "bad frame".to_owned(),
            },
            Frame::GoAway {
                code: ResetCode::AttachmentClosed,
                reason: "replaced".to_owned(),
            },
        ]
    }

    fn decode_in_chunks(stream: &[u8], chunk_sizes: &[usize]) -> Vec<Frame> {
        let mut decoder = FrameDecoder::new();
        let mut got = Vec::new();
        let mut pos = 0;
        let mut i = 0;
        while pos < stream.len() {
            let n = chunk_sizes[i % chunk_sizes.len()].max(1).min(stream.len() - pos);
            got.extend(decoder.push(&stream[pos..pos + n]).unwrap());
            pos += n;
            i += 1;
        }
        assert_eq!(decoder.finish(), Ok(()));
        got
    }

    #[test]
    fn roundtrip_test_exchange_open_opened_data() {
        // browser-tunnel.test.ts:188-199 exchange shape.
        let open = Frame::Open {
            stream_id: 1,
            host: "127.0.0.1".to_owned(),
            port: 41_234,
            initial_window: 4096,
        };
        let opened = Frame::Opened {
            stream_id: 1,
            initial_window: DEFAULT_STREAM_WINDOW_BYTES,
        };
        let ping_data = Frame::Data {
            stream_id: 1,
            data: vec![120],
        };
        for frame in [&open, &opened, &ping_data] {
            assert_eq!(decode_frame(&encode_frame(frame).unwrap()).unwrap(), *frame);
        }
        let frames = sample_frames();
        for frame in &frames {
            assert_eq!(decode_frame(&encode_frame(frame).unwrap()).unwrap(), *frame);
        }
        assert_eq!(decode_all(&stream_of(&frames)).unwrap(), frames);
    }

    #[test]
    fn exact_wire_bytes() {
        // OPEN: 01 01 | streamID BE | len BE (6+9) | port BE | win BE | host
        let mut expected = vec![0x01, 0x01, 0, 0, 0, 1, 0, 0, 0, 15, 0xA1, 0x1A, 0, 0, 0x10, 0x00];
        expected.extend_from_slice(b"127.0.0.1");
        let open = Frame::Open {
            stream_id: 1,
            host: "127.0.0.1".to_owned(),
            port: 0xA11A,
            initial_window: 4096,
        };
        assert_eq!(encode_frame(&open).unwrap(), expected);
        assert_eq!(decode_frame(&expected).unwrap(), open);

        // OPENED: len 4, window 1.5MiB = 0x180000.
        let opened = Frame::Opened {
            stream_id: 1,
            initial_window: 1536 * 1024,
        };
        assert_eq!(
            encode_frame(&opened).unwrap(),
            vec![0x01, 0x02, 0, 0, 0, 1, 0, 0, 0, 4, 0x00, 0x18, 0x00, 0x00]
        );

        // DATA [120] on stream 1.
        let data = Frame::Data {
            stream_id: 1,
            data: vec![120],
        };
        assert_eq!(encode_frame(&data).unwrap(), vec![0x01, 0x03, 0, 0, 0, 1, 0, 0, 0, 1, 120]);

        // WINDOW_UPDATE delta 1024 on stream 1.
        let wu = Frame::WindowUpdate { stream_id: 1, delta: 1024 };
        assert_eq!(encode_frame(&wu).unwrap(), vec![0x01, 0x04, 0, 0, 0, 1, 0, 0, 0, 4, 0, 0, 4, 0]);

        // FIN stream 1: header only.
        assert_eq!(
            encode_frame(&Frame::Fin { stream_id: 1 }).unwrap(),
            vec![0x01, 0x05, 0, 0, 0, 1, 0, 0, 0, 0]
        );

        // RESET stream 3, PROTOCOL_ERROR(4), "bad".
        let reset = Frame::Reset {
            stream_id: 3,
            code: ResetCode::ProtocolError,
            reason: "bad".to_owned(),
        };
        let mut expected = vec![0x01, 0x06, 0, 0, 0, 3, 0, 0, 0, 5, 0, 4];
        expected.extend_from_slice(b"bad");
        assert_eq!(encode_frame(&reset).unwrap(), expected);
        assert_eq!(decode_frame(&expected).unwrap(), reset);

        // PING/PONG streamID 0, 8-byte token.
        let ping = Frame::Ping {
            token: [1, 2, 3, 4, 5, 6, 7, 8],
        };
        assert_eq!(
            encode_frame(&ping).unwrap(),
            vec![0x01, 0x07, 0, 0, 0, 0, 0, 0, 0, 8, 1, 2, 3, 4, 5, 6, 7, 8]
        );
        assert_eq!(ping.stream_id(), 0);
        assert_eq!(ping.frame_type(), FrameType::Ping);

        // GOAWAY streamID 0, ATTACHMENT_CLOSED(5), "replaced".
        let goaway = Frame::GoAway {
            code: ResetCode::AttachmentClosed,
            reason: "replaced".to_owned(),
        };
        let mut expected = vec![0x01, 0x09, 0, 0, 0, 0, 0, 0, 0, 10, 0, 5];
        expected.extend_from_slice(b"replaced");
        assert_eq!(encode_frame(&goaway).unwrap(), expected);
        assert_eq!(decode_frame(&expected).unwrap(), goaway);
    }

    #[test]
    fn split_property_exhaustive_two_splits_and_byte_at_a_time() {
        let frames = vec![
            Frame::Open {
                stream_id: 1,
                host: "127.0.0.1".to_owned(),
                port: 80,
                initial_window: 4096,
            },
            Frame::Data {
                stream_id: 1,
                data: vec![1, 2, 3],
            },
            Frame::Ping { token: [9; 8] },
            Frame::Fin { stream_id: 1 },
        ];
        let stream = stream_of(&frames);
        for cut in 0..=stream.len() {
            let mut decoder = FrameDecoder::new();
            let mut got = decoder.push(&stream[..cut]).unwrap();
            got.extend(decoder.push(&stream[cut..]).unwrap());
            assert_eq!(decoder.finish(), Ok(()), "cut {cut}");
            assert_eq!(got, frames, "cut {cut}");
        }
        assert_eq!(decode_in_chunks(&stream, &[1]), frames);
        assert_eq!(decode_in_chunks(&stream, &[3, 1, 7, 2]), frames);
    }

    #[test]
    fn split_property_seeded_lcg_random_chunks() {
        let mut lcg = Lcg(0x5eed_1234_5678_9abc);
        let mut frames = sample_frames();
        for &len in &[1usize, 17, 1024, 16_384, MAX_FRAME_PAYLOAD_BYTES] {
            frames.push(Frame::Data {
                stream_id: 7,
                data: (0..len).map(|_| (lcg.next() % 251) as u8).collect(),
            });
        }
        let stream = stream_of(&frames);
        assert_eq!(decode_all(&stream).unwrap(), frames);
        for _trial in 0..25 {
            let mut chunks = Vec::new();
            let mut remaining = stream.len();
            while remaining > 0 {
                let n = usize::try_from(lcg.next() % 8192 + 1).unwrap();
                chunks.push(n);
                remaining = remaining.saturating_sub(n);
            }
            assert_eq!(decode_in_chunks(&stream, &chunks), frames);
        }
    }

    #[test]
    fn interleaved_streams_demux_ordering_and_credits() {
        // Small window so the credit batch (window/4) is reachable:
        // recv 4096 -> batch 1024.
        let mut demux = Demux::with_limits(4096, 128);
        assert_eq!(demux.register_open(1, 4096), Ok(()));
        assert_eq!(demux.register_open(3, 4096), Ok(()));
        assert_eq!(demux.active_streams(), 2);
        assert_eq!(demux.stream(1).unwrap().status(), StreamStatus::Opening);
        assert_eq!(demux.stream(1).unwrap().send_window(), 4096);
        assert_eq!(demux.stream(1).unwrap().recv_window(), 4096);
        assert_eq!(demux.complete_open(1), Ok(()));
        assert_eq!(demux.complete_open(3), Ok(()));

        // Interleaved DATA: per-stream order preserved, windows debit.
        let mut seen: Vec<(u32, usize)> = Vec::new();
        for (id, len) in [(1, 512usize), (3, 100), (1, 512), (3, 200), (1, 10)] {
            demux.handle_data(id, len).unwrap();
            seen.push((id, len));
        }
        assert_eq!(seen, vec![(1, 512), (3, 100), (1, 512), (3, 200), (1, 10)]);
        assert_eq!(demux.stream(1).unwrap().recv_window(), 4096 - 1034);
        assert_eq!(demux.stream(3).unwrap().recv_window(), 4096 - 300);
        assert_eq!(demux.stream(1).unwrap().consumed_since_credit(), 1034);

        // Below batch on stream 3: no credit. Stream 1 hits 1034 >= 1024.
        assert_eq!(demux.flush_credit(3), Ok(0));
        assert_eq!(demux.flush_credit(1), Ok(1034));
        assert_eq!(demux.stream(1).unwrap().recv_window(), 4096);
        assert_eq!(demux.stream(1).unwrap().consumed_since_credit(), 0);

        // WINDOW_UPDATE tops up send credit; note_sent debits it.
        demux.handle_window_update(1, 2048).unwrap();
        assert_eq!(demux.stream(1).unwrap().send_window(), 4096 + 2048);
        demux.note_sent(1, 1000).unwrap();
        assert_eq!(demux.stream(1).unwrap().send_window(), 4096 + 2048 - 1000);

        // Half-close: inbound FIN alone does not finish stream 1.
        assert_eq!(demux.handle_fin(1), Ok(false));
        assert!(demux.stream(1).unwrap().inbound_fin());
        assert_eq!(demux.handle_fin(1), Ok(false), "duplicate FIN ignored");
        assert_eq!(demux.flush_credit(1), Ok(0), "no credit after FIN");
        assert_eq!(demux.mark_outbound_fin(1), Ok(true), "both FINs finish");
        assert!(demux.stream(1).is_none());
        assert_eq!(demux.active_streams(), 1);

        // RESET drops stream 3; unknown RESET is a silent no-op.
        assert!(demux.handle_reset(3));
        assert!(!demux.handle_reset(3));
        assert_eq!(demux.active_streams(), 0);
    }

    #[test]
    fn client_side_opened_flow() {
        let mut demux = Demux::with_limits(DEFAULT_CLIENT_STREAM_WINDOW_BYTES, 128);
        assert_eq!(demux.register_open(5, 0), Err(DemuxError::InvalidWindow { bytes: 0 }));
        // register_open validates the peer window like the codec
        // (OPEN initialWindow comes from a decoded frame, always valid).
        demux.register_open(5, 4096).unwrap();
        assert_eq!(demux.stream(5).unwrap().send_window(), 4096);
        demux.handle_opened(5, 1536 * 1024).unwrap();
        assert_eq!(demux.stream(5).unwrap().status(), StreamStatus::Open);
        assert_eq!(demux.stream(5).unwrap().send_window(), 1536 * 1024);
        assert_eq!(
            demux.handle_opened(5, 4096),
            Err(DemuxError::InvalidTransition {
                stream_id: 5,
                status: StreamStatus::Open
            })
        );
    }

    #[test]
    fn oversized_errors() {
        // Encode: DATA above the 64 KiB cap, empty DATA, bad windows.
        assert_eq!(
            encode_frame(&Frame::Data {
                stream_id: 1,
                data: vec![0u8; MAX_FRAME_PAYLOAD_BYTES + 1],
            }),
            Err(WireError::InvalidDataLength {
                length: MAX_FRAME_PAYLOAD_BYTES + 1
            })
        );
        assert_eq!(
            encode_frame(&Frame::Data {
                stream_id: 1,
                data: Vec::new(),
            }),
            Err(WireError::InvalidDataLength { length: 0 })
        );
        assert_eq!(
            encode_frame(&Frame::Opened {
                stream_id: 1,
                initial_window: 0,
            }),
            Err(WireError::InvalidWindow { bytes: 0 })
        );
        assert_eq!(
            encode_frame(&Frame::WindowUpdate {
                stream_id: 1,
                delta: MAX_STREAM_WINDOW_BYTES + 1,
            }),
            Err(WireError::InvalidWindow {
                bytes: MAX_STREAM_WINDOW_BYTES + 1
            })
        );

        // Decode: header declares 65537 payload bytes.
        let mut oversized = vec![0x01, 0x03, 0, 0, 0, 1];
        oversized.extend_from_slice(&65_537u32.to_be_bytes());
        assert_eq!(decode_frame(&oversized), Err(WireError::PayloadTooLarge { length: 65_537 }));
        // Incremental: rejected from the header alone, then poisoned.
        let mut decoder = FrameDecoder::new();
        assert_eq!(decoder.push(&oversized), Err(WireError::PayloadTooLarge { length: 65_537 }));
        assert_eq!(decoder.push(&[1]), Err(WireError::Closed));

        // Exact-length semantics: trailing byte is a mismatch for
        // decode_frame, fine for the concatenated-stream decoder.
        let mut two = encode_frame(&Frame::Fin { stream_id: 1 }).unwrap();
        two.push(0xaa);
        assert_eq!(decode_frame(&two), Err(WireError::LengthMismatch { declared: 0, actual: 1 }));

        // Boundary: maximal DATA roundtrips.
        let max = Frame::Data {
            stream_id: 1,
            data: vec![0xab; MAX_FRAME_PAYLOAD_BYTES],
        };
        let framed = encode_frame(&max).unwrap();
        assert_eq!(framed.len(), FRAME_HEADER_BYTES + MAX_FRAME_PAYLOAD_BYTES);
        assert_eq!(decode_frame(&framed).unwrap(), max);
        assert_eq!(MAX_WS_FRAME_BYTES, MAX_FRAME_PAYLOAD_BYTES + FRAME_HEADER_BYTES + 1024);
    }

    #[test]
    fn truncated_and_header_errors() {
        // One-shot short frame.
        assert_eq!(decode_frame(&[0x01, 0x03, 0]), Err(WireError::FrameTooShort { len: 3 }));
        assert_eq!(decode_frame(&[]), Err(WireError::FrameTooShort { len: 0 }));

        // Bad version (decode + incremental header check in order).
        let mut bad_version = encode_frame(&Frame::Fin { stream_id: 1 }).unwrap();
        bad_version[0] = 2;
        assert_eq!(decode_frame(&bad_version), Err(WireError::UnsupportedVersion { version: 2 }));
        let mut decoder = FrameDecoder::new();
        assert_eq!(decoder.push(&bad_version[..5]), Ok(Vec::<Frame>::new()));
        assert_eq!(decoder.push(&bad_version[5..]), Err(WireError::UnsupportedVersion { version: 2 }));

        // Unknown type byte.
        let mut bad_type = encode_frame(&Frame::Fin { stream_id: 1 }).unwrap();
        bad_type[1] = 0x42;
        assert_eq!(decode_frame(&bad_type), Err(WireError::UnknownFrameType { ty: 0x42 }));

        // finish() mid-header: have 5, want 10. Terminal afterwards.
        let mut decoder = FrameDecoder::new();
        assert_eq!(decoder.push(&[0x01, 0x03, 0, 0, 0]), Ok(Vec::<Frame>::new()));
        assert_eq!(decoder.pending_len(), 5);
        assert_eq!(decoder.finish(), Err(WireError::Truncated { have: 5, want: 10 }));
        assert_eq!(decoder.push(&[1]), Err(WireError::Closed));
        assert_eq!(decoder.finish(), Err(WireError::Closed));

        // finish() mid-payload: header promises 4, 1 arrived.
        let mut decoder = FrameDecoder::new();
        let partial = vec![0x01, 0x02, 0, 0, 0, 1, 0, 0, 0, 4, 0x00];
        assert_eq!(decoder.push(&partial), Ok(Vec::<Frame>::new()));
        assert_eq!(decoder.pending_len(), 11);
        assert_eq!(decoder.finish(), Err(WireError::Truncated { have: 11, want: 14 }));

        // decode_all surfaces the same truncated kind.
        assert_eq!(decode_all(&[0x01, 0x03]), Err(WireError::Truncated { have: 2, want: 10 }));
        assert_eq!(decode_all(&[]), Ok(Vec::<Frame>::new()));

        // Clean finish, then Closed.
        let mut decoder = FrameDecoder::new();
        assert_eq!(
            decoder.push(&encode_frame(&Frame::Fin { stream_id: 9 }).unwrap()),
            Ok(vec![Frame::Fin { stream_id: 9 }])
        );
        assert_eq!(decoder.finish(), Ok(()));
        assert!(decoder.is_closed());
        assert_eq!(decoder.push(&[0]), Err(WireError::Closed));
    }

    #[test]
    fn per_type_validation_errors() {
        // streamID 0 where forbidden, nonzero where required.
        assert_eq!(
            encode_frame(&Frame::Fin { stream_id: 0 }),
            Err(WireError::InvalidStreamId { stream_id: 0 })
        );
        let mut ping_bad_id = encode_frame(&Frame::Ping { token: [0; 8] }).unwrap();
        ping_bad_id[5] = 7;
        assert_eq!(decode_frame(&ping_bad_id), Err(WireError::InvalidPingPongStreamId));

        // Port 0.
        assert_eq!(
            encode_frame(&Frame::Open {
                stream_id: 1,
                host: "127.0.0.1".to_owned(),
                port: 0,
                initial_window: 4096,
            }),
            Err(WireError::InvalidPort { port: 0 })
        );

        // Hosts: empty, space, slash, too long (encode keeps message).
        for host in ["", "exa mple.com", "a/b", &"a".repeat(MAX_HOST_BYTES + 1)] {
            assert_eq!(
                encode_frame(&Frame::Open {
                    stream_id: 1,
                    host: host.to_owned(),
                    port: 80,
                    initial_window: 4096,
                }),
                Err(WireError::InvalidOpenHost { host: host.to_owned() }),
                "host {host:?}"
            );
        }
        // Boundary host of exactly 253 bytes roundtrips.
        let long_host = Frame::Open {
            stream_id: 1,
            host: "a".repeat(MAX_HOST_BYTES),
            port: 80,
            initial_window: 4096,
        };
        assert_eq!(decode_frame(&encode_frame(&long_host).unwrap()).unwrap(), long_host);

        // Decode: host byte outside the pattern.
        let mut bad_host = encode_frame(&Frame::Open {
            stream_id: 1,
            host: "127.0.0.1".to_owned(),
            port: 80,
            initial_window: 4096,
        })
        .unwrap();
        *bad_host.last_mut().unwrap() = b'/';
        assert_eq!(decode_frame(&bad_host), Err(WireError::InvalidOpenTargetHost));

        // Decode: invalid UTF-8 host.
        let mut bad_utf8 = encode_frame(&Frame::Open {
            stream_id: 1,
            host: "127.0.0.1".to_owned(),
            port: 80,
            initial_window: 4096,
        })
        .unwrap();
        *bad_utf8.last_mut().unwrap() = 0xff;
        assert_eq!(decode_frame(&bad_utf8), Err(WireError::InvalidUtf8));

        // Per-type payload lengths.
        let opened_len3 = {
            let mut v = encode_frame(&Frame::Opened {
                stream_id: 1,
                initial_window: 4096,
            })
            .unwrap();
            v.truncate(13);
            v[9] = 3;
            v
        };
        assert_eq!(decode_frame(&opened_len3), Err(WireError::InvalidOpenedPayloadLength { length: 3 }));
        let fin_len1 = {
            let mut v = encode_frame(&Frame::Fin { stream_id: 1 }).unwrap();
            v[9] = 1;
            v.push(0);
            v
        };
        assert_eq!(decode_frame(&fin_len1), Err(WireError::InvalidFinPayloadLength { length: 1 }));
        let data_empty = {
            let mut v = encode_frame(&Frame::Fin { stream_id: 1 }).unwrap();
            v[1] = FrameType::Data.as_u8();
            v
        };
        assert_eq!(decode_frame(&data_empty), Err(WireError::EmptyData));

        // Error Display mirrors the upstream message strings.
        assert_eq!(WireError::FrameTooShort { len: 3 }.to_string(), "Frame too short: 3 bytes.");
        assert_eq!(
            WireError::PayloadTooLarge { length: 65_537 }.to_string(),
            "Frame payload exceeds limit: 65537 bytes."
        );
        assert_eq!(
            WireError::InvalidOpenHost { host: "a b".to_owned() }.to_string(),
            "Invalid OPEN host: a b"
        );
    }

    #[test]
    fn reset_code_normalization_and_reason_truncation() {
        for code in [
            ResetCode::Cancelled,
            ResetCode::ConnectFailed,
            ResetCode::PolicyDenied,
            ResetCode::LimitExceeded,
            ResetCode::ProtocolError,
            ResetCode::AttachmentClosed,
            ResetCode::InternalError,
        ] {
            let frame = Frame::Reset {
                stream_id: 1,
                code,
                reason: "x".to_owned(),
            };
            assert_eq!(decode_frame(&encode_frame(&frame).unwrap()).unwrap(), frame);
        }
        // Unknown wire code 99 normalizes to INTERNAL_ERROR (6).
        let mut raw = encode_frame(&Frame::Reset {
            stream_id: 1,
            code: ResetCode::Cancelled,
            reason: String::new(),
        })
        .unwrap();
        raw[10] = 0;
        raw[11] = 99;
        assert_eq!(
            decode_frame(&raw).unwrap(),
            Frame::Reset {
                stream_id: 1,
                code: ResetCode::InternalError,
                reason: String::new(),
            }
        );

        // ASCII reason: 300 chars -> 256 bytes on the wire.
        let long = Frame::Reset {
            stream_id: 1,
            code: ResetCode::Cancelled,
            reason: "r".repeat(300),
        };
        let framed = encode_frame(&long).unwrap();
        assert_eq!(framed.len(), FRAME_HEADER_BYTES + 2 + MAX_REASON_BYTES);
        assert_eq!(
            decode_frame(&framed).unwrap(),
            Frame::Reset {
                stream_id: 1,
                code: ResetCode::Cancelled,
                reason: "r".repeat(MAX_REASON_BYTES),
            }
        );
        // Multibyte reason: truncated at a char boundary, still decodable
        // (200 x 2-byte 'é' -> 128 x 'é' = 256 bytes).
        let wide = Frame::GoAway {
            code: ResetCode::Cancelled,
            reason: "é".repeat(200),
        };
        assert_eq!(
            decode_frame(&encode_frame(&wide).unwrap()).unwrap(),
            Frame::GoAway {
                code: ResetCode::Cancelled,
                reason: "é".repeat(128),
            }
        );
    }

    #[test]
    fn demux_error_kinds() {
        let mut demux = Demux::with_limits(4096, 2);
        assert_eq!(demux.register_open(0, 4096), Err(DemuxError::InvalidStreamId { stream_id: 0 }));
        assert_eq!(demux.register_open(1, 0), Err(DemuxError::InvalidWindow { bytes: 0 }));
        demux.register_open(1, 4096).unwrap();
        assert_eq!(demux.register_open(1, 4096), Err(DemuxError::DuplicateStreamId { stream_id: 1 }));
        demux.register_open(2, 4096).unwrap();
        assert_eq!(demux.register_open(3, 4096), Err(DemuxError::TooManyStreams { max_streams: 2 }));

        // Unknown streams error without side effects.
        assert_eq!(demux.handle_data(99, 1), Err(DemuxError::UnknownStream { stream_id: 99 }));
        assert_eq!(demux.handle_window_update(99, 1), Err(DemuxError::UnknownStream { stream_id: 99 }));
        assert_eq!(demux.handle_fin(99), Err(DemuxError::UnknownStream { stream_id: 99 }));
        assert_eq!(demux.flush_credit(99), Err(DemuxError::UnknownStream { stream_id: 99 }));

        // DATA while Opening: stream dropped (RESET cleanup upstream).
        assert_eq!(demux.handle_data(1, 10), Err(DemuxError::StreamNotOpen { stream_id: 1 }));
        assert!(demux.stream(1).is_none());

        // complete_open transitions and DATA rules on stream 2.
        demux.complete_open(2).unwrap();
        assert_eq!(
            demux.complete_open(2),
            Err(DemuxError::InvalidTransition {
                stream_id: 2,
                status: StreamStatus::Open
            })
        );
        assert_eq!(demux.handle_data(2, 0), Err(DemuxError::EmptyData { stream_id: 2 }));
        assert_eq!(
            demux.handle_data(2, 4097),
            Err(DemuxError::RecvWindowExceeded {
                stream_id: 2,
                len: 4097,
                recv_window: 4096,
            })
        );
        assert!(demux.stream(2).is_none(), "overflow drops the stream");

        // Send-window overflow drops the stream too.
        demux.register_open(4, MAX_STREAM_WINDOW_BYTES).unwrap();
        demux.complete_open(4).unwrap();
        assert_eq!(
            demux.handle_window_update(4, 1),
            Err(DemuxError::SendWindowOverflow {
                stream_id: 4,
                send_window: MAX_STREAM_WINDOW_BYTES,
                delta: 1,
            })
        );
        assert!(demux.stream(4).is_none());

        // note_sent beyond credit errors but keeps the stream.
        demux.register_open(5, 100).unwrap();
        demux.complete_open(5).unwrap();
        assert_eq!(
            demux.note_sent(5, 101),
            Err(DemuxError::SendWindowExceeded {
                stream_id: 5,
                len: 101,
                send_window: 100
            })
        );
        assert!(demux.stream(5).is_some());

        // DATA after inbound FIN drops the stream.
        demux.handle_fin(5).unwrap();
        assert_eq!(demux.handle_data(5, 1), Err(DemuxError::DataAfterFin { stream_id: 5 }));
        assert!(demux.stream(5).is_none());
    }

    #[test]
    fn demux_limits_clamped_and_close_all() {
        // resolveConfig clamps (stream-mux.ts:82-97).
        let demux = Demux::with_limits(0, 0);
        assert_eq!(demux.recv_window(), 4096);
        assert_eq!(demux.max_streams(), 1);
        assert_eq!(demux.credit_batch_bytes(), 1024);
        let demux = Demux::with_limits(u32::MAX, 128);
        assert_eq!(demux.recv_window(), MAX_STREAM_WINDOW_BYTES);
        assert_eq!(demux.credit_batch_bytes(), 256 * 1024);
        let demux = Demux::new();
        assert_eq!(demux.recv_window(), DEFAULT_STREAM_WINDOW_BYTES);
        assert_eq!(demux.credit_batch_bytes(), 256 * 1024);

        let mut demux = Demux::new();
        demux.register_open(1, 4096).unwrap();
        demux.close_all();
        assert!(demux.is_closed());
        assert_eq!(demux.active_streams(), 0);
        assert_eq!(demux.register_open(2, 4096), Err(DemuxError::Closed));
        assert_eq!(demux.handle_data(1, 1), Err(DemuxError::Closed));
    }

    #[test]
    fn encode_into_leaves_output_unchanged_on_error() {
        let mut out = vec![0xaa];
        let result = encode_frame_into(
            &Frame::Data {
                stream_id: 1,
                data: Vec::new(),
            },
            &mut out,
        );
        assert_eq!(result, Err(WireError::InvalidDataLength { length: 0 }));
        assert_eq!(out, vec![0xaa]);
    }
}
