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

/// Runs the action a site registered on `path`'s screen under `key`
/// (`Site::action`), as a visitor pressing it and typing `input` would.
///
/// With the same timeout, and errors turned into a "try again" refusal. An
/// action that's `signed_in()` isn't offered to an anonymous visitor
/// (`ctx.user` is `None`), and this says so, as no action on that key does.
///
/// # Errors
///
/// The site wouldn't start (`Site::load`'s checks on its screens and
/// actions), no action on `path` under `key`, or one not offered to this
/// visitor.
#[cfg(feature = "accounts")]
pub async fn act<S: Clone + Send + Sync + 'static>(
    site: &crate::Site<S>,
    path: &str,
    key: char,
    ctx: crate::ScreenContext<S>,
    input: &str,
) -> Result<crate::Outcome, BoxError> {
    checked(site)?;
    let (path, action, run) = site
        .actions
        .iter()
        .find(|(p, a, _)| *p == path && a.key == key)
        .ok_or_else(|| format!("no action on {path} under {key:?}"))?;
    if action.signed_in && ctx.user.is_none() {
        return Err(
            format!("{path}'s {key:?} is for the signed in, not offered to this visitor").into(),
        );
    }
    Ok(crate::screen::act(run, path, ctx, input.to_owned()).await)
}

// What `Site::load` checks of a site's screens and actions, so a test
// can't pass on a site that won't start.
#[cfg(feature = "accounts")]
fn checked<S: Clone + Send + Sync + 'static>(site: &crate::Site<S>) -> Result<(), BoxError> {
    site.check_screens()?;
    site.check_actions()?;
    site.check_accounts()?;
    Ok(())
}

/// The text of the screen a site registered at `path` (`Site::screen`), as
/// a visitor opening it would see it: a failure as its message.
///
/// # Errors
///
/// The site wouldn't start (`Site::load`'s checks), or no screen at `path`.
#[cfg(feature = "accounts")]
pub async fn screen<S: Clone + Send + Sync + 'static>(
    site: &crate::Site<S>,
    path: &str,
    ctx: crate::ScreenContext<S>,
) -> Result<ratatui::text::Text<'static>, BoxError> {
    checked(site)?;
    let (path, load) = site
        .screens
        .iter()
        .find(|(p, _)| *p == path)
        .ok_or_else(|| format!("no screen at {path}"))?;
    Ok(crate::screen::load(load, path, ctx).await)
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
/// an unknown name's not). Run it once per database, against the site's own
/// in a test: it adds an account named `contract-check`.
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

