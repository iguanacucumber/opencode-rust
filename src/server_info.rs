//! Connection URLs reported by `/api/info`, mirroring upstream
//! `packages/server/src/server-info.ts` `connectionURLs`: when bound to a
//! wildcard address, list loopback and best-effort non-internal interface
//! addresses of that family. Enumeration failures fall back to loopback.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum IpFamily {
    V4,
    V6,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InterfaceAddress {
    pub address: String,
    pub family: IpFamily,
    pub internal: bool,
}

/// Build the list of connection URLs for a server bound at `value` (e.g.
/// `http://0.0.0.0:4096`), using the system's network interfaces.
pub(crate) fn connection_urls(value: &str, requested_hostname: Option<&str>) -> Vec<String> {
    // Fast path for the common concrete loopback/listen host: avoid splitting
    // the URL and enumerating interfaces just to return `value` unchanged.
    if let Some(host) = requested_hostname {
        let normalized = host.trim_start_matches('[').trim_end_matches(']');
        if normalized != "0.0.0.0" && normalized != "::" {
            return vec![value.to_owned()];
        }
    }
    connection_urls_from(value, requested_hostname, system_interfaces)
}

fn connection_urls_from<F>(value: &str, requested_hostname: Option<&str>, interfaces: F) -> Vec<String>
where
    F: FnOnce() -> Result<Vec<InterfaceAddress>, String>,
{
    let Some((scheme, url_host, suffix)) = split_connection_url(value) else {
        return vec![value.to_owned()];
    };
    let candidate = requested_hostname.unwrap_or(&url_host);
    let normalized = candidate.trim_start_matches('[').trim_end_matches(']');
    let family = match normalized {
        "0.0.0.0" => IpFamily::V4,
        "::" => IpFamily::V6,
        _ => return vec![value.to_owned()],
    };
    let entries = interfaces().unwrap_or_default();
    let render = |host: &str| {
        let display = if family == IpFamily::V6 {
            format!("[{}]", host.trim_start_matches('[').trim_end_matches(']'))
        } else {
            host.to_owned()
        };
        let rendered = format!("{scheme}{display}{suffix}");
        rendered.strip_suffix('/').unwrap_or(&rendered).to_owned()
    };
    let mut urls = Vec::with_capacity(1 + entries.len());
    let loopback = render(if family == IpFamily::V6 { "::1" } else { "127.0.0.1" });
    urls.push(loopback);
    for entry in entries {
        if entry.internal || entry.family != family {
            continue;
        }
        let url = render(&entry.address);
        if !urls.contains(&url) {
            urls.push(url);
        }
    }
    urls
}

/// Split `scheme://host[:port][path]` into prefix, bare host, and suffix.
fn split_connection_url(value: &str) -> Option<(String, String, String)> {
    let (scheme, rest) = value.split_once("://")?;
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let tail = &rest[authority_end..];
    if authority.starts_with('[') {
        let close = authority.find(']')?;
        let host = authority[..=close].to_owned();
        let suffix = format!("{}{}", &authority[close + 1..], tail);
        Some((format!("{scheme}://"), host, suffix))
    } else if let Some((host, port)) = authority.split_once(':') {
        Some((format!("{scheme}://"), host.to_owned(), format!(":{port}{tail}")))
    } else {
        Some((format!("{scheme}://"), authority.to_owned(), tail.to_owned()))
    }
}

#[cfg(unix)]
fn system_interfaces() -> Result<Vec<InterfaceAddress>, String> {
    use nix::ifaddrs::getifaddrs;
    use nix::net::if_::InterfaceFlags;

    let mut out = Vec::new();
    for ifaddr in getifaddrs().map_err(|error| error.to_string())? {
        let Some(address) = ifaddr.address else {
            continue;
        };
        let internal = ifaddr.flags.contains(InterfaceFlags::IFF_LOOPBACK);
        if let Some(v4) = address.as_sockaddr_in() {
            out.push(InterfaceAddress {
                address: v4.ip().to_string(),
                family: IpFamily::V4,
                internal,
            });
        } else if let Some(v6) = address.as_sockaddr_in6() {
            out.push(InterfaceAddress {
                address: v6.ip().to_string(),
                family: IpFamily::V6,
                internal,
            });
        }
    }
    Ok(out)
}

#[cfg(not(unix))]
fn system_interfaces() -> Result<Vec<InterfaceAddress>, String> {
    Ok(Vec::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Upstream `packages/server/test/server-info.test.ts`.
    #[test]
    fn lists_non_internal_interfaces_of_bound_family_after_loopback() {
        let urls = connection_urls_from("http://0.0.0.0:4096", None, || {
            Ok(vec![
                InterfaceAddress {
                    address: "127.0.0.1".to_owned(),
                    family: IpFamily::V4,
                    internal: true,
                },
                InterfaceAddress {
                    address: "10.0.0.2".to_owned(),
                    family: IpFamily::V4,
                    internal: false,
                },
                InterfaceAddress {
                    address: "fe80::1".to_owned(),
                    family: IpFamily::V6,
                    internal: false,
                },
            ])
        });
        assert_eq!(urls, vec!["http://127.0.0.1:4096", "http://10.0.0.2:4096"]);
    }

    #[test]
    fn falls_back_to_loopback_when_interface_enumeration_fails() {
        let v4 = connection_urls_from("http://0.0.0.0:4096", None, || Err("getifaddrs returned an error".to_owned()));
        assert_eq!(v4, vec!["http://127.0.0.1:4096"]);
        let v6 = connection_urls_from("http://[::]:4096", Some("::"), || Err("getifaddrs returned an error".to_owned()));
        assert_eq!(v6, vec!["http://[::1]:4096"]);
    }

    #[test]
    fn explicit_hostname_returns_url_unchanged_and_wildcard_ipv6_lists_interfaces() {
        assert_eq!(
            connection_urls_from("http://127.0.0.1:4096", None, || Ok(Vec::new())),
            vec!["http://127.0.0.1:4096"]
        );
        let urls = connection_urls_from("http://[::]:4096", Some("::"), || {
            Ok(vec![InterfaceAddress {
                address: "2001:db8::2".to_owned(),
                family: IpFamily::V6,
                internal: false,
            }])
        });
        assert_eq!(urls, vec!["http://[::1]:4096", "http://[2001:db8::2]:4096"]);
    }
}
