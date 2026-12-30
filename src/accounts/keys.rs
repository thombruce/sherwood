// SSH keys linked to accounts (`Site::ssh_keys`): who an SSH visitor is,
// from the key they proved they hold, and the keys page, `/keys`.
use std::future::Future;
use std::sync::Arc;

use axum::Extension;
use axum::extract::Path;
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use maud::{Markup, html};

use super::{Account, SignedIn, Store, signed_in};
use crate::identity::Identified;
use crate::{Site, SiteContent, page};

/// One of an account's linked keys, as the keys page lists it.
#[derive(Clone, Debug)]
pub struct Key {
    /// The key's id in the site's table, for removing it.
    pub id: i64,
    /// `SHA256:…`, as `ssh-keygen -l` shows it.
    pub fingerprint: String,
}

/// A site's SSH key storage, in its own SQL, beside its [`Store`].
///
/// A table of keys, each linked to one account, unique by fingerprint (an
/// index on the key itself can't hold a long RSA key), and removed with its
/// account.
pub trait KeyStore: Store {
    /// The account a key is linked to, by its fingerprint.
    fn by_fingerprint(
        &self,
        fingerprint: &str,
    ) -> impl Future<Output = Result<Option<Self::Account>, Self::Error>> + Send;

    /// An account's keys, in the order they were linked.
    fn keys(&self, account: i64) -> impl Future<Output = Result<Vec<Key>, Self::Error>> + Send;

    /// Removes one of `account`'s keys; false if it has no key `key` (another
    /// account's included).
    fn unlink_key(
        &self,
        account: i64,
        key: i64,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send;
}

// The store, for the keys page's handlers.
#[derive(Clone)]
struct Keys<St>(St);

// Set when the site has a keys page, so the nav's account line links it.
#[derive(Clone, Copy)]
pub struct KeysPage;

impl<S: Clone + Send + Sync + 'static> Site<S> {
    /// Sign SSH visitors in by their keys, linked to accounts in the site's
    /// [`KeyStore`]: a visitor who proves they hold a linked key is that
    /// account, as `ScreenContext::user` (its name) and
    /// `ScreenContext::account` (the site's model). Adds `/keys`, an
    /// account's keys (to remove one), and "SSH keys" to the nav's account
    /// line. Needs [`Site::accounts`]. Replaces any `Site::ssh_identity`.
    ///
    /// An open SSH session keeps its account until it disconnects, a key
    /// removed meanwhile included.
    #[must_use]
    pub fn ssh_keys<St: KeyStore>(mut self, store: St) -> Self {
        let lookup = store.clone();
        self.identity = Some(Arc::new(move |_, key| {
            let store = lookup.clone();
            Box::pin(async move {
                let account = store
                    .by_fingerprint(key.fingerprint())
                    .await
                    .map_err(|err| err.to_string())?;
                Ok(account.map(|account| Identified {
                    name: account.name().to_owned(),
                    account: Some(Arc::new(account)),
                }))
            })
        }));
        self.layers
            .push(Box::new(|router| router.layer(Extension(KeysPage))));
        let keys = Extension(Keys(store));
        self.route("/keys", signed_in(get(show::<St>)).layer(keys.clone()))
            .route(
                "/keys/{id}/delete",
                signed_in(post(unlink::<St>)).layer(keys),
            )
    }
}

// GET /keys
async fn show<St: KeyStore>(
    SignedIn(account): SignedIn<St::Account>,
    Extension(Keys(store)): Extension<Keys<St>>,
    content: SiteContent,
) -> Response {
    match store.keys(account.id()).await {
        Ok(keys) => Html(page("SSH keys", &body(&keys), &content)).into_response(),
        Err(err) => super::web::failed(&content, &err),
    }
}

// POST /keys/{id}/delete: one of this account's keys, else a 404 (another
// account's or a gone one alike, so ids say nothing).
async fn unlink<St: KeyStore>(
    SignedIn(account): SignedIn<St::Account>,
    Extension(Keys(store)): Extension<Keys<St>>,
    content: SiteContent,
    Path(id): Path<i64>,
) -> Response {
    match store.unlink_key(account.id(), id).await {
        Ok(true) => Redirect::to("/keys").into_response(),
        Ok(false) => {
            let body = html! {
                h1 { "SSH keys" }
                p role="alert" { "That key isn't linked to your account." }
                p { a href="/keys" { "SSH keys" } }
            };
            (
                StatusCode::NOT_FOUND,
                Html(page("SSH keys", &body, &content)),
            )
                .into_response()
        }
        Err(err) => super::web::failed(&content, &err),
    }
}

fn body(keys: &[Key]) -> Markup {
    html! {
        h1 { "SSH keys" }
        p { "A key linked here signs you in when you connect over SSH with it." }
        @if keys.is_empty() {
            p { "No keys linked yet." }
        } @else {
            ul {
                @for key in keys {
                    li {
                        code { (key.fingerprint) } " "
                        form method="post" action={ "/keys/" (key.id) "/delete" } {
                            button.button-link aria-label={ "Remove " (key.fingerprint) } { "Remove" }
                        }
                    }
                }
            }
        }
    }
}
