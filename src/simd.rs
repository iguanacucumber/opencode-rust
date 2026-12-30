//! Safe wrappers around SIMD-accelerated primitives already present in the
//! dependency graph. The crate itself stays `#![forbid(unsafe_code)]`; the
//! intrinsics live inside `base64`/`simdutf8`.

use base64::Engine as _;
use std::borrow::Cow;
use std::sync::LazyLock;

static STANDARD_BASE64: LazyLock<base64::engine::simd::Simd> =
    LazyLock::new(|| base64::engine::simd::Simd::standard(base64::engine::general_purpose::PAD));

static URL_SAFE_BASE64: LazyLock<base64::engine::simd::Simd> =
    LazyLock::new(|| base64::engine::simd::Simd::url_safe(base64::engine::general_purpose::NO_PAD));

/// Standard padded base64 encode (exact output of `STANDARD.encode`), using
/// the runtime-detected AVX2/NEON path for inputs of 128 bytes and up.
pub(crate) fn base64_encode(bytes: &[u8]) -> String {
    STANDARD_BASE64.encode(bytes)
}

/// URL-safe unpadded base64 encode (exact output of `URL_SAFE_NO_PAD.encode`).
pub(crate) fn base64url_encode(bytes: &[u8]) -> String {
    URL_SAFE_BASE64.encode(bytes)
}

/// Build a complete `data:<mime>;base64,<payload>` URI for `bytes`.
///
/// The prefix and the standard padded base64 payload share one buffer: the
/// payload is encoded directly into the buffer's spare tail, so callers no
/// longer allocate an intermediate encoded `String` and then `format!` a
/// second one. Output is byte-identical to
/// `format!("data:{mime};base64,{}", base64_encode(bytes))`.
pub(crate) fn data_uri(mime: &str, bytes: &[u8]) -> String {
    const PREFIX: &str = "data:";
    const MARKER: &str = ";base64,";
    let payload_len = base64::encoded_len(bytes.len(), true).expect("base64 payload length overflow");
    let mut out: Vec<u8> = Vec::with_capacity(PREFIX.len() + mime.len() + MARKER.len() + payload_len);
    out.extend_from_slice(PREFIX.as_bytes());
    out.extend_from_slice(mime.as_bytes());
    out.extend_from_slice(MARKER.as_bytes());
    let payload_start = out.len();
    out.resize(payload_start + payload_len, 0);
    let written = STANDARD_BASE64
        .encode_slice(bytes, &mut out[payload_start..])
        .expect("encoded_len reserves exactly the required output size");
    out.truncate(payload_start + written);
    // `mime` is a `&str` (already valid UTF-8) and the base64 alphabet is ASCII.
    String::from_utf8(out).expect("data URI is valid UTF-8")
}

/// Lenient standard/url-safe base64 decode matching the protocol helpers:
/// both `+/` and `-_` alphabets are accepted, ASCII whitespace ignored,
/// trailing `=` optional, padding must trail the payload, and a lone trailing
/// sextet (`len % 4 == 1`) is rejected. Decodes directly into the output
/// buffer instead of materializing a `Vec<u32>` of all sextets first, so a
/// large attachment does not transiently use 4x its input size.
pub(crate) fn base64_decode_lenient(input: &str) -> Option<Vec<u8>> {
    // Fast path for the overwhelmingly common canonical standard/alphabet
    // payload (padded `data:` URIs): AVX2/NEON decode inside base64.
    if let Ok(decoded) = STANDARD_BASE64.decode(input) {
        return Some(decoded);
    }
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len() / 4 * 3);
    let mut acc: u32 = 0;
    let mut count = 0usize;
    let mut seen_pad = false;
    for &b in bytes {
        if b == b'=' {
            seen_pad = true;
            continue;
        }
        if b.is_ascii_whitespace() {
            continue;
        }
        if seen_pad {
            return None;
        }
        let v = match b {
            b'A'..=b'Z' => u32::from(b - b'A'),
            b'a'..=b'z' => u32::from(b - b'a' + 26),
            b'0'..=b'9' => u32::from(b - b'0' + 52),
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        };
        acc = (acc << 6) | v;
        count += 1;
        if count == 4 {
            out.push((acc >> 16) as u8);
            out.push((acc >> 8) as u8);
            out.push(acc as u8);
            acc = 0;
            count = 0;
        }
    }
    if count == 1 {
        return None;
    }
    if count > 0 {
        let n = acc << (6 * (4 - count));
        out.push((n >> 16) as u8);
        if count > 2 {
            out.push((n >> 8) as u8);
        }
        if count > 3 {
            out.push(n as u8);
        }
    }
    Some(out)
}

