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
    if req.method().is_safe() || same_origin(req.headers()) {
        next.run(req).await
    } else {
        (StatusCode::FORBIDDEN, "Cross-origin request refused.").into_response()
    }
}

fn same_origin(headers: &HeaderMap) -> bool {
    if let Some(site) = headers.get("sec-fetch-site") {
        // "none": the visitor did it themselves (typed URL, bookmark).
        // "same-site" is refused: a sibling subdomain may be someone else's.
        return matches!(site.as_bytes(), b"same-origin" | b"none");
    }
    let Some(origin) = headers.get(ORIGIN) else {
        return true;
    };
    // Origin is scheme://host[:port]; compare it with the Host it was sent to.
    let origin_host = origin
        .to_str()
        .ok()
        .and_then(|o| o.split_once("://"))
        .map(|(_, h)| h);
    let host = headers.get(HOST).and_then(|h| h.to_str().ok());
    origin_host.is_some() && origin_host == host
}

#[cfg(test)]
mod tests {
    use super::same_origin;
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
        assert!(same_origin(&headers(&[("sec-fetch-site", "same-origin")])));
        assert!(same_origin(&headers(&[("sec-fetch-site", "none")])));
        assert!(!same_origin(&headers(&[("sec-fetch-site", "cross-site")])));
        assert!(!same_origin(&headers(&[("sec-fetch-site", "same-site")])));
        // Fetch metadata wins over a matching Origin.
        assert!(!same_origin(&headers(&[
            ("sec-fetch-site", "cross-site"),
            ("origin", "https://book.example"),
            ("host", "book.example")
        ])));
        // Older browsers: Origin against Host.
        let ok = [("origin", "https://book.example"), ("host", "book.example")];
        assert!(same_origin(&headers(&ok)));
        let evil = [("origin", "https://evil.example"), ("host", "book.example")];
        assert!(!same_origin(&headers(&evil)));
        assert!(!same_origin(&headers(&[
            ("origin", "null"),
            ("host", "book.example")
        ])));
        // Neither header: not a browser, so no ambient cookies to forge with.
        assert!(same_origin(&headers(&[])));
    }
}
