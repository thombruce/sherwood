// Cross-origin protection (CSRF), on every registered route unless
// `Site::allow_cross_origin` exempts it. Moved from the guestbook.
use axum::extract::Request;
use axum::http::header::{HOST, ORIGIN};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

// Refuse cross-origin form posts (and other unsafe methods). Browsers label
// every request with `Sec-Fetch-Site`, or on older ones `Origin`, and a page
// on another site can't forge either. A request with neither isn't from a
// browser, so it carries no visitor's cookies to abuse and passes (a webhook,
// curl). ponytail: the browser's headers instead of a token; with SameSite
// cookies too, a token would only matter for browsers that send neither
// header nor honour SameSite.
pub async fn protect(req: Request, next: Next) -> Response {
    if req.method().is_safe() || same_origin(req.headers(), host(&req)) {
        next.run(req).await
    } else {
        (StatusCode::FORBIDDEN, "Cross-origin request refused.").into_response()
    }
}

// The host the request was sent to: `Host` over HTTP/1.1, the URI's
// authority (`:authority`) over HTTP/2, which has no `Host` header.
pub fn host(req: &Request) -> Option<&str> {
    req.headers()
        .get(HOST)
        .and_then(|h| h.to_str().ok())
        .or_else(|| {
            req.uri()
                .authority()
                .map(axum::http::uri::Authority::as_str)
        })
}

fn same_origin(headers: &HeaderMap, host: Option<&str>) -> bool {
    if let Some(site) = headers.get("sec-fetch-site") {
        // "none": the visitor did it themselves (typed URL, bookmark).
        // "same-site" is refused: a sibling subdomain may be someone else's.
        return matches!(site.as_bytes(), b"same-origin" | b"none");
    }
    let Some(origin) = headers.get(ORIGIN) else {
        return true;
    };
    // Origin is scheme://host[:port]; compare it with the host it was sent to.
    let origin_host = origin
        .to_str()
        .ok()
        .and_then(|o| o.split_once("://"))
        .map(|(_, h)| h);
    origin_host.is_some() && origin_host == host
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use super::{host, same_origin};
    use axum::body::Body;
    use axum::extract::Request;
    use axum::http::{HeaderMap, HeaderName, HeaderValue};

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        pairs
            .iter()
            .map(|(name, value)| {
                (
                    HeaderName::from_static(name),
                    HeaderValue::from_static(value),
                )
            })
            .collect()
    }

    #[test]
    fn same_origin_reads_fetch_metadata_then_origin() {
        let host = Some("book.example");
        let check = |pairs: &[(&'static str, &'static str)]| same_origin(&headers(pairs), host);
        assert!(check(&[("sec-fetch-site", "same-origin")]));
        assert!(check(&[("sec-fetch-site", "none")]));
        assert!(!check(&[("sec-fetch-site", "cross-site")]));
        assert!(!check(&[("sec-fetch-site", "same-site")]));
        // Fetch metadata wins over a matching Origin.
        assert!(!check(&[
            ("sec-fetch-site", "cross-site"),
            ("origin", "https://book.example")
        ]));
        // Older browsers: Origin against the host.
        assert!(check(&[("origin", "https://book.example")]));
        assert!(!check(&[("origin", "https://evil.example")]));
        assert!(!check(&[("origin", "null")]));
        assert!(!same_origin(
            &headers(&[("origin", "https://book.example")]),
            None
        ));
        // Neither header: not a browser, so no ambient cookies to forge with.
        assert!(check(&[]));
    }

    #[test]
    fn host_falls_back_to_the_authority() -> Result<(), axum::http::Error> {
        // HTTP/1.1: the Host header.
        let req = Request::builder()
            .uri("/form")
            .header("host", "book.example")
            .body(Body::empty())?;
        assert_eq!(host(&req), Some("book.example"));
        // HTTP/2: no Host header, the authority in the URI.
        let req = Request::builder()
            .uri("https://book.example/form")
            .body(Body::empty())?;
        assert_eq!(host(&req), Some("book.example"));
        Ok(())
    }
}
