// Requests as a browser sends them, and a response's body, for a site's
// router tests (`oneshot`). Behind the `testing` feature: a site enables it
// in its dev-dependencies.

use axum::body::Body;
use axum::http::header::CONTENT_TYPE;
use axum::http::{Request, request};
use axum::response::Response;

/// Errors a test can `?`.
pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// A GET of `uri`.
///
/// # Errors
///
/// If `uri` isn't one.
pub fn get(uri: &str) -> Result<Request<Body>, axum::http::Error> {
    Request::builder().uri(uri).body(Body::empty())
}

/// A form post to `uri`, `form` already encoded (`"title=Milk&due="`), from
/// the same site: through `Site`'s cross-origin check, as a browser's is.
///
/// # Errors
///
/// If `uri` isn't one.
pub fn post(uri: &str, form: &str) -> Result<Request<Body>, axum::http::Error> {
    post_builder(uri).body(Body::from(form.to_owned()))
}

/// The builder [`post`] uses, for a request it doesn't make: a `Cookie`, say.
pub fn post_builder(uri: &str) -> request::Builder {
    Request::builder()
        .method("POST")
        .uri(uri)
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header("sec-fetch-site", "same-origin")
}

/// The request as htmx sends it for part of a page (`HX-Request`), so a
/// handler's [`Htmx::fragment`](crate::Htmx::fragment) is true.
#[must_use]
pub fn htmx(mut req: Request<Body>) -> Request<Body> {
    req.headers_mut()
        .insert("hx-request", axum::http::HeaderValue::from_static("true"));
    req
}

/// A response's body, as text.
///
/// # Errors
///
/// If it can't be read, or isn't UTF-8.
pub async fn body_string(res: Response) -> Result<String, BoxError> {
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await?;
    Ok(String::from_utf8(bytes.to_vec())?)
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use super::*;
    use crate::Htmx;

    #[test]
    fn posts_are_same_origin_forms_and_htmx_asks_for_a_fragment() -> Result<(), BoxError> {
        let req = post("/todos", "title=Milk")?;
        assert_eq!(req.method(), "POST");
        assert_eq!(
            req.headers()
                .get("sec-fetch-site")
                .map(axum::http::HeaderValue::as_bytes),
            Some(&b"same-origin"[..])
        );
        assert!(!Htmx::from_headers(req.headers()).fragment());
        assert!(Htmx::from_headers(htmx(req).headers()).fragment());
        Ok(())
    }
}
