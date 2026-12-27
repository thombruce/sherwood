// `Site::htmx`: a vendored htmx (2.0.11, 0BSD: `htmx/LICENSE`) served
// fingerprinted at `/htmx.js`, with Sherwood's focus handling appended, the
// config pages carry, and the `Vary` every response gets.
use std::sync::LazyLock;

use axum::extract::RawQuery;
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};

use crate::assets;

pub const PATH: &str = "/htmx.js";

pub const JS: &str = concat!(
    include_str!("htmx/htmx.min.js"),
    "\n",
    include_str!("htmx/sherwood.js")
);

// htmx's `<meta name="htmx-config">`. No history cache: snapshots of
// signed-in pages would sit in `sessionStorage`, so Back reloads instead
// (and not as an htmx request, which a handler could answer with a
// fragment). Error responses are swapped too: htmx ignores 4xx and 5xx by
// default, but here each is a page meant to be seen (a form re-rendered
// with its errors, a failed login, a 404, a 429), and without the swap a
// boosted click would silently do nothing. They still fire htmx's error
// event. 204 is htmx's default (nothing to swap).
pub const CONFIG: &str = r#"{"historyCacheSize":0,"refreshOnHistoryMiss":true,"historyRestoreAsHxRequest":false,"responseHandling":[{"code":"204","swap":false},{"code":"[23]..","swap":true},{"code":"[45]..","swap":true,"error":true}]}"#;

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

// Responses differ by `HX-Request` once handlers return fragments, so a
// cache mustn't serve one at a page's URL (Back would show a bare fragment).
pub async fn vary(mut res: Response) -> Response {
    res.headers_mut()
        .append(header::VARY, HeaderValue::from_static("HX-Request"));
    res
}
