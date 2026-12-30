// axum-login's backend over a site's `Store`: checking a name and password,
// and finding a session's account. Kept out of the public API.
use std::fmt;
use std::sync::LazyLock;
use std::time::Duration;

use axum_login::{AuthManagerLayer, AuthManagerLayerBuilder, AuthUser, AuthnBackend};
use serde::Deserialize;
use tokio::sync::Semaphore;
use tower_sessions::cookie::SameSite;
use tower_sessions::cookie::time::Duration as CookieDuration;
use tower_sessions::{Expiry, SessionManagerLayer, SessionStore};

use super::{Account, Store};

pub type AuthSession<St> = axum_login::AuthSession<Backend<St>>;

// Sessions as cookies kept for 30 days of inactivity: saved on every
// request, so each moves the expiry on (a write per request).
// Lax, not the default Strict: a link here from elsewhere arrives signed
// in. Cross-site posts stay refused, by the browser (Lax cookies aren't sent
// on them) and by Sherwood's cross-origin check. Secure: HTTPS only, which
// browsers count localhost as. `__Host-`: the browser takes it only Secure,
// from this host, for /, so a sibling subdomain can't plant one.
pub fn layer<St: Store, Ss: SessionStore + Clone>(
    store: St,
    sessions: Ss,
) -> AuthManagerLayer<Backend<St>, Ss> {
    let sessions = SessionManagerLayer::new(sessions)
        .with_name("__Host-id")
        .with_same_site(SameSite::Lax)
        .with_secure(true)
        .with_always_save(true)
        .with_expiry(Expiry::OnInactivity(CookieDuration::days(30)));
    AuthManagerLayerBuilder::new(Backend::new(store), sessions).build()
}

#[derive(Clone)]
pub struct Backend<St> {
    pub(super) store: St,
}

impl<St> Backend<St> {
    // `NOBODY` made now, not on the first unknown name's login, which would
    // take longer (and on an async worker).
    fn new(store: St) -> Self {
        LazyLock::force(&NOBODY);
        Self { store }
    }
}

// Argon2 hashes and checks at once: each takes ~19 MiB, so a burst of logins
// can't take the machine's memory (the per-client rate limit doesn't see a
// burst spread over clients, or any client behind a proxy it can't see past).
pub(super) static CHECKS: Semaphore = Semaphore::const_new(4);

// What an unknown name's password is checked against, so a login takes as
// long whether or not the name exists (argon2's time would otherwise tell).
static NOBODY: LazyLock<String> = LazyLock::new(|| password_auth::generate_hash("nobody"));

// Runs `work` (argon2) off the async workers, holding one of `CHECKS`. The
// permit goes with the work, which runs to the end even if the request is
// dropped (a client gone), so the cap holds then too; a wait over 5s is
// refused (busy) rather than queued for ever.
pub async fn argon2<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Error> {
    let permit = tokio::time::timeout(Duration::from_secs(5), CHECKS.acquire())
        .await
        .map_err(|_| Error::Busy)?
        .map_err(|_| Error::Busy)?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
    .await
    .map_err(|err| Error::Store(err.to_string()))
}

// A hash for a new password.
pub async fn hash(password: &str) -> Result<String, Error> {
    let password = password.to_owned();
    argon2(move || password_auth::generate_hash(password)).await
}

// A signed-in account, as a session knows it.
#[derive(Clone)]
pub struct Signed<A> {
    pub account: A,
    // What a session holds to notice a password change: a digest of the
    // hash, not the hash, which session rows (and their backups) would
    // otherwise carry, crackable offline.
    auth_hash: [u8; 32],
}

impl<A: Account> Signed<A> {
    pub(super) fn new(account: A) -> Self {
        use sha2::{Digest, Sha256};
        let auth_hash = Sha256::digest(account.password_hash().as_bytes()).into();
        Self { account, auth_hash }
    }
}

// Without the hash, which mustn't reach a log.
impl<A: Account> fmt::Debug for Signed<A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Signed")
            .field("id", &self.account.id())
            .finish_non_exhaustive()
    }
}

impl<A: Account> AuthUser for Signed<A> {
    type Id = i64;

    fn id(&self) -> i64 {
        self.account.id()
    }

    // Changing the password changes this, which signs out every session.
    fn session_auth_hash(&self) -> &[u8] {
        &self.auth_hash
    }
}

// The login form. `next`: where to go after, a path on this site.
#[derive(Clone, Default, Deserialize)]
#[serde(default)]
pub struct Credentials {
    pub username: String,
    pub password: String,
    pub next: String,
}

impl<St: Store> AuthnBackend for Backend<St> {
    type User = Signed<St::Account>;
    type Credentials = Credentials;
    type Error = Error;

    async fn authenticate(&self, creds: Credentials) -> Result<Option<Self::User>, Error> {
        let account = self
            .store
            .by_name(creds.username.trim())
            .await
            .map_err(|err| Error::Store(err.to_string()))?;
        let hash = account.as_ref().map_or_else(
            || NOBODY.clone(),
            |account| account.password_hash().to_owned(),
        );
        let password = creds.password;
        let valid = argon2(move || password_auth::verify_password(password, &hash).is_ok()).await?;
        Ok(account.filter(|_| valid).map(Signed::new))
    }

    async fn get_user(&self, id: &i64) -> Result<Option<Self::User>, Error> {
        let account = self
            .store
            .by_id(*id)
            .await
            .map_err(|err| Error::Store(err.to_string()))?;
        Ok(account.map(Signed::new))
    }
}

/// Why accounts couldn't do something: say [`Busy`](Error::Busy) as "try
/// again in a moment" (a 503), the rest as a failure (a 500).
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The site's store, or the sessions', failed (as text: its error type is
    /// the site's).
    Store(String),
    /// Too many passwords being checked at once.
    Busy,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(err) => f.write_str(err),
            Self::Busy => f.write_str("too many passwords being checked at once"),
        }
    }
}

impl std::error::Error for Error {}
