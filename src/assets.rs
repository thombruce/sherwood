use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::LazyLock;

use axum::extract::RawQuery;
use axum::http::header;
use axum::response::IntoResponse;

// The stylesheet's fingerprint: a hash of its content, so a new Drizzle version
// gets a new URL and browsers can cache each one indefinitely. ponytail:
// std's hasher may change across Rust releases; that only costs visitors one
// extra download after a toolchain update.
static FINGERPRINT: LazyLock<String> = LazyLock::new(|| {
    let mut hasher = DefaultHasher::new();
    drizzle_css::CSS_MIN.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
});

static HREF: LazyLock<String> = LazyLock::new(|| format!("/style.css?v={}", *FINGERPRINT));

// What pages link to: `/style.css?v=<fingerprint>`.
pub fn stylesheet_href() -> &'static str {
    &HREF
}

// Serve the drizzle-css stylesheet from an embedded constant (no static
// files). The current fingerprinted URL is immutable; anything else (a bare
// `/style.css`, an old fingerprint) is revalidated, so it can't go stale.
pub async fn stylesheet(RawQuery(query): RawQuery) -> impl IntoResponse {
    let current = query
        .as_deref()
        .and_then(|q| q.strip_prefix("v="))
        .is_some_and(|v| v == *FINGERPRINT);
    let cache = if current {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    (
        [
            (header::CONTENT_TYPE, "text/css; charset=utf-8"),
            (header::CACHE_CONTROL, cache),
        ],
        drizzle_css::CSS_MIN,
    )
}
