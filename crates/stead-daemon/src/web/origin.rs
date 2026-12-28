//! Which web pages may talk to Steady. Browsers let any page open a WebSocket to any server, and
//! only name the page's origin, so Steady has to refuse the ones it doesn't know.

use tungstenite::http::header::{HOST, ORIGIN};
use tungstenite::http::uri::Scheme;
use tungstenite::http::{HeaderMap, Uri};

use crate::settings::Settings;
use crate::settings::sections::{Listen, Web};

/// Whether a request with `headers` may go on: one that no browser sent, or one from a page of an
/// origin in `web.allowed_origins` or of Steady's own.
///
/// Steady's own origin is that of `listen.public_url`, and whatever address the browser itself
/// used, which the `Host` header has. A page can be served from a name that then changes to lead
/// here, and it passes as Steady's own. It gets no further than any other program that can reach
/// the listener: it isn't a paired Device.
pub(super) fn may_connect(headers: &HeaderMap, settings: &Settings) -> bool {
    let mut origins = headers.get_all(ORIGIN).iter();
    let Some(origin) = origins.next() else {
        return true;
    };
    let origin = match (origin.to_str().ok().and_then(Origin::parse), origins.next()) {
        (Some(origin), None) => origin,
        // Such as `null`, which is what a sandboxed page and a local file send.
        _ => return false,
    };
    let is_origin = |url: &str| Origin::parse(url).as_ref() == Some(&origin);
    let public_url = settings.get::<Listen>().listen.public_url.as_deref();
    let allowed = &settings.get::<Web>().allowed_origins;
    public_url.is_some_and(is_origin)
        || allowed.iter().any(|allowed| is_origin(allowed))
        || is_host(&origin, headers)
}

/// Whether the browser asked for the origin that its page is from. A proxy may have taken HTTPS
/// off, so either scheme will do.
fn is_host(origin: &Origin, headers: &HeaderMap) -> bool {
    let Some(host) = headers.get(HOST).and_then(|host| host.to_str().ok()) else {
        return false;
    };
    let scheme = origin.scheme.as_str();
    (scheme == Scheme::HTTP.as_str() || scheme == Scheme::HTTPS.as_str())
        && Origin::parse(&format!("{scheme}://{host}")).as_ref() == Some(origin)
}

/// The scheme, host and port of a URL, in lower case.
#[derive(PartialEq, Eq)]
struct Origin {
    scheme: String,
    host: String,
    /// `None` when neither the URL nor its scheme says.
    port: Option<u16>,
}

impl Origin {
    fn parse(url: &str) -> Option<Self> {
        let url: Uri = url.parse().ok()?;
        let scheme = url.scheme_str()?.to_ascii_lowercase();
        let default_port = match scheme.as_str() {
            "http" => Some(80),
            "https" => Some(443),
            _ => None,
        };
        Some(Self {
            host: url.host()?.to_ascii_lowercase(),
            port: url.port_u16().or(default_port),
            scheme,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::settings;

    fn may(settings: &str, headers: &[(&'static str, &str)]) -> bool {
        let settings = settings::registry().load(settings, &BTreeSet::new());
        let settings = settings.ok().unwrap();
        let mut map = HeaderMap::new();
        for (name, value) in headers {
            map.append(*name, value.parse().unwrap());
        }
        may_connect(&map, &settings)
    }

    #[test]
    fn a_page_of_steadys_own_origin_may_connect_through_any_address() {
        for (origin, host) in [
            ("http://127.0.0.1:7333", "127.0.0.1:7333"),
            // Through a proxy that ends TLS.
            ("https://steady.example.com", "steady.example.com"),
            ("https://steady.example.com", "Steady.example.com:443"),
            ("http://[::1]:7333", "[::1]:7333"),
        ] {
            assert!(may("", &[("host", host), ("origin", origin)]), "{origin}");
        }
        for (origin, host) in [
            ("https://evil.example.com", "steady.example.com"),
            ("https://steady.example.com:8443", "steady.example.com"),
            ("https://steady.example.com.evil.com", "steady.example.com"),
            ("app://steady.example.com", "steady.example.com"),
            ("null", "null"),
            ("", ""),
        ] {
            assert!(!may("", &[("host", host), ("origin", origin)]), "{origin}");
        }
        assert!(!may("", &[("origin", "https://steady.example.com")]));
    }

    #[test]
    fn the_settings_name_more_origins() {
        let settings = r#"
            listen.public_url = "https://steady.example.com/"
            web.allowed_origins = ["https://Other.example.com:443/", "tauri://localhost", "*", "nas"]
        "#;
        let from = |origin| may(settings, &[("host", "10.0.0.7:7333"), ("origin", origin)]);
        assert!(from("https://steady.example.com"));
        assert!(from("https://other.example.com"));
        assert!(from("tauri://localhost"));
        for origin in [
            "http://other.example.com",
            "https://other.example.com:8443",
            "https://evil.example.com",
            "https://nas",
            "null",
        ] {
            assert!(!from(origin), "{origin}");
        }
    }

    #[test]
    fn a_client_that_is_no_browser_sends_no_origin_and_nobody_sends_two() {
        assert!(may("", &[]));
        let origin = ("origin", "http://nas");
        assert!(may("", &[("host", "nas"), origin]));
        assert!(!may("", &[("host", "nas"), origin, origin]));
    }
}
