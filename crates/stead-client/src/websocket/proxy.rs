//! HTTP CONNECT proxies: which one a Route goes through, and the tunnel through it.

use std::ffi::OsString;
use std::io::Write;
use std::net::{IpAddr, TcpStream};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use tungstenite::http::Uri;

use super::{Failure, host_and_port, in_network, read_head, without_brackets};

/// The variables that name a proxy for `wss://`, the first one set first. The order of upper and
/// lower case is curl's.
const PROXY_VARS: [&str; 4] = ["https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY"];

/// The variables that list the hosts to reach without one.
const NO_PROXY_VARS: [&str; 2] = ["no_proxy", "NO_PROXY"];

/// An HTTP proxy that makes tunnels with CONNECT.
pub(super) struct Proxy {
    /// An IPv6 address is in brackets, as in the URL.
    pub(super) host: String,
    pub(super) port: u16,
    /// The user name and password, as Basic authentication has them.
    credentials: Option<String>,
}

impl Proxy {
    /// The proxy at `url`, whose `http://` can be left out. The error is the rest of a sentence
    /// that starts with where the URL came from. It never repeats the URL, which can hold a
    /// password.
    pub(super) fn parse(url: &str) -> Result<Self, String> {
        let invalid = || "isn't the URL of an HTTP proxy".to_owned();
        let address = match url.split_once("://") {
            None => url,
            Some((scheme, address)) if scheme.eq_ignore_ascii_case("http") => address,
            Some((scheme, _)) if is_uri_scheme(scheme) => {
                return Err(format!(
                    "is a `{scheme}://` URL, but Stead can only go through an `http://` proxy"
                ));
            }
            Some(_) => return Err(invalid()),
        };
        let address = address.strip_suffix('/').unwrap_or(address);
        // One of these in a password that isn't escaped would end the host there.
        if address.contains(['/', '?', '#']) {
            return Err(invalid());
        }
        let uri: Uri = format!("http://{address}").parse().map_err(|_| invalid())?;
        let (host, port) = host_and_port(&uri, 80).ok_or_else(invalid)?;
        let credentials = uri.authority().and_then(|authority| {
            let (credentials, _) = authority.as_str().rsplit_once('@')?;
            let (user, password) = credentials.split_once(':').unwrap_or((credentials, ""));
            let mut both = percent_decode(user);
            both.push(b':');
            both.extend(percent_decode(password));
            Some(STANDARD.encode(both))
        });
        Ok(Self {
            host,
            port,
            credentials,
        })
    }

    /// The proxy that the environment `var` reads names for `wss://` to `host` and `port`. A
    /// variable that is set but empty counts as unset.
    pub(super) fn from_env(
        var: impl Fn(&str) -> Option<OsString>,
        host: &str,
        port: u16,
    ) -> Result<Option<Self>, String> {
        let first_set = |names: &[&'static str]| {
            names.iter().find_map(|&name| {
                let value = var(name).filter(|value| !value.is_empty())?;
                Some((name, value.to_string_lossy().into_owned()))
            })
        };
        let Some((name, url)) = first_set(&PROXY_VARS) else {
            return Ok(None);
        };
        if let Some((_, list)) = first_set(&NO_PROXY_VARS)
            && list
                .split([',', ' '])
                .any(|entry| covers(entry, host, port))
        {
            return Ok(None);
        }
        Self::parse(&url)
            .map(Some)
            .map_err(|why| format!("{name} {why}. A Route can name another with `proxy`"))
    }

