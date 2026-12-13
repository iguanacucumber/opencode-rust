//! Pure machine-carrier framing codec (iroh legs 1–2) + carrier-adjacent
//! input validation (leg 12).
//!
//! # Frame format (sourced)
//!
//! The upstream TS sources are not present in this checkout
//! (`docs/r23-iroh.md:11–17`), so the layout below is taken from
//! `docs/r17-iroh.md`, which read
//! `packages/core/src/machine/iroh.ts` in full:
//!
//! - one carrier message = 2-byte big-endian length + payload, no magic,
//!   no type tag, no version (`iroh.ts:176–223`, summarized at
//!   `docs/r17-iroh.md:317–325`);
//! - send allocates `2 + len` and writes once; the maximum representable
//!   message is 65,535 bytes;
//! - receive buffers across reads, decodes the 2-byte length, copies the
//!   payload out, and compacts the held buffer when exhausted.
//!
//! The two upstream fixtures (`machine-iroh.test.ts:63–90`, described at
//! `docs/r17-iroh.md:53–76`) are ported as tests below: 900 messages ×
//! 70 bytes coalesced into one read, and `[00 03 01 02 03 00 04 04]`
//! followed by `[05 06 07]` yielding `[1,2,3]` then `[4,5,6,7]`.
//!
//! This layer is *below* `Frames` (`frames.ts:5–31`): one Noise transport
//! message per carrier message, plaintext cap
//! `65,535 − 16 (Noise tag) − 1 (tag byte) = 65,518` bytes
//! ([`MAX_FRAMES_PIECE_LEN`]). The carrier itself is payload-opaque.
//!
//! # Leg 12 validation (sourced)
//!
//! - Join keys: `home` is a 32-byte Ed25519 public key and `secret` is
//!   32 bytes, both base64url in the join JSON (`join.ts:14–20`,
//!   `docs/r17-iroh.md:265–275`; `docs/r6-machine-notes.md:134–135`).
//!   See [`validate_key_bytes`] / [`validate_b64url_key`].
//! - `Machine.Invite` reach items are exactly `{type:"url", url:string}`
//!   (`Machine.Reach`) or `{type:"iroh", relays?:string[]}`
//!   (`additionalProperties:false`), per `docs/spec/openapi.json`. See
//!   [`validate_invite_reach`].
//! - `experimental.machine_relays` is `false | string[]` (same spec;
//!   pass-through today at `src/config.rs:2085–2096`). See
//!   [`validate_machine_relays`]. Empty array means relays disabled
//!   (`docs/r17-iroh.md` §3 relay mapping).
//!
//! Exact upstream schema tightening beyond these shapes (e.g. relay URL
//! format brands) could not be verified from this checkout; the relay
//! URL check here is the minimal absolute-URL shape documented at
//! [`is_valid_relay_url`].
//!
//! # Not done here (intentional)
//!
//! Library-only groundwork, **not reachable from any route**: no iroh
//! transport (endpoint, ALPN `opencode-link/1`, bi-streams), no Noise XX
//! handshake, no Frames reassembler, no Ed25519 identity (seed → `home`),
//! no Link hello/admit and no `Machines.connect` driver. Those are
//! legs 3–8 (`docs/r23-iroh.md:94`). This module has 0 new crates and
//! performs no I/O.

use serde_json::Value;
use std::fmt;

/// Header size: one big-endian `u16` payload length, nothing else.
#[allow(dead_code)]
pub const HEADER_LEN: usize = 2;

/// Maximum carrier payload: the largest value the 2-byte header holds.
#[allow(dead_code)]
pub const MAX_PAYLOAD_LEN: usize = u16::MAX as usize;

/// Maximum framed bytes on the wire (`HEADER_LEN + MAX_PAYLOAD_LEN`).
#[allow(dead_code)]
pub const MAX_FRAME_LEN: usize = HEADER_LEN + MAX_PAYLOAD_LEN;

/// `Frames` plaintext piece cap: `65,535 − 16 (Noise tag) − 1 (tag byte)`
/// (`frames.ts:5–31` via `docs/r17-iroh.md:327–331`). Informational for
/// the future Frames layer; the carrier codec itself is opaque.
#[allow(dead_code)]
pub const MAX_FRAMES_PIECE_LEN: usize = MAX_PAYLOAD_LEN - 16 - 1;

