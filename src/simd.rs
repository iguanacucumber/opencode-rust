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