    /// Makes `stream`, which is connected to this proxy, a tunnel to `destination`.
    pub(super) fn tunnel(&self, mut stream: &TcpStream, destination: &str) -> Result<(), Failure> {
        let mut request = format!("CONNECT {destination} HTTP/1.1\r\nHost: {destination}\r\n");
        if let Some(credentials) = &self.credentials {
            request.push_str(&format!("Proxy-Authorization: Basic {credentials}\r\n"));
        }
        request.push_str("\r\n");
        stream.write_all(request.as_bytes())?;
        let head = read_head(stream)?;
        let head = String::from_utf8_lossy(&head);
        let mut words = head.split_ascii_whitespace();
        let is_http = words.next().is_some_and(|word| word.starts_with("HTTP/1."));
        let status: Option<u16> = words.next().and_then(|word| word.parse().ok());
        match status {
            Some(200..300) if is_http => Ok(()),
            Some(407) => {
                let why = if self.credentials.is_some() {
                    "refuses the user name and password in its URL"
                } else {
                    "wants a user name and password, which its URL doesn't have"
                };
                Err(Failure::Final(format!(
                    "the proxy {}:{} {why}",
                    self.host, self.port
                )))
            }
            // Such as when it can't reach the destination now.
            _ => Err(Failure::Passing),
        }
    }
}

