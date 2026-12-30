//! Requests as a browser sends them, and a response's body, for a site's
//! router tests (`oneshot`).
//!
//! Behind the `testing` feature: enable it in a site's dev-dependencies,
//! `sherwood = { version = "0.11.2", features = ["testing"] }`.

use axum::body::Body;
use axum::http::header::CONTENT_TYPE;
use axum::http::{Request, request};
use axum::response::Response;

/// Errors a test can `?` (axum's).
pub use axum::BoxError;

/// A GET of `uri`.
///
/// # Errors
///
/// If `uri` isn't one.
pub fn get(uri: &str) -> Result<Request<Body>, axum::http::Error> {
    get_builder(uri).body(Body::empty())
}

/// The builder [`get`] uses, for a request it doesn't make: a signed-in
/// page's, with a `Cookie`, say.
#[must_use]
pub fn get_builder(uri: &str) -> request::Builder {
    Request::builder().uri(uri)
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
#[must_use]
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

/// Signs `name` in through `/login` (with `Site::accounts`): the session's
/// `Cookie` header, to add to the requests that follow.
///
/// # Errors
///
/// If the login doesn't take (a wrong password, say), or the request fails.
#[cfg(feature = "accounts")]
pub async fn sign_in(
    app: &axum::Router,
    name: &str,
    password: &str,
) -> Result<axum::http::HeaderValue, BoxError> {
    use tower::ServiceExt as _;
    let form = form_urlencoded::Serializer::new(String::new())
        .append_pair("username", name)
        .append_pair("password", password)
        .finish();
    let res = app.clone().oneshot(post("/login", &form)?).await?;
    let cookie = res
        .headers()
        .get(axum::http::header::SET_COOKIE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .filter(|_| res.status() == axum::http::StatusCode::SEE_OTHER)
        .ok_or_else(|| format!("{name} wasn't signed in: {}", res.status()))?;
    Ok(axum::http::HeaderValue::from_str(cookie)?)
}

/// Checks a site's [`Store`](crate::accounts::Store) keeps what Sherwood
/// relies on.
///
/// Names found and taken ignoring case, ids found, a password hash set (and
/// an unknown name's not). Run it against the site's own database in a test:
/// it adds an account named `contract-check`.
///
/// # Errors
///
/// What the store got wrong, or its own error.
#[cfg(feature = "accounts")]
pub async fn accounts_contract<St: crate::accounts::Store>(store: &St) -> Result<(), BoxError> {
    use crate::accounts::{Account as _, Inserted};
    let made = match store
        .insert("Contract-Check", "hash-1")
        .await
        .map_err(text)?
    {
        Inserted::Made(account) => account,
        Inserted::Taken => return Err("insert: a new name was taken".into()),
    };
    if made.name() != "Contract-Check" || made.password_hash() != "hash-1" {
        return Err("insert: the account made isn't the name and hash given".into());
    }
    if !matches!(
        store
            .insert("contract-check", "hash-2")
            .await
            .map_err(text)?,
        Inserted::Taken
    ) {
        return Err("insert: a name differing only in case wasn't taken".into());
    }
    let found = store.by_name("CONTRACT-CHECK").await.map_err(text)?;
    if found.as_ref().map(crate::accounts::Account::id) != Some(made.id()) {
        return Err("by_name: a name in another case wasn't found".into());
    }
    if store.by_id(made.id()).await.map_err(text)?.is_none() {
        return Err("by_id: the account wasn't found".into());
    }
    if !store
        .set_password_hash("contract-CHECK", "hash-3")
        .await
        .map_err(text)?
    {
        return Err("set_password_hash: a name in another case wasn't found".into());
    }
    let changed = store.by_id(made.id()).await.map_err(text)?;
    if changed
        .as_ref()
        .map(crate::accounts::Account::password_hash)
        != Some("hash-3")
    {
        return Err("set_password_hash: the hash didn't change".into());
    }
    if store
        .set_password_hash("contract-nobody", "hash")
        .await
        .map_err(text)?
    {
        return Err("set_password_hash: an unknown name said changed".into());
    }
    Ok(())
}

#[cfg(feature = "accounts")]
fn text(err: impl std::fmt::Display) -> BoxError {
    err.to_string().into()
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
