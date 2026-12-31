// `Site::htmx`: a vendored htmx (2.0.11, 0BSD: `htmx/LICENSE`) served
// fingerprinted at `/htmx.js` with Sherwood's additions appended
// (`htmx/sherwood.js`: what not to boost, non-page responses, focus), the
// config pages carry, and the `Vary` the site's pages and routes get.
use std::convert::Infallible;
use std::sync::LazyLock;

use axum::extract::{FromRequestParts, RawQuery};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header, request::Parts};
use axum::response::{IntoResponse, IntoResponseParts, Response, ResponseParts};

use crate::assets;

pub const PATH: &str = "/htmx.js";

pub const JS: &str = concat!(
    include_str!("htmx/htmx.min.js"),
    "\n",
    include_str!("htmx/sherwood.js")
);

// htmx's `<meta name="htmx-config">`. No history cache: snapshots of
// signed-in pages would sit in `sessionStorage`, so Back reloads the page
// (`refreshOnHistoryMiss`); `historyRestoreAsHxRequest` is only a fallback,
// should htmx ever load history itself, so a handler can't answer it with a
// fragment. No injected indicator `<style>`, which a strict `style-src`
// would block on every page. Error responses are swapped too: htmx ignores
// 4xx and 5xx by default, but here each is a page meant to be seen (a form
// re-rendered with its errors, a failed login, a 404, a 429), and without
// the swap a boosted click would silently do nothing. They still fire
// htmx's error event. 204 is htmx's default (nothing to swap).
pub const CONFIG: &str = r#"{"historyCacheSize":0,"refreshOnHistoryMiss":true,"historyRestoreAsHxRequest":false,"includeIndicatorStyles":false,"responseHandling":[{"code":"204","swap":false},{"code":"[23]..","swap":true},{"code":"[45]..","swap":true,"error":true}]}"#;

static FINGERPRINT: LazyLock<String> = LazyLock::new(|| assets::fingerprint(JS.as_bytes()));
static HREF: LazyLock<String> = LazyLock::new(|| format!("{PATH}?v={}", *FINGERPRINT));

pub fn script_href() -> &'static str {
    &HREF
}

pub async fn script(RawQuery(query): RawQuery) -> impl IntoResponse {
    assets::serve_fingerprinted(
        JS.as_bytes(),
        "text/javascript; charset=utf-8",
        &FINGERPRINT,
        query.as_deref(),
    )
}

// Responses differ by these once handlers return fragments, so a cache
// mustn't serve one at a page's URL (Back would show a bare fragment). Both:
// a boosted request also sends `HX-Request`, and gets the whole page.
pub async fn vary(mut res: Response) -> Response {
    res.headers_mut().append(
        header::VARY,
        HeaderValue::from_static("HX-Request, HX-Boosted"),
    );
    res
}

/// What htmx says about a request, from its headers.
///
/// Take `hx: Htmx` in a handler: [`Htmx::fragment`] tells it to answer with
/// only what changed (the list item a `hx-post` targets) rather than a
/// redirect or a page.
///
/// ```ignore
/// async fn toggle(hx: Htmx, /* … */) -> Response {
///     match (todo::toggle(&db, id).await, hx.fragment()) {
///         (Ok(item), true) => Html(item_html(&item).into_string()).into_response(),
///         (Ok(_), false) => Redirect::to("/").into_response(),
///         (Err(_), true) => {
///             (StatusCode::INTERNAL_SERVER_ERROR, Html(error_html().into_string())).into_response()
///         }
///         (Err(_), false) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
///     }
/// }
/// ```
///
/// A fragment answer that fails should be a fragment too (an error message
/// for the target, or elsewhere with [`Retarget`]), or a whole page with
/// `Retarget::new("body", "innerHTML")`: with [`Site::htmx`](crate::Site::htmx),
/// htmx swaps error responses into the request's target like any other.
/// The engine's own 404 shows as the whole page; its 429 replaces the
/// target's contents.
///
/// The extractor works whoever loads htmx, but the `Vary` header and the
/// error swapping come with [`Site::htmx`](crate::Site::htmx).
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct Htmx {
    /// `HX-Request`: htmx sent it, boosted or not.
    pub request: bool,
    /// `HX-Boosted`: a boosted link or form, which gets the whole page.
    pub boosted: bool,
    /// `HX-History-Restore-Request`: htmx restoring history, which gets the
    /// whole page.
    pub history_restore: bool,
    /// `HX-Target`: the `id` (else `data-id`) of the element the response
    /// will be swapped into, if it has one. htmx percent-encodes a value
    /// that isn't Latin-1 (and sends `HX-Target-URI-AutoEncoded`).
    pub target: Option<String>,
}