/// Join `home` / `secret` length in bytes (both 32-byte, `join.ts:14–20`).
#[allow(dead_code)]
pub const JOIN_KEY_LEN: usize = 32;

/// Codec errors. The oversized and closed kinds mirror the upstream
/// carrier's limits (`iroh.ts:176–223`): payloads above 65,535 bytes are
/// unrepresentable, and upstream maps any read error/EOF in `receive` to
/// `Link.Closed`. [`CarrierError::Truncated`] splits EOF-mid-frame out
/// from clean-boundary EOF so callers (and tests) can tell a torn frame
/// from a finished stream; a future transport maps both to `Closed`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub enum CarrierError {
    /// Payload longer than [`MAX_PAYLOAD_LEN`] cannot be framed.
    MessageTooLarge {
        /// Actual payload length that was rejected.
        len: usize,
    },
    /// Stream ended mid-frame: `have` bytes of the current frame were
    /// buffered, `want` bytes total (header or header + payload) were
    /// needed to complete it.
    Truncated {
        /// Bytes of the incomplete frame currently buffered.
        have: usize,
        /// Total bytes the incomplete frame needs.
        want: usize,
    },
    /// Decoder already finished (clean EOF or truncated EOF consumed).
    Closed,
}

impl fmt::Display for CarrierError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MessageTooLarge { len } => {
                write!(f, "carrier message of {len} bytes exceeds {MAX_PAYLOAD_LEN}-byte maximum")
            }
            Self::Truncated { have, want } => write!(f, "truncated carrier frame: {have} of {want} bytes buffered"),
            Self::Closed => write!(f, "carrier decoder is closed"),
        }
    }
}

impl std::error::Error for CarrierError {}

/// Append `payload` to `out` as one framed carrier message
/// (2-byte BE length + payload). On error `out` is unchanged.
#[allow(dead_code)]
pub fn encode_frame(payload: &[u8], out: &mut Vec<u8>) -> Result<(), CarrierError> {
    let len = u16::try_from(payload.len()).map_err(|_| CarrierError::MessageTooLarge { len: payload.len() })?;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(payload);
    Ok(())
}

/// Frame `payload` into a fresh buffer. See [`encode_frame`].
#[allow(dead_code)]
pub fn encode(payload: &[u8]) -> Result<Vec<u8>, CarrierError> {
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    encode_frame(payload, &mut out)?;
    Ok(out)
}

/// Incremental carrier decoder. Feed arbitrary chunks via
/// [`FrameDecoder::push`]; each call returns every message completed by
/// that chunk (copies, never aliases into the buffer). Only an
/// incomplete trailing frame is retained, and it is always smaller than
/// one maximal frame once complete messages are drained. Call
/// [`FrameDecoder::finish`] at EOF to validate the stream ended on a
/// frame boundary; the decoder is terminal afterwards.
#[derive(Debug, Default)]
#[allow(dead_code)]
pub struct FrameDecoder {
    buf: Vec<u8>,
    closed: bool,
}

#[allow(dead_code)]
impl FrameDecoder {
    /// Empty decoder at a frame boundary.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Bytes retained for the current incomplete frame.
    #[must_use]
    pub fn pending_len(&self) -> usize {
        self.buf.len()
    }

    /// Whether [`FrameDecoder::finish`] has been called.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Feed one chunk; return all messages it completes, in order.
    ///
    /// # Errors
    /// [`CarrierError::Closed`] if called after [`FrameDecoder::finish`].
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<Vec<u8>>, CarrierError> {
        if self.closed {
            return Err(CarrierError::Closed);
        }
        self.buf.extend_from_slice(chunk);
        let mut messages = Vec::new();
        let mut cursor = 0;
        while self.buf.len() - cursor >= HEADER_LEN {
            let len = usize::from(u16::from_be_bytes([self.buf[cursor], self.buf[cursor + 1]]));
            let end = cursor + HEADER_LEN + len;
            if self.buf.len() < end {
                break;
            }
            messages.push(self.buf[cursor + HEADER_LEN..end].to_vec());
            cursor = end;
        }
        if cursor > 0 {
            self.buf.drain(..cursor);
        }
        Ok(messages)
    }