/// Checks a site's [`KeyStore`](crate::accounts::KeyStore) keeps what
/// Sherwood relies on.
///
/// Each account sees and removes only its own keys, a key is found by its
/// fingerprint as its own account's, and a key links to one account only.
/// Run it once per database, against the site's own in a test: it adds
/// accounts named `contract-keys-a` and `-b`.
///
/// # Errors
///
/// What the store got wrong, or its own error.
#[cfg(feature = "accounts")]
pub async fn keys_contract<St: crate::accounts::KeyStore>(store: &St) -> Result<(), BoxError> {
    use crate::accounts::{Account as _, Inserted};
    let account = |inserted| match inserted {
        Inserted::Made(account) => Ok(account),
        Inserted::Taken => Err::<St::Account, BoxError>("insert: a new name was taken".into()),
    };
    let a = account(
        store
            .insert("contract-keys-a", "hash")
            .await
            .map_err(text)?,
    )?;
    let b = account(
        store
            .insert("contract-keys-b", "hash")
            .await
            .map_err(text)?,
    )?;
    let new_key = || -> Result<crate::SshKey, BoxError> {
        let private =
            russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519)?;
        Ok(crate::SshKey::from_public(private.public_key())?)
    };
    let (hers, his) = (new_key()?, new_key()?);
    let link = |account: i64, key: crate::SshKey| async move {
        match store.link_key(account, &key).await.map_err(text)? {
            Inserted::Made(linked) => Ok::<_, BoxError>(Some(linked)),
            Inserted::Taken => Ok(None),
        }
    };
    let her_key = link(a.id(), hers.clone())
        .await?
        .ok_or("link_key: a new key was taken")?;
    let his_key = link(b.id(), his.clone())
        .await?
        .ok_or("link_key: a new key was taken")?;
    if her_key.fingerprint != hers.fingerprint() {
        return Err("link_key: the key linked isn't the key given".into());
    }
    if link(b.id(), hers.clone()).await?.is_some() {
        return Err("link_key: a key linked to another account wasn't taken".into());
    }
    if link(a.id(), hers.clone()).await?.is_some() {
        return Err("link_key: a key linked to the same account again wasn't taken".into());
    }
    let second = link(a.id(), new_key()?)
        .await?
        .ok_or("link_key: a new key was taken")?;
    if store
        .by_fingerprint("SHA256:nobody")
        .await
        .map_err(text)?
        .is_some()
    {
        return Err("by_fingerprint: an unknown key found an account".into());
    }
    let found = store
        .by_fingerprint(hers.fingerprint())
        .await
        .map_err(text)?;
    if found.as_ref().map(crate::accounts::Account::id) != Some(a.id()) {
        return Err("by_fingerprint: a key didn't find its own account".into());
    }
    let ids =
        |keys: Vec<crate::accounts::Key>| keys.into_iter().map(|key| key.id).collect::<Vec<_>>();
    if ids(store.keys(a.id()).await.map_err(text)?) != vec![her_key.id, second.id] {
        return Err("keys: an account's keys aren't just its own, in the order linked".into());
    }
    if store.unlink_key(a.id(), his_key.id).await.map_err(text)? {
        return Err("unlink_key: an account removed another's key".into());
    }
    if ids(store.keys(b.id()).await.map_err(text)?) != vec![his_key.id] {
        return Err("unlink_key: another account's key went".into());
    }
    if !store.unlink_key(a.id(), her_key.id).await.map_err(text)? {
        return Err("unlink_key: an account couldn't remove its own key".into());
    }
    if store
        .by_fingerprint(hers.fingerprint())
        .await
        .map_err(text)?
        .is_some()
    {
        return Err("unlink_key: a removed key still finds its account".into());
    }
    Ok(())
}

/// A [`ScreenContext`](crate::ScreenContext) as an SSH visitor's screens
/// and actions get it, for testing a site's screen and action functions.
///
/// `content` is the site's, loaded (`site.load()?`). `account` is who their
/// key signed them in as (`Site::ssh_keys`), and its name becomes `user`;
/// `None` for an anonymous visitor.
#[cfg(feature = "accounts")]
#[must_use]
pub fn screen_context<S, A: crate::accounts::Account>(
    state: S,
    content: std::sync::Arc<crate::Content>,
    account: Option<A>,
) -> crate::ScreenContext<S> {
    crate::ScreenContext {
        state,
        content,
        user: account.as_ref().map(|a| a.name().to_owned()),
        account: account.map(|a| {
            let any: std::sync::Arc<dyn std::any::Any + Send + Sync> = std::sync::Arc::new(a);
            any
        }),
    }
}

#[cfg(feature = "accounts")]
fn text(err: impl std::fmt::Display) -> BoxError {
    err.to_string().into()
}

/// Run a site's registered command as `serve` would for `mysite NAME ARGS…`.
///
/// Its migrations run first, with `sqlx`, for a registered command but
/// `migrate`; `stdin` is its secret's input. What it said, or why it
/// failed (an unknown command, refused with the list, or the migrations
/// before it).
///
/// # Errors
/// The command's failure, as it said it, or the migrations' before it.
pub async fn command<S: Clone + Send + Sync + 'static>(
    site: &crate::Site<S>,
    name: &str,
    args: &[&str],
    stdin: &str,
) -> Result<String, String> {
    let words: Vec<String> = std::iter::once(name)
        .chain(args.iter().copied())
        .map(str::to_owned)
        .collect();
    let input = crate::command::Input::Given(stdin.to_owned());
    #[cfg(feature = "sqlx")]
    let before = site.migrate.as_ref();
    #[cfg(not(feature = "sqlx"))]
    let before = None;
    match crate::command::run(&site.commands, &site.state, before, "site", &words, input).await {
        Some(Ok(said)) => Ok(said),
        Some(Err(
            crate::command::Failure::Command(why) | crate::command::Failure::Migration(why),
        )) => Err(why),
        None => Err("no command".to_owned()),
    }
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
