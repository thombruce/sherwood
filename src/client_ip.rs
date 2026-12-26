use std::net::{IpAddr, SocketAddr};

use axum::extract::rejection::ExtensionRejection;
use axum::extract::{ConnectInfo, FromRequestParts, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, StatusCode};
use axum::middleware::Next;
use axum::response::Response;

/// The address of the client that made a request: the trusted proxy header's
/// value if one is configured (`$TRUSTED_PROXY_HEADER`) and present, else the
/// connection's peer address.
///
/// An extractor for handlers, and a request extension for layers (rate
/// limiters, logging). Missing only when the router is driven without
/// connection info, as in tests; add axum's `MockConnectInfo` layer there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClientIp(pub IpAddr);

impl<S: Send + Sync> FromRequestParts<S> for ClientIp {
    type Rejection = StatusCode;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, StatusCode> {
        parts.extensions.get::<Self>().copied().ok_or_else(|| {
            tracing::warn!(
                "no client address: serve the router with \
                 into_make_service_with_connect_info, or use Site::serve"
            );
            StatusCode::INTERNAL_SERVER_ERROR
        })
    }
}

// Layer: resolve the client's address once and attach it as `ClientIp`.
// The peer comes through axum's `ConnectInfo` extractor, which also honours
// `MockConnectInfo` in tests.
pub async fn resolve(
    State(trusted): State<Option<HeaderName>>,
    peer: Result<ConnectInfo<SocketAddr>, ExtensionRejection>,
    mut req: Request,
    next: Next,
) -> Response {
    let peer = peer.ok().map(|ConnectInfo(addr)| addr.ip());
    if let Some(ip) = client_ip(trusted.as_ref(), req.headers(), peer) {
        req.extensions_mut().insert(ClientIp(ip));
    }
    next.run(req).await
}

// The trusted header's last address, else the peer. Last throughout, because
// a proxy adds what it saw after anything the client sent: as the last line
// when the header is repeated (some proxies add a line rather than replace the
// client's), and as the last entry of a list like `X-Forwarded-For`. That
// assumes exactly one proxy hop; with more, the last entry is the next proxy
// in. (On Fly, use `Fly-Client-IP`: its `X-Forwarded-For` ends with the app's
// own address.) An absent or unparseable header falls back to the peer.
// IPv4-mapped IPv6 (`::ffff:1.2.3.4`) is folded to IPv4, so one client is one
// address.
fn client_ip(
    trusted: Option<&HeaderName>,
    headers: &HeaderMap,
    peer: Option<IpAddr>,
) -> Option<IpAddr> {
    trusted
        .and_then(|name| headers.get_all(name).iter().next_back())
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.rsplit(',').next())
        .and_then(|last| last.trim().parse().ok())
        .or(peer)
        .map(|ip: IpAddr| ip.to_canonical())
}

// Tests are allowed to panic (asserts); the panic-restriction lints target the
// long-running server, not the test harness.
#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use super::client_ip;
    use axum::http::{HeaderMap, HeaderName, HeaderValue};
    use std::net::IpAddr;

    fn headers(name: &'static str, value: &'static str) -> HeaderMap {
        std::iter::once((
            HeaderName::from_static(name),
            HeaderValue::from_static(value),
        ))
        .collect()
    }

    #[test]
    fn client_ip_trusts_only_the_named_header_and_its_last_entry()
    -> Result<(), std::net::AddrParseError> {
        let peer: IpAddr = [10, 0, 0, 1].into();
        let fly = HeaderName::from_static("fly-client-ip");
        let xff = HeaderName::from_static("x-forwarded-for");

        // No trusted header: the peer, whatever the request claims.
        let spoof = headers("fly-client-ip", "1.2.3.4");
        assert_eq!(client_ip(None, &spoof, Some(peer)), Some(peer));
        // Trusted and present: its value, IPv4 or IPv6.
        assert_eq!(
            client_ip(Some(&fly), &spoof, Some(peer)),
            "1.2.3.4".parse().ok()
        );
        let v6 = headers("fly-client-ip", "2001:db8::1");
        assert_eq!(
            client_ip(Some(&fly), &v6, Some(peer)),
            "2001:db8::1".parse().ok()
        );
        // X-Forwarded-For: the last entry, which the proxy appended.
        let chain = headers("x-forwarded-for", "6.6.6.6, 5.6.7.8");
        assert_eq!(
            client_ip(Some(&xff), &chain, Some(peer)),
            "5.6.7.8".parse().ok()
        );
        // A different header than the trusted one, or garbage: the peer.
        assert_eq!(client_ip(Some(&xff), &spoof, Some(peer)), Some(peer));
        let junk = headers("fly-client-ip", "not-an-ip");
        assert_eq!(client_ip(Some(&fly), &junk, Some(peer)), Some(peer));
        // Repeated header lines: the last, which the proxy added.
        let mut lines = headers("x-forwarded-for", "6.6.6.6");
        lines.append("x-forwarded-for", HeaderValue::from_static("5.6.7.8"));
        assert_eq!(
            client_ip(Some(&xff), &lines, Some(peer)),
            "5.6.7.8".parse().ok()
        );
        // IPv4-mapped IPv6 is the IPv4 client, from a header or the peer.
        let mapped = headers("fly-client-ip", "::ffff:1.2.3.4");
        assert_eq!(
            client_ip(Some(&fly), &mapped, Some(peer)),
            "1.2.3.4".parse().ok()
        );
        let mapped_peer: IpAddr = "::ffff:10.0.0.1".parse()?;
        assert_eq!(client_ip(None, &mapped, Some(mapped_peer)), Some(peer));
        // No connection info and no usable header: unknown.
        assert_eq!(client_ip(None, &spoof, None), None);
        Ok(())
    }
}