    /// Signal EOF. `Ok(())` iff the stream ended exactly on a frame
    /// boundary. Terminal either way: later `push`/`finish` calls return
    /// [`CarrierError::Closed`].
    pub fn finish(&mut self) -> Result<(), CarrierError> {
        if self.closed {
            return Err(CarrierError::Closed);
        }
        self.closed = true;
        if self.buf.is_empty() {
            return Ok(());
        }
        let want = if self.buf.len() < HEADER_LEN {
            HEADER_LEN
        } else {
            HEADER_LEN + usize::from(u16::from_be_bytes([self.buf[0], self.buf[1]]))
        };
        Err(CarrierError::Truncated {
            have: self.buf.len(),
            want,
        })
    }
}

/// One-shot decode of a complete stream: every frame must be whole, or
/// [`CarrierError::Truncated`] reports the partial tail.
#[allow(dead_code)]
pub fn decode_all(bytes: &[u8]) -> Result<Vec<Vec<u8>>, CarrierError> {
    let mut decoder = FrameDecoder::new();
    let messages = decoder.push(bytes)?;
    decoder.finish()?;
    Ok(messages)
}

// ---- leg 12 validation ----

/// Typed validation failures for carrier-adjacent inputs (leg 12).
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub enum ValidationError {
    /// A fixed-length key was the wrong size.
    InvalidKeyLength {
        /// Field name (`"home"`, `"secret"`, …).
        field: &'static str,
        /// Actual decoded/observed length in bytes.
        len: usize,
        /// Required length in bytes.
        expected: usize,
    },
    /// A key string was not strict base64url (bad alphabet, impossible
    /// length, or non-canonical trailing bits).
    InvalidBase64UrlKey {
        /// Field name (`"home"`, `"secret"`, …).
        field: &'static str,
    },
    /// A reach item was neither `{type:"url",url}` nor
    /// `{type:"iroh",relays?}` with exactly the spec keys.
    InvalidReachItem {
        /// Index of the offending reach item.
        index: usize,
    },
    /// A relay entry was not an absolute URL string.
    InvalidRelayUrl {
        /// The offending value.
        value: String,
    },
    /// `machine_relays` was neither `false` nor a string array
    /// (notably `true` is invalid, per the spec shape).
    InvalidMachineRelays,
}

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidKeyLength { field, len, expected } => {
                write!(f, "{field} must be {expected} bytes, got {len}")
            }
            Self::InvalidBase64UrlKey { field } => write!(f, "{field} is not valid base64url"),
            Self::InvalidReachItem { index } => write!(f, "reach item {index} is not a valid url or iroh reach"),
            Self::InvalidRelayUrl { value } => write!(f, "invalid relay URL: {value:?}"),
            Self::InvalidMachineRelays => write!(f, "machine_relays must be false or an array of relay URL strings"),
        }
    }
}

impl std::error::Error for ValidationError {}

/// Validate a raw join key (`home` Ed25519 public key or `secret`):
/// exactly [`JOIN_KEY_LEN`] bytes.
#[allow(dead_code)]
pub fn validate_key_bytes(field: &'static str, bytes: &[u8]) -> Result<(), ValidationError> {
    if bytes.len() == JOIN_KEY_LEN {
        Ok(())
    } else {
        Err(ValidationError::InvalidKeyLength {
            field,
            len: bytes.len(),
            expected: JOIN_KEY_LEN,
        })
    }
}

/// Validate a base64url join key string: strict base64url decoding to
/// exactly [`JOIN_KEY_LEN`] bytes.
#[allow(dead_code)]
pub fn validate_b64url_key(field: &'static str, value: &str) -> Result<(), ValidationError> {
    let bytes = base64url_decode_strict(value).ok_or(ValidationError::InvalidBase64UrlKey { field })?;
    validate_key_bytes(field, &bytes)
}