/// Whether `text` matches RFC 3986 URI scheme syntax: `ALPHA *( ALPHA / DIGIT / "+" / "-" / "." )`.
fn is_uri_scheme(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.first().is_some_and(u8::is_ascii_alphabetic)
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

/// Whether one entry of `NO_PROXY` covers `host` and `port`. It is `*`, an address, a network such
/// as `10.0.0.0/8`, or a domain, which also covers everything under it. All but the first
/// can end with a port.
fn covers(entry: &str, host: &str, port: u16) -> bool {
    if entry == "*" {
        return true;
    }
    let (entry, only_port) = match entry.rsplit_once(':') {
        // Not the end of a bare IPv6 address.
        Some((name, port)) if !name.contains(':') || name.ends_with(']') => {
            (name, Some(port.parse()))
        }
        _ => (entry, None),
    };
    if only_port.is_some_and(|only_port| only_port != Ok(port)) {
        return false;
    }
    let (entry, host) = (without_brackets(entry), without_brackets(host));
    if let Ok(address) = host.parse::<IpAddr>() {
        return match entry.split_once('/') {
            None => entry.parse() == Ok(address),
            Some((network, prefix_len)) => match (network.parse(), prefix_len.parse()) {
                (Ok(network), Ok(prefix_len)) => in_network(address, network, prefix_len),
                _ => false,
            },
        };
    }
    let domain = entry.strip_prefix('*').unwrap_or(entry);
    let domain = domain.strip_prefix('.').unwrap_or(domain);
    let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
    host.strip_suffix(&domain.to_ascii_lowercase())
        .is_some_and(|rest| !domain.is_empty() && (rest.is_empty() || rest.ends_with('.')))
}

/// The bytes that a URL's `%40` and the like stand for. Any other `%` is itself.
fn percent_decode(text: &str) -> Vec<u8> {
    let mut decoded = Vec::new();
    let mut rest = text.as_bytes();
    while let [first, after @ ..] = rest {
        let escaped = after
            .first_chunk::<2>()
            .filter(|digits| *first == b'%' && digits.iter().all(u8::is_ascii_hexdigit))
            .and_then(|digits| str::from_utf8(digits).ok())
            .and_then(|digits| u8::from_str_radix(digits, 16).ok());
        decoded.push(escaped.unwrap_or(*first));
        rest = if escaped.is_some() {
            &after[2..]
        } else {
            after
        };
    }
    decoded
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The proxy that these variables name for `wss://` to `host`, on port 443.
    fn proxy(vars: &[(&str, &str)], host: &str) -> Option<String> {
        let var = |name: &str| {
            let (_, value) = vars.iter().find(|(var, _)| *var == name)?;
            Some(OsString::from(value))
        };
        let proxy = Proxy::from_env(var, host, 443).unwrap()?;
        Some(format!("{}:{}", proxy.host, proxy.port))
    }

    #[test]
    fn https_proxy_comes_before_all_proxy_and_lower_case_before_upper() {
        let mut vars = vec![
            ("https_proxy", "http://a:1"),
            ("HTTPS_PROXY", "http://b:2"),
            ("all_proxy", "http://c:3"),
            ("ALL_PROXY", "http://d:4"),
        ];
        for expected in ["a:1", "b:2", "c:3", "d:4"] {
            assert_eq!(proxy(&vars, "steady.test").as_deref(), Some(expected));
            vars.remove(0);
        }
        assert_eq!(proxy(&vars, "steady.test"), None);
    }

    #[test]
    fn a_variable_that_does_not_count_is_passed_over() {
        // `HTTP_PROXY` is for `http://`.
        let vars = [
            ("HTTPS_PROXY", ""),
            ("HTTP_PROXY", "http://a:1"),
            ("ALL_PROXY", "http://b:2"),
            ("NO_PROXY", ""),
        ];
        assert_eq!(proxy(&vars, "steady.test").as_deref(), Some("b:2"));
    }

    #[test]
    fn a_proxy_url_can_leave_out_its_scheme_and_its_port() {
        for (url, expected) in [
            ("proxy.test:3128", "proxy.test:3128"),
            ("http://proxy.test/", "proxy.test:80"),
            ("HTTP://[::1]:3128", "[::1]:3128"),
            ("http://8:8@8:8080", "8:8080"),
        ] {
            let vars = [("HTTPS_PROXY", url)];
            assert_eq!(proxy(&vars, "steady.test").as_deref(), Some(expected));
        }
    }

    #[test]
    fn a_proxy_url_that_makes_no_sense_is_not_taken_for_another() {
        for url in [
            "proxy.test:3128x",
            "proxy.test:99999",
            "http://me:pa#ss@proxy.test:3128",
            "http://me:1/2@proxy.test:3128",
            "http://me:1?2@proxy.test:3128",
            "http://:3128",
            "me:secret@http://proxy.test:3128",
            "me:secret://x@proxy.test:3128",
            "://me:secret@proxy.test:3128",
        ] {
            let err = Proxy::parse(url).err().expect(url);
            assert!(!err.contains("secret"), "{url}: leaked secret in `{err}`");
        }
    }

    #[test]
    fn a_variable_that_names_no_http_proxy_is_an_error_with_its_name() {
        let var = |name: &str| (name == "ALL_PROXY").then(|| "socks5h://127.0.0.1:1080".into());
        let error = Proxy::from_env(var, "steady.test", 443).err();
        assert_eq!(
            error.as_deref(),
            Some(
                "ALL_PROXY is a `socks5h://` URL, but Stead can only go through an `http://` \
                 proxy. A Route can name another with `proxy`"
            )
        );
    }

    #[test]
    fn no_proxy_lists_hosts_to_reach_directly() {
        for (list, host, direct) in [
            ("*", "steady.test", true),
            ("steady.test", "steady.test", true),
            ("steady.test", "Steady.Test.", true),
            ("test", "steady.test", true),
            (".test", "steady.test", true),
            ("*.test", "steady.test", true),
            ("eady.test", "steady.test", false),
            ("other.steady.test", "steady.test", false),
            ("a.test, steady.test", "steady.test", true),
            ("a.test steady.test", "steady.test", true),
            (",", "steady.test", false),
            ("steady.test:443", "steady.test", true),
            ("steady.test:8443", "steady.test", false),
            ("10.1.2.3", "10.1.2.3", true),
            ("10.0.0.0/8", "10.1.2.3", true),
            ("10.0.0.0/16", "10.1.2.3", false),
            ("0.0.0.0/0", "10.1.2.3", true),
            ("10.0.0.0/33", "10.1.2.3", false),
            // Part of an address isn't a domain.
            ("2.3", "10.1.2.3", false),
            ("::1", "[::1]", true),
            ("[::1]:443", "[::1]", true),
            ("[::1]:80", "[::1]", false),
            ("fd7a:115c:a1e0::/48", "[fd7a:115c:a1e0::5]", true),
            ("fd7a:115c:a1e0::/48", "[fd7a:115c:a1e1::5]", false),
        ] {
            let vars = [("HTTPS_PROXY", "http://a:1"), ("NO_PROXY", list)];
            let went_direct = proxy(&vars, host).is_none();
            assert_eq!(went_direct, direct, "{list} for {host}");
        }
    }

    #[test]
    fn only_what_is_escaped_is_decoded() {
        assert_eq!(percent_decode("p%40ss%2F%25"), b"p@ss/%");
        assert_eq!(percent_decode("100%+%4"), b"100%+%4");
    }
}
