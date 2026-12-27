use std::net::{IpAddr, Ipv6Addr};
use std::num::NonZeroU32;
use std::sync::{Arc, Once};
use std::time::Duration;

use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use governor::clock::Clock;
use governor::{DefaultKeyedRateLimiter, Quota};

use crate::ClientIp;

// One token bucket per client, shared by every request the server handles.
pub type Limiter = Arc<DefaultKeyedRateLimiter<IpAddr>>;

// `per_minute` requests a minute per client, sustained, after a burst of as
// many (so a fresh client can send up to twice that in its first minute).
pub fn limiter(per_minute: NonZeroU32) -> Limiter {
    Arc::new(DefaultKeyedRateLimiter::keyed(Quota::per_minute(
        per_minute,
    )))
}

// Layer: the site-wide limit (`$RATE_LIMIT`), on every request.
pub async fn limit(State(limiter): State<Limiter>, req: Request, next: Next) -> Response {
    match refusal(&limiter, &req) {
        Some(refused) => refused,
        None => next.run(req).await,
    }
}

// Layer: a route's own limit (`Site::rate_limit`), on its form posts and other
// unsafe methods only; reading the page stays under the site-wide limit.
pub async fn limit_unsafe(State(limiter): State<Limiter>, req: Request, next: Next) -> Response {
    if req.method().is_safe() {
        return next.run(req).await;
    }
    match refusal(&limiter, &req) {
        Some(refused) => refused,
        None => next.run(req).await,
    }
}

// 429 with `Retry-After` if the request's client is over `limiter`, else None.
// Only clients with public addresses are limited. A private, loopback or
// shared (CGNAT) address is a proxy or load balancer in front of the server,
// or local development: without `$TRUSTED_PROXY_HEADER` every visitor would
// arrive from it and share one bucket, so it's passed, with a warning (once).
// A request with no `ClientIp` (no connection info: tests) isn't limited
// either.
fn refusal(limiter: &Limiter, req: &Request) -> Option<Response> {
    let &ClientIp(ip) = req.extensions().get::<ClientIp>()?;
    if !is_public(ip) {
        static WARNED: Once = Once::new();
        WARNED.call_once(|| {
            tracing::warn!(
                "requests from {ip}, a private address, aren't rate-limited (fine for local \
                 development); behind a proxy, set TRUSTED_PROXY_HEADER to the header that \
                 carries the client's address"
            );
        });
        return None;
    }
    let not_until = limiter.check_key(&key(ip)).err()?;
    // Whole seconds, rounded up (and at least 1), so a client that waits that
    // long is let in.
    let wait = not_until.wait_time_from(limiter.clock().now());
    let secs = wait
        .as_secs()
        .saturating_add(u64::from(wait.subsec_nanos() > 0))
        .max(1);
    let refused = (
        StatusCode::TOO_MANY_REQUESTS,
        [(header::RETRY_AFTER, secs.to_string())],
        "Too many requests.",
    )
        .into_response();
    Some(crate::htmx::whole_page(req.headers(), refused))
}

// Forget clients whose buckets have refilled, every minute, so memory tracks
// recent clients rather than every address ever seen.
pub async fn sweep(limiter: Limiter) {
    let mut interval = tokio::time::interval(Duration::from_mins(1));
    loop {
        interval.tick().await;
        limiter.retain_recent();
        limiter.shrink_to_fit();
    }
}

// Whether `ip` is a client on the internet rather than a proxy, load balancer
// or local machine: not loopback, private, link-local, unspecified, shared
// address space (100.64/10, CGNAT) or IPv6 unique-local.
fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [first, second, _, _] = v4.octets();
            let shared = first == 100 && (64..=127).contains(&second);
            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || shared)
        }
        IpAddr::V6(v6) => {
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_unique_local()
                || v6.is_unicast_link_local())
        }
    }
}

// The bucket a client falls in: its IPv4 address, or its IPv6 /64. One
// subscriber usually holds a whole /64, so per-address keys would let a client
// rotate through addresses to dodge the limit.
fn key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from(u128::from(v6) & !u128::from(u64::MAX))),
    }
}

// Tests are allowed to panic (asserts); the panic-restriction lints target the
// long-running server, not the test harness.
#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use super::{is_public, key};
    use std::net::IpAddr;

    #[test]
    fn key_groups_ipv6_by_64_and_keeps_ipv4() -> Result<(), std::net::AddrParseError> {
        let v4: IpAddr = "1.2.3.4".parse()?;
        assert_eq!(key(v4), v4);
        let a: IpAddr = "2001:db8:1:2:aaaa::1".parse()?;
        let b: IpAddr = "2001:db8:1:2:bbbb::9".parse()?;
        let other: IpAddr = "2001:db8:1:3::1".parse()?;
        assert_eq!(key(a), "2001:db8:1:2::".parse::<IpAddr>()?);
        assert_eq!(key(a), key(b), "same /64, same bucket");
        assert_ne!(key(a), key(other), "next /64, its own bucket");
        Ok(())
    }

    #[test]
    fn only_public_addresses_are_clients() -> Result<(), std::net::AddrParseError> {
        for public in ["1.2.3.4", "100.63.255.255", "100.128.0.0", "2a01:4f8::1"] {
            assert!(is_public(public.parse()?), "{public}");
        }
        // Loopback, private (incl. Fly's 172.16/12), link-local, CGNAT,
        // unspecified; IPv6 loopback, unique-local (Fly's fdaa::), link-local.
        for proxy in [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.5.4",
            "192.168.1.1",
            "169.254.1.1",
            "100.64.0.1",
            "100.127.255.255",
            "0.0.0.0",
            "::1",
            "fdaa:0:1::2",
            "fe80::1",
        ] {
            assert!(!is_public(proxy.parse()?), "{proxy}");
        }
        Ok(())
    }
}