/// UTF-8 validation fast path: valid input borrows, invalid input keeps the
/// exact `String::from_utf8_lossy` replacement behavior.
pub(crate) fn lossy_utf8(bytes: &[u8]) -> Cow<'_, str> {
    match simdutf8::basic::from_utf8(bytes) {
        Ok(text) => Cow::Borrowed(text),
        Err(_) => String::from_utf8_lossy(bytes),
    }
}

/// Owned variant of [`lossy_utf8`] for callers that need a `String`.
pub(crate) fn lossy_utf8_owned(bytes: &[u8]) -> String {
    match simdutf8::basic::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => String::from_utf8_lossy(bytes).into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simd_base64_matches_scalar_reference_across_lengths() {
        use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
        for len in [0usize, 1, 2, 3, 126, 127, 128, 129, 255, 256, 257, 4096] {
            let bytes: Vec<u8> = (0..len).map(|i| (i * 37 + 11) as u8).collect();
            assert_eq!(base64_encode(&bytes), STANDARD.encode(&bytes), "len {len}");
            let url = base64url_encode(&bytes);
            assert_eq!(url, URL_SAFE_NO_PAD.encode(&bytes), "url len {len}");
            let expected_url: String = url.chars().filter(|c| *c != '=').collect();
            assert_eq!(url, expected_url);
        }
    }

    #[test]
    fn simd_lossy_utf8_matches_std_for_valid_and_invalid() {
        for input in [&b"hello world"[..], &b"\xff\xfevalid tail"[..], &b"\xe2\x82"[..], &b""[..]] {
            assert_eq!(lossy_utf8(input), String::from_utf8_lossy(input));
            assert_eq!(lossy_utf8_owned(input), String::from_utf8_lossy(input).into_owned());
        }
        assert!(matches!(lossy_utf8(b"ascii"), Cow::Borrowed("ascii")));
    }

    #[test]
    fn data_uri_matches_reference_construction() {
        // (mime, bytes) covering empty, non-multiple-of-3 lengths, binary and
        // multibyte UTF-8 payloads.
        let cases: &[(&str, &[u8])] = &[
            ("text/plain", b""),
            ("text/plain", b"f"),
            ("text/plain", b"fo"),
            ("text/plain", b"foo"),
            ("text/plain", b"foob"),
            ("image/png", &[0, 159, 255]),
            ("application/octet-stream", &[0, 1, 2, 3, 254, 255]),
            ("text/plain; charset=utf-8", "héllo wörld".as_bytes()),
            ("text/plain", "你好，世界".as_bytes()),
        ];
        for &(mime, bytes) in cases {
            let uri = data_uri(mime, bytes);
            let expected = format!("data:{mime};base64,{}", base64_encode(bytes));
            assert_eq!(uri, expected, "mime={mime} len={}", bytes.len());
            assert!(uri.starts_with(&format!("data:{mime};base64,")));
            // The payload after the marker decodes back to the exact bytes.
            let payload = uri.split_once(";base64,").expect("base64 marker").1;
            let decoded = STANDARD_BASE64.decode(payload).unwrap();
            assert_eq!(decoded, bytes.to_vec());
        }

        // Exact wire strings for the required categories.
        assert_eq!(data_uri("text/plain", b""), "data:text/plain;base64,");
        assert_eq!(data_uri("text/plain", b"f"), "data:text/plain;base64,Zg==");
        assert_eq!(data_uri("text/plain", b"fo"), "data:text/plain;base64,Zm8=");
        assert_eq!(data_uri("image/png", &[0, 159, 255]), "data:image/png;base64,AJ//");
        assert_eq!(data_uri("text/plain", "你好".as_bytes()), "data:text/plain;base64,5L2g5aW9");
    }

    #[test]
    fn lenient_base64_decode_preserves_edge_cases() {
        assert_eq!(base64_decode_lenient(""), Some(Vec::new()));
        assert_eq!(base64_decode_lenient("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(base64_decode_lenient("aGVsbG8").unwrap(), b"hello");
        assert_eq!(base64_decode_lenient("TWFu").unwrap(), b"Man");
        assert_eq!(base64_decode_lenient("TWE=").unwrap(), b"Ma");
        assert_eq!(base64_decode_lenient("TQ==").unwrap(), b"M");
        assert_eq!(base64_decode_lenient("aGVs bG8=\n").unwrap(), b"hello");
        assert_eq!(base64_decode_lenient("-_8=").unwrap(), vec![0xfb, 0xff]);
        assert_eq!(base64_decode_lenient("!!!"), None);
        assert_eq!(base64_decode_lenient("a"), None);
        assert_eq!(base64_decode_lenient("a==="), None);
        assert_eq!(base64_decode_lenient("TQ==TQ=="), None);
    }
}