impl Htmx {
    /// Read the headers directly: for middleware, or anywhere without an
    /// extractor.
    #[must_use]
    pub fn from_headers(headers: &HeaderMap) -> Self {
        let flag = |name: &str| headers.get(name).is_some_and(|v| v == "true");
        Self {
            request: flag("hx-request"),
            boosted: flag("hx-boosted"),
            history_restore: flag("hx-history-restore-request"),
            target: headers
                .get("hx-target")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned),
        }
    }

    /// Whether to answer with a fragment: htmx asked, and not for a whole
    /// page (a boosted link or form, or a history restore).
    #[must_use]
    pub const fn fragment(&self) -> bool {
        self.request && !self.boosted && !self.history_restore
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Htmx {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Infallible> {
        Ok(Self::from_headers(&parts.headers))
    }
}

/// Swap this response somewhere other than the request's target, and how.
///
/// Sets `HX-Retarget` and `HX-Reswap`, for a fragment answer that belongs
/// elsewhere: a failure into a status line, the whole list where one of its
/// items was the target.
///
/// ```ignore
/// (
///     StatusCode::INTERNAL_SERVER_ERROR,
///     Retarget::new("#status", "innerHTML"),
///     Html("Can't save that right now."),
/// )
///     .into_response()
/// ```
///
/// Only for fragment answers: a page answering a boosted request would be
/// swapped into the target too. It also sends `HX-Reselect: unset`, so an
/// `hx-select` the triggering element inherits doesn't filter the answer
/// down to nothing.
///
/// A header carries only visible ASCII: a selector or swap with anything
/// else (`#café`) can't be sent, and the response becomes a 500 saying so
/// (logged), rather than a panic.
#[derive(Clone, Copy, Debug)]
#[must_use]
pub struct Retarget {
    target: &'static str,
    swap: &'static str,
}

impl Retarget {
    /// `target` a CSS selector (`"#status"`), `swap` an `hx-swap` value
    /// (`"innerHTML"`, `"outerHTML"`).
    pub const fn new(target: &'static str, swap: &'static str) -> Self {
        Self { target, swap }
    }
}

impl IntoResponseParts for Retarget {
    type Error = (StatusCode, &'static str);

    fn into_response_parts(self, mut res: ResponseParts) -> Result<ResponseParts, Self::Error> {
        let (Ok(target), Ok(swap)) = (
            HeaderValue::from_str(self.target),
            HeaderValue::from_str(self.swap),
        ) else {
            tracing::error!(
                "Retarget can't send {:?} / {:?} as headers",
                self.target,
                self.swap
            );
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "A response's htmx target isn't a valid header.",
            ));
        };
        let headers = res.headers_mut();
        headers.insert(HeaderName::from_static("hx-retarget"), target);
        headers.insert(HeaderName::from_static("hx-reswap"), swap);
        headers.insert(
            HeaderName::from_static("hx-reselect"),
            HeaderValue::from_static("unset"),
        );
        Ok(res)
    }
}

// An engine page (the 404) answering a fragment request: show it as the
// whole page, scrolled to the top, not inside the request's target, where
// htmx would put a full page's nav and main.
pub fn whole_page(headers: &HeaderMap, res: Response) -> Response {
    swap(headers, res, Some("body"), "innerHTML show:window:top")
}

// An engine message (the 429's line of text) answering a fragment request:
// into the target, replacing its contents, so the element survives (an
// `outerHTML` or `delete` swap would remove it) and the page stays.
pub fn in_target(headers: &HeaderMap, res: Response) -> Response {
    swap(headers, res, None, "innerHTML")
}

// Override how a fragment request's response is swapped. `HX-Reselect:
// unset` too: an inherited `hx-select` would filter it down to nothing.
fn swap(
    headers: &HeaderMap,
    mut res: Response,
    target: Option<&'static str>,
    style: &'static str,
) -> Response {
    if Htmx::from_headers(headers).fragment() {
        let headers = res.headers_mut();
        if let Some(target) = target {
            headers.insert(
                HeaderName::from_static("hx-retarget"),
                HeaderValue::from_static(target),
            );
        }
        headers.insert(
            HeaderName::from_static("hx-reswap"),
            HeaderValue::from_static(style),
        );
        headers.insert(
            HeaderName::from_static("hx-reselect"),
            HeaderValue::from_static("unset"),
        );
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retarget_sets_where_and_how_to_swap_unfiltered() {
        let res = (Retarget::new("#status", "innerHTML"), "Failed").into_response();
        assert_eq!(
            res.headers().get("hx-reselect").map(HeaderValue::as_bytes),
            Some(&b"unset"[..])
        );
        assert_eq!(
            res.headers().get("hx-retarget").map(HeaderValue::as_bytes),
            Some(&b"#status"[..])
        );
        assert_eq!(
            res.headers().get("hx-reswap").map(HeaderValue::as_bytes),
            Some(&b"innerHTML"[..])
        );
    }

    // A selector a header can't carry is a 500, not a panic.
    #[test]
    fn retarget_refuses_what_a_header_cant_carry() {
        let res = (Retarget::new("#café", "innerHTML"), "Failed").into_response();
        assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(res.headers().get("hx-retarget").is_none());
    }

    #[test]
    fn fragment_means_htmx_asked_for_part_of_a_page() {
        let hx = |names: &[&'static str]| {
            let mut headers = HeaderMap::new();
            for name in names {
                headers.insert(*name, HeaderValue::from_static("true"));
            }
            Htmx::from_headers(&headers).fragment()
        };
        assert!(hx(&["hx-request"]));
        assert!(!hx(&[]));
        assert!(!hx(&["hx-request", "hx-boosted"]));
        assert!(!hx(&["hx-request", "hx-history-restore-request"]));
        // Only "true" counts.
        let mut headers = HeaderMap::new();
        headers.insert("hx-request", HeaderValue::from_static("false"));
        assert!(!Htmx::from_headers(&headers).fragment());
    }
}
