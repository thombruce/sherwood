// `Site::htmx`: a vendored htmx (2.0.11, 0BSD: `htmx/LICENSE`) served
// fingerprinted at `/htmx.js` with Sherwood's additions appended
// (`htmx/sherwood.js`: what not to boost, non-page responses, focus), the
// config pages carry, and the `Vary` the site's pages and routes get.
use std::convert::Infallible;
use std::sync::LazyLock;

use axum::extract::{FromRequestParts, RawQuery};
use axum::http::{HeaderMap, HeaderName, HeaderValue, header, request::Parts};
use axum::response::{IntoResponse, Response};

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
/// async fn toggle(hx: Htmx, …) -> Response {
///     let item = todo::toggle(&db, id).await?;
///     if hx.fragment() {
///         Html(item_html(&item).into_string()).into_response()
///     } else {
///         Redirect::to("/").into_response()
///     }
/// }
/// ```
///
/// A fragment answer that fails should be a fragment too (an error message
/// for the target), or set `HX-Retarget: body` and `HX-Reswap: innerHTML`
/// to show a whole page instead: htmx swaps error responses into the
/// request's target like any other. The engine's own 404 and 429 do that.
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
    /// `HX-Target`: the id of the element the response will be swapped
    /// into, if it has one.
    pub target: Option<String>,
}

impl Htmx {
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

// An engine page (the 404, a 429) answering a fragment request: show it as
// the whole page, not inside the request's target, where htmx would put a
// full page's nav and main.
pub fn whole_page(headers: &HeaderMap, mut res: Response) -> Response {
    if Htmx::from_headers(headers).fragment() {
        let headers = res.headers_mut();
        headers.insert(
            HeaderName::from_static("hx-retarget"),
            HeaderValue::from_static("body"),
        );
        headers.insert(
            HeaderName::from_static("hx-reswap"),
            HeaderValue::from_static("innerHTML"),
        );
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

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
