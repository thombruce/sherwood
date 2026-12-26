use std::net::{IpAddr, Ipv6Addr};
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use governor::clock::{Clock, DefaultClock};
use governor::{DefaultKeyedRateLimiter, Quota};

use crate::ClientIp;

// One token bucket per client, shared by every request the server handles.
pub type Limiter = Arc<DefaultKeyedRateLimiter<IpAddr>>;

// `per_minute` requests a minute per client, allowing a burst of as many.
pub fn limiter(per_minute: NonZeroU32) -> Limiter {
    Arc::new(DefaultKeyedRateLimiter::keyed(Quota::per_minute(
        per_minute,
    )))
}

// Layer: refuse a client over its limit with 429 and `Retry-After`. A request
// with no `ClientIp` (no connection info: tests) isn't limited.
pub async fn limit(State(limiter): State<Limiter>, req: Request, next: Next) -> Response {
    let Some(&ClientIp(ip)) = req.extensions().get::<ClientIp>() else {
        return next.run(req).await;
    };
    match limiter.check_key(&key(ip)) {
        Ok(()) => next.run(req).await,
        Err(not_until) => {
            // Whole seconds, rounded up, so a client that waits is let in.
            let wait = not_until
                .wait_time_from(DefaultClock::default().now())
                .as_secs()
                .saturating_add(1);
            (
                StatusCode::TOO_MANY_REQUESTS,
                [(header::RETRY_AFTER, wait.to_string())],
                "Too many requests.",
            )
                .into_response()
        }
    }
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
    use super::key;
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
}
