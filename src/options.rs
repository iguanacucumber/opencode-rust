//! Server-options decode for the standalone listener: the port/host
//! slice of upstream `packages/server/src/options.ts` (`ServerOptions`,
//! `:67-72`; listener fields in `HttpListenerOptions`, `:60-65`).
//!
//! Upstream range is `0..=65_535` (`options.ts:62`) and
//! `options.test.ts:7-9` accepts ephemeral port `0` (an embedder can
//! read back the bound port). This port deliberately narrows to
//! `1..=65_535`: the standalone binary gets its port from
//! `OPENCODE_RUST_PORT` / `--port` and has no channel to report an
//! ephemeral bind back, so `0` is a configuration error here (the
//! caller exits before bind; see `main`). Test `:11-14` rejections
//! (`-1`, `65_536`) carry over unchanged.
//!
//! The remaining upstream cases (`options.test.ts:16-42`: optional
//! `app` metadata, `events.persist`, `cors` allowlist, embedder
//! `fetch`) have no fields in this mandated `{port, host}` shape and
//! no env/CLI surface in the standalone binary, so they are not
//! represented rather than stubbed.

/// Default bind port when neither env nor `--port` supplies one
/// (pre-validation `main` behaviour, kept for the absent case only).
pub const DEFAULT_PORT: u16 = 4096;

/// Default bind host when `OPENCODE_RUST_HOST` is unset.
pub const DEFAULT_HOST: &str = "127.0.0.1";

/// Listener options for the standalone server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerOptions {
    pub port: u16,
    pub host: String,
}

/// Decode a port string to `1..=65535`.
///
/// `None` for `0`, values above `65535`, negatives, empty, and any
/// non-numeric input (surrounding whitespace is trimmed first).
#[must_use]
pub fn decode_port(v: &str) -> Option<u16> {
    let v = v.trim();
    if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    v.parse::<u16>().ok().filter(|port| *port >= 1)
}

/// Decode listener options from optional port/host strings.
///
/// `None` means "not supplied" and yields the defaults
/// (`4096` / `127.0.0.1`); a supplied-but-invalid value (including an
/// empty host) is an `Err` naming the offending value, so callers can
/// fail fast instead of silently falling back.
pub fn decode_options(port_str: Option<&str>, host_str: Option<&str>) -> Result<ServerOptions, String> {
    let port = match port_str {
        None => DEFAULT_PORT,
        Some(v) => decode_port(v).ok_or_else(|| format!("invalid port {v:?}: expected an integer in 1..=65535"))?,
    };
    let host = match host_str {
        None => DEFAULT_HOST.to_string(),
        Some(v) if v.trim().is_empty() => return Err("invalid host: expected a non-empty host".to_string()),
        Some(v) => v.trim().to_string(),
    };
    Ok(ServerOptions { port, host })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Upstream `options.test.ts:7-9` accepts port 0; the standalone
    // binary cannot report an ephemeral bind, so 0 is rejected here
    // (pinned black-box at process level in
    // `tests/official_experimental.rs` `options_schema`).
    #[test]
    fn port_zero_rejected() {
        assert_eq!(decode_port("0"), None);
        assert_eq!(decode_port("0000"), None);
    }

    // Upstream `options.test.ts:11-14`: -1 and 65_536 are rejected.
    #[test]
    fn port_out_of_range_rejected() {
        assert_eq!(decode_port("-1"), None);
        assert_eq!(decode_port("65536"), None);
        assert_eq!(decode_port("999999999999"), None);
    }

    #[test]
    fn port_non_numeric_rejected() {
        for v in ["", " ", "abc", "12x", "1.5", "+4096"] {
            assert_eq!(decode_port(v), None, "decode_port({v:?})");
        }
    }

    #[test]
    fn port_boundaries_and_typical_values_accepted() {
        assert_eq!(decode_port("1"), Some(1));
        assert_eq!(decode_port("4096"), Some(4096));
        assert_eq!(decode_port("65535"), Some(65535));
        assert_eq!(decode_port(" 14219 "), Some(14219));
    }

    #[test]
    fn options_defaults_when_absent() {
        let opts = decode_options(None, None).expect("absent options decode to defaults");
        assert_eq!(
            opts,
            ServerOptions {
                port: DEFAULT_PORT,
                host: DEFAULT_HOST.to_string()
            }
        );
    }

    #[test]
    fn options_valid_port_and_host() {
        let opts = decode_options(Some("8080"), Some("0.0.0.0")).expect("valid options decode");
        assert_eq!(opts.port, 8080);
        assert_eq!(opts.host, "0.0.0.0");
        let opts = decode_options(Some("65535"), Some("localhost")).expect("boundary port decodes");
        assert_eq!(opts.port, 65535);
        assert_eq!(opts.host, "localhost");
    }

    #[test]
    fn options_invalid_port_is_err_not_fallback() {
        for v in ["0", "-1", "65536", "abc", ""] {
            let err = decode_options(Some(v), None).expect_err("invalid port must fail");
            assert!(err.contains("invalid port"), "error names the field: {err}");
        }
    }

    #[test]
    fn options_empty_host_is_err_not_fallback() {
        for v in ["", "   "] {
            let err = decode_options(None, Some(v)).expect_err("empty host must fail");
            assert!(err.contains("invalid host"), "error names the field: {err}");
        }
    }
}