/// Strict base64url decode (alphabet `A–Z a–z 0–9 - _`, optional trailing
/// `=` padding, canonical trailing bits). Local copy of the strictness
/// rules used by `src/machine.rs`; kept here so this module stays
/// dependency- and wiring-free. Empty input decodes to empty.
fn base64url_decode_strict(input: &str) -> Option<Vec<u8>> {
    let trimmed = input.trim_end_matches('=');
    if trimmed.len() % 4 == 1 {
        return None;
    }
    let mut vals: Vec<u32> = Vec::with_capacity(trimmed.len());
    for &b in trimmed.as_bytes() {
        let v = match b {
            b'A'..=b'Z' => u32::from(b - b'A'),
            b'a'..=b'z' => u32::from(b - b'a' + 26),
            b'0'..=b'9' => u32::from(b - b'0' + 52),
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        };
        vals.push(v);
    }
    // Canonical trailing bits: a final partial group of 2 chars carries
    // 4 padding bits, of 3 chars carries 2.
    match trimmed.len() % 4 {
        2 if vals.last().is_some_and(|v| v & 0x0f != 0) => return None,
        3 if vals.last().is_some_and(|v| v & 0x03 != 0) => return None,
        _ => {}
    }
    let mut out: Vec<u8> = Vec::with_capacity(vals.len() * 3 / 4);
    for chunk in vals.chunks(4) {
        let mut n: u32 = 0;
        for &v in chunk {
            n = (n << 6) | v;
        }
        n <<= 6 * (4 - chunk.len());
        let bytes = n.to_be_bytes();
        out.push(bytes[1]);
        if chunk.len() > 2 {
            out.push(bytes[2]);
        }
        if chunk.len() > 3 {
            out.push(bytes[3]);
        }
    }
    Some(out)
}

/// Minimal absolute-URL shape for relay entries: a scheme
/// (`[A-Za-z][A-Za-z0-9+.-]*`), then `://`, then a non-empty host part,
/// with no whitespace or control characters anywhere. Relay URLs in
/// practice are `https://…` (`docs/r17-iroh.md` §3); any scheme is
/// accepted here because the spec schema (`docs/spec/openapi.json`)
/// constrains relay entries only to `type: string`.
#[allow(dead_code)]
pub fn is_valid_relay_url(value: &str) -> bool {
    if value.bytes().any(|b| b <= b' ' || b == 0x7f) {
        return false;
    }
    let Some((scheme, rest)) = value.split_once("://") else {
        return false;
    };
    let mut scheme_bytes = scheme.bytes();
    if !scheme_bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
        || !scheme_bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        return false;
    }
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    !host.is_empty()
}

/// Validate spec `Machine.Invite` reach items: each item exactly
/// `{type:"url", url:string}` (the `url` string shape mirrors
/// `src/machine.rs` `is_valid_reach`, which checks type only) or
/// `{type:"iroh", relays?:string[]}` with every relay a valid URL.
#[allow(dead_code)]
pub fn validate_invite_reach(reach: &[Value]) -> Result<(), ValidationError> {
    for (index, item) in reach.iter().enumerate() {
        let invalid = || ValidationError::InvalidReachItem { index };
        let Some(map) = item.as_object() else {
            return Err(invalid());
        };
        match map.get("type").and_then(Value::as_str) {
            Some("url") => {
                if map.len() != 2 || !map.get("url").is_some_and(Value::is_string) {
                    return Err(invalid());
                }
            }
            Some("iroh") => {
                if map.len() > 2 || !map.keys().all(|k| k == "type" || k == "relays") {
                    return Err(invalid());
                }
                if let Some(relays) = map.get("relays") {
                    let Some(relays) = relays.as_array() else {
                        return Err(invalid());
                    };
                    for relay in relays {
                        let Some(url) = relay.as_str() else {
                            return Err(ValidationError::InvalidRelayUrl { value: relay.to_string() });
                        };
                        if !is_valid_relay_url(url) {
                            return Err(ValidationError::InvalidRelayUrl { value: url.to_owned() });
                        }
                    }
                }
            }
            _ => return Err(invalid()),
        }
    }
    Ok(())
}

/// Parsed `experimental.machine_relays`: `false` (or an empty array)
/// disables relays; a non-empty string array carries custom relay URLs.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub enum MachineRelays {
    /// Relays disabled (`false` or `[]`).
    Disabled,
    /// Custom relay URLs, in configured order.
    Custom(Vec<String>),
}

/// Validate a `machine_relays` config value against the spec shape
/// `false | string[]`, checking every entry with [`is_valid_relay_url`].
/// `true` and all other shapes are [`ValidationError::InvalidMachineRelays`].
#[allow(dead_code)]
pub fn validate_machine_relays(value: &Value) -> Result<MachineRelays, ValidationError> {
    match value {
        Value::Bool(false) => Ok(MachineRelays::Disabled),
        Value::Array(items) => {
            let mut urls = Vec::with_capacity(items.len());
            for item in items {
                let Some(url) = item.as_str() else {
                    return Err(ValidationError::InvalidMachineRelays);
                };
                if !is_valid_relay_url(url) {
                    return Err(ValidationError::InvalidRelayUrl { value: url.to_owned() });
                }
                urls.push(url.to_owned());
            }
            Ok(if urls.is_empty() {
                MachineRelays::Disabled
            } else {
                MachineRelays::Custom(urls)
            })
        }
        _ => Err(ValidationError::InvalidMachineRelays),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Seeded LCG (Numerical Recipes constants) for the split property;
    /// deterministic across runs, no rand dependency.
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

    fn stream_of(messages: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        for message in messages {
            encode_frame(message, &mut out).unwrap();
        }
        out
    }

    fn decode_in_chunks(stream: &[u8], chunk_sizes: &[usize]) -> Vec<Vec<u8>> {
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
    fn roundtrip_empty_small_and_max_messages() {
        let messages: Vec<Vec<u8>> = vec![Vec::new(), vec![1], vec![1, 2, 3], vec![0xff; 300]];
        assert_eq!(decode_all(&stream_of(&messages)).unwrap(), messages);

        // Boundary: maximal payload frames with an FF FF header.
        let max = vec![0xab; MAX_PAYLOAD_LEN];
        let framed = encode(&max).unwrap();
        assert_eq!(framed[..HEADER_LEN], [0xff, 0xff]);
        assert_eq!(framed.len(), MAX_FRAME_LEN);
        assert_eq!(decode_all(&framed).unwrap(), vec![max]);
        assert_eq!(MAX_FRAMES_PIECE_LEN, 65_518);
    }

    #[test]
    fn upstream_split_fixture_exact_bytes() {
        // machine-iroh.test.ts split case (docs/r17-iroh.md:68-70):
        // first read [00 03 01 02 03 00 04 04], second [05 06 07].
        let mut decoder = FrameDecoder::new();
        assert_eq!(
            decoder.push(&[0x00, 0x03, 0x01, 0x02, 0x03, 0x00, 0x04, 0x04]).unwrap(),
            vec![vec![1, 2, 3]]
        );
        assert_eq!(decoder.push(&[0x05, 0x06]).unwrap(), Vec::<Vec<u8>>::new());
        assert_eq!(decoder.push(&[0x07]).unwrap(), vec![vec![4, 5, 6, 7]]);
        assert_eq!(decoder.finish(), Ok(()));
    }

    #[test]
    fn upstream_900_message_coalesced_read() {
        // 900 messages x 70 bytes in one read (docs/r17-iroh.md:55-66).
        let messages: Vec<Vec<u8>> = (0..900u32)
            .map(|i| {
                let mut m = vec![(i % 251) as u8; 70];
                m[..4].copy_from_slice(&i.to_be_bytes());
                m
            })
            .collect();
        let stream = stream_of(&messages);
        assert_eq!(stream.len(), 900 * 72);

        // Whole stream handed to a single push, like the upstream read.
        let mut got = decode_all(&stream).unwrap();
        assert_eq!(got, messages);

        // Each message is a copy: mutating [0] leaves [1] intact.
        got[0][4] = 0xee;
        assert_ne!(got[0], got[1]);
        assert_eq!(got[1], messages[1]);

        // Clean finish; a 901st push is Closed.
        let mut decoder = FrameDecoder::new();
        assert_eq!(decoder.push(&stream).unwrap().len(), 900);
        assert_eq!(decoder.finish(), Ok(()));
        assert_eq!(decoder.push(&[0]), Err(CarrierError::Closed));
    }

    #[test]
    fn split_property_exhaustive_two_splits_and_byte_at_a_time() {
        let messages: Vec<Vec<u8>> = vec![Vec::new(), vec![9], vec![1, 2, 3], vec![4, 5, 6, 7], vec![0xee; 40]];
        let stream = stream_of(&messages);
        // Every possible two-chunk split decodes identically.
        for cut in 0..=stream.len() {
            let mut decoder = FrameDecoder::new();
            let mut got = decoder.push(&stream[..cut]).unwrap();
            got.extend(decoder.push(&stream[cut..]).unwrap());
            assert_eq!(decoder.finish(), Ok(()), "cut {cut}");
            assert_eq!(got, messages, "cut {cut}");
        }
        // One byte at a time (header split included).
        assert_eq!(decode_in_chunks(&stream, &[1]), messages);
    }

    #[test]
    fn split_property_seeded_lcg_random_chunks() {
        let mut lcg = Lcg(0x5eed_1234_5678_9abc);
        let lengths = [0usize, 1, 2, 3, 17, 70, 255, 256, 1_000, 4_096, 65_535];
        let mut messages: Vec<Vec<u8>> = lengths
            .iter()
            .map(|&n| (0..n).map(|_| (lcg.next() % 251) as u8).collect())
            .collect();
        messages.push(Vec::new());
        let stream = stream_of(&messages);

        // Reference: one-shot decode.
        assert_eq!(decode_all(&stream).unwrap(), messages);

        // Random chunkings (1..8192 bytes) from the same seeded stream.
        for _trial in 0..25 {
            let mut chunks = Vec::new();
            let mut remaining = stream.len();
            while remaining > 0 {
                let n = usize::try_from(lcg.next() % 8192 + 1).unwrap();
                chunks.push(n);
                remaining = remaining.saturating_sub(n);
            }
            assert_eq!(decode_in_chunks(&stream, &chunks), messages);
        }
    }

    #[test]
    fn oversized_encode_error_leaves_output_unchanged() {
        let mut out = vec![0xaa];
        let big = vec![0u8; MAX_PAYLOAD_LEN + 1];
        assert_eq!(
            encode_frame(&big, &mut out),
            Err(CarrierError::MessageTooLarge { len: MAX_PAYLOAD_LEN + 1 })
        );
        assert_eq!(out, vec![0xaa]);
        assert_eq!(encode(&big), Err(CarrierError::MessageTooLarge { len: 65_536 }));
    }

    #[test]
    fn truncated_errors_report_have_and_want() {
        // Lone header byte.
        let mut decoder = FrameDecoder::new();
        assert_eq!(decoder.push(&[0x00]).unwrap(), Vec::<Vec<u8>>::new());
        assert_eq!(decoder.finish(), Err(CarrierError::Truncated { have: 1, want: 2 }));
        // Terminal after truncated EOF.
        assert_eq!(decoder.push(&[0x03]), Err(CarrierError::Closed));
        assert_eq!(decoder.finish(), Err(CarrierError::Closed));

        // Header promises 4 payload bytes, only 1 arrived (3 buffered).
        let mut decoder = FrameDecoder::new();
        assert_eq!(decoder.push(&[0x00, 0x04, 0x04]).unwrap(), Vec::<Vec<u8>>::new());
        assert_eq!(decoder.pending_len(), 3);
        assert_eq!(decoder.finish(), Err(CarrierError::Truncated { have: 3, want: 6 }));

        // One-shot decode surfaces the same error kind.
        assert_eq!(decode_all(&[0x00, 0x04, 0x04]), Err(CarrierError::Truncated { have: 3, want: 6 }));
        assert_eq!(decode_all(&[0x00]), Err(CarrierError::Truncated { have: 1, want: 2 }));
        assert_eq!(decode_all(&[]), Ok(Vec::<Vec<u8>>::new()));
    }

    #[test]
    fn clean_finish_then_closed() {
        let mut decoder = FrameDecoder::new();
        assert!(!decoder.is_closed());
        assert_eq!(decoder.push(&[0, 1, 9]).unwrap(), vec![vec![9]]);
        assert_eq!(decoder.pending_len(), 0);
        assert_eq!(decoder.finish(), Ok(()));
        assert!(decoder.is_closed());
        assert_eq!(decoder.finish(), Err(CarrierError::Closed));
    }

    #[test]
    fn validate_key_bytes_lengths() {
        assert_eq!(validate_key_bytes("home", &[0u8; 32]), Ok(()));
        for len in [0usize, 31, 33] {
            assert_eq!(
                validate_key_bytes("secret", &vec![0u8; len]),
                Err(ValidationError::InvalidKeyLength {
                    field: "secret",
                    len,
                    expected: 32
                }),
                "len {len}"
            );
        }
    }

    #[test]
    fn validate_b64url_key_lengths_and_alphabet() {
        // 43 chars of 'A' decode to 32 zero bytes.
        assert_eq!(validate_b64url_key("home", &"A".repeat(43)), Ok(()));
        // Padded form of the same key.
        assert_eq!(validate_b64url_key("home", &format!("{}=", "A".repeat(43))), Ok(()));
        // 42 chars decode to 31 bytes.
        assert_eq!(
            validate_b64url_key("home", &"A".repeat(42)),
            Err(ValidationError::InvalidKeyLength {
                field: "home",
                len: 31,
                expected: 32
            })
        );
        assert_eq!(
            validate_b64url_key("secret", ""),
            Err(ValidationError::InvalidKeyLength {
                field: "secret",
                len: 0,
                expected: 32
            })
        );
        // Bad alphabet, impossible length, non-canonical trailing bits.
        for bad in ["!".repeat(43), "A".repeat(41), format!("{}B", "A".repeat(42))] {
            assert_eq!(
                validate_b64url_key("home", &bad),
                Err(ValidationError::InvalidBase64UrlKey { field: "home" }),
                "value {bad:?}"
            );
        }
    }

    #[test]
    fn relay_url_shape() {
        for good in [
            "https://relay.example.com",
            "https://relay.example.com:443/x?y=1",
            "wss://127.0.0.1:4096",
        ] {
            assert!(is_valid_relay_url(good), "{good}");
        }
        for bad in [
            "",
            "relay.example.com",
            "https://",
            "https://exa mple.com",
            "://x",
            "1http://x",
            "https://\t/x",
        ] {
            assert!(!is_valid_relay_url(bad), "{bad:?}");
        }
    }

    #[test]
    fn validate_invite_reach_url_and_iroh_items() {
        assert_eq!(validate_invite_reach(&[]), Ok(()));
        assert_eq!(
            validate_invite_reach(&[json!({"type": "url", "url": "ws://127.0.0.1:4096"})]),
            Ok(())
        );
        assert_eq!(
            validate_invite_reach(&[
                json!({"type": "url", "url": "wss://a.example"}),
                json!({"type": "iroh"}),
                json!({"type": "iroh", "relays": ["https://relay.example.com"]}),
                json!({"type": "iroh", "relays": []}),
            ]),
            Ok(())
        );

        let bad: Vec<Value> = vec![
            json!({"type": "url"}),
            json!({"type": "url", "url": 7}),
            json!({"type": "url", "url": "ws://x", "extra": true}),
            json!({"type": "iroh", "extra": true}),
            json!({"type": "iroh", "relays": "https://relay.example.com"}),
            json!({"type": "unknown"}),
            json!("ws://x"),
            json!({"url": "ws://x"}),
        ];
        for (i, item) in bad.iter().enumerate() {
            assert_eq!(
                validate_invite_reach(&[json!({"type": "url", "url": "ws://ok"}), item.clone()]),
                Err(ValidationError::InvalidReachItem { index: 1 }),
                "item {i}: {item:?}"
            );
        }

        // Bad relay URL is reported precisely, not as a shape error.
        assert_eq!(
            validate_invite_reach(&[json!({"type": "iroh", "relays": ["not a url"]})]),
            Err(ValidationError::InvalidRelayUrl {
                value: "not a url".to_owned()
            })
        );
        assert_eq!(
            validate_invite_reach(&[json!({"type": "iroh", "relays": [42]})]),
            Err(ValidationError::InvalidRelayUrl { value: "42".to_owned() })
        );
    }

    #[test]
    fn validate_machine_relays_shapes() {
        assert_eq!(validate_machine_relays(&json!(false)), Ok(MachineRelays::Disabled));
        assert_eq!(validate_machine_relays(&json!([])), Ok(MachineRelays::Disabled));
        assert_eq!(
            validate_machine_relays(&json!(["https://relay.example.com", "https://r2.example"])),
            Ok(MachineRelays::Custom(vec![
                "https://relay.example.com".to_owned(),
                "https://r2.example".to_owned()
            ]))
        );
        for bad in [
            json!(true),
            json!("https://relay.example.com"),
            json!(42),
            json!(null),
            json!([42]),
            json!({"url": "x"}),
        ] {
            assert_eq!(
                validate_machine_relays(&bad),
                Err(ValidationError::InvalidMachineRelays),
                "value {bad:?}"
            );
        }
        assert_eq!(
            validate_machine_relays(&json!(["not a url"])),
            Err(ValidationError::InvalidRelayUrl {
                value: "not a url".to_owned()
            })
        );
    }
}
