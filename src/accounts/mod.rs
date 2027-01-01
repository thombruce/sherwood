//! Accounts, behind the `accounts` feature: signing in by name and password,
//! over the site's own tables.
//!
//! The site keeps its `users` table, its migrations and its model, and
//! writes their storage: [`Account`] on its model, [`Store`] on its
//! database. Sherwood does everything else, the same for every site:
//! checking passwords (argon2, a few at a time, as long for an unknown name),
//! sessions and their cookie, `/login` and `/logout`, the guard on routes
//! ([`signed_in`]), the signed-in account in handlers ([`SignedIn`]), the
//! nav's account line, and the account commands ([`cli`]). Who may sign up,
//! and what an account may see or change, stay the site's.
//!
//! ```ignore
//! Site::with_state(&CONTENT, pool.clone())
//!     .accounts(Accounts::new(Db(pool.clone()), session_store).home("/todos"))
//!     .route("/todos", signed_in(get(todos::show)))
//! ```

mod backend;
pub mod cli;
mod codes;
mod keys;
mod rules;
mod sessions;
mod web;

#[cfg(all(test, feature = "testing"))]
mod tests;

pub(crate) use sessions::Sweep;

use std::fmt::Display;
use std::future::Future;

use axum::Extension;
use axum::extract::FromRequestParts;
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::middleware::from_fn;
use axum::routing::{MethodRouter, get, post};
use tower_sessions::{ExpiredDeletion, SessionStore};

use crate::Site;
pub use backend::Error;
pub use keys::{Key, KeyStore};
pub use rules::{check_name, check_password};
pub use web::{Field, SignUp, SignedUp};

/// A site's account model: an `impl` on its own `User`, so Sherwood can
/// sign it in.
pub trait Account: Clone + Send + Sync + 'static {
    /// Its id, stable for the account's life: what a session holds.
    fn id(&self) -> i64;
    /// The name it signs in with.
    fn name(&self) -> &str;
    /// Its argon2 hash, as [`cli`] and [`SignUp`] stored it (`password-auth`'s
    /// PHC string). Never shown, logged or put in a session.
    fn password_hash(&self) -> &str;
}

/// An insert's outcome: the new account, or its name taken.
#[non_exhaustive]
pub enum Inserted<A> {
    Made(A),
    Taken,
}

/// A site's account storage, in its own SQL: an `impl` on a newtype around
/// its pool (`struct Db(PgPool)`), as the orphan rule bars one on the pool.
///
/// Names are unique ignoring case (a `citext` or `COLLATE NOCASE` column):
/// `by_name` finds "Ada" for "ada", and `insert` says [`Inserted::Taken`] for
/// a name differing only in case. `testing::accounts_contract` checks a store
/// keeps these.
pub trait Store: Clone + Send + Sync + 'static {
    type Account: Account;
    type Error: Display + Send + Sync + 'static;

    fn by_id(
        &self,
        id: i64,
    ) -> impl Future<Output = Result<Option<Self::Account>, Self::Error>> + Send;

    fn by_name(
        &self,
        name: &str,
    ) -> impl Future<Output = Result<Option<Self::Account>, Self::Error>> + Send;

    fn insert(
        &self,
        name: &str,
        password_hash: &str,
    ) -> impl Future<Output = Result<Inserted<Self::Account>, Self::Error>> + Send;

    /// False if there's no such account. A changed hash signs its sessions
    /// out.
    fn set_password_hash(
        &self,
        name: &str,
        password_hash: &str,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send;
}

/// Accounts for [`Site::accounts`].
///
/// The site's [`Store`], and where sessions are kept: any `tower_sessions`
/// store that can delete expired ones, such as `tower-sessions-sqlx-store`'s,
/// in the site's database.
pub struct Accounts<St, Ss> {
    store: St,
    sessions: Ss,
    home: &'static str,
    sign_up: bool,
}

impl<St: Store, Ss> Accounts<St, Ss> {
    #[must_use]
    pub const fn new(store: St, sessions: Ss) -> Self {
        Self {
            store,
            sessions,
            home: "/",
            sign_up: false,
        }
    }

    /// Where a login goes without a `next` (default `/`).
    #[must_use]
    pub const fn home(mut self, path: &'static str) -> Self {
        self.home = path;
        self
    }

    /// Open sign-up: anyone can make an account at `/signup` (`GET`, the
    /// form; `POST`, made, signed in and sent home), limited to 5 a minute
    /// per client as logins are, with "Sign up" beside "Log in" in the nav.
    /// Off by default (accounts by command, `cli`); a site with its own rules
    /// (invitations) writes its own route over [`SignUp`] instead.
    #[must_use]
    pub const fn sign_up(mut self) -> Self {
        self.sign_up = true;
        self
    }
}

impl<S: Clone + Send + Sync + 'static> Site<S> {
    /// Sign-in by name and password, over the site's own tables: `GET`/`POST
    /// /login` and `POST /logout`, sessions (a cookie, `__Host-id`, kept for
    /// 30 days of inactivity), the nav's account line (unless the site set
    /// its own `frame`, before or after), and the signed-in account for
    /// [`signed_in`] routes and the [`SignedIn`] extractor, and the commands
    /// `add-user NAME` and `set-password NAME` ([`Site::command`]). Logins are limited
    /// to 5 a minute per client; expired sessions are swept hourly by
    /// `serve`. A page that can't reach the sessions (the database down)
    /// says so.
    #[must_use]
    pub fn accounts<St, Ss>(mut self, accounts: Accounts<St, Ss>) -> Self
    where
        St: Store,
        Ss: SessionStore + ExpiredDeletion + Clone,
    {
        let Accounts {
            store,
            sessions,
            home,
            sign_up,
        } = accounts;
        let commands = store.clone();
        let auth = backend::layer(store, sessions::UpdateOnly::new(sessions.clone()));
        self.layers.push(Box::new(move |router| {
            router
                .layer(from_fn(web::resolve::<St>))
                .layer(from_fn(web::mark))
                .layer(auth.clone())
                .layer(from_fn(web::outage))
        }));
        self.sweep = Some(sessions::sweeper(sessions));
        self.accounts_type = Some(std::any::TypeId::of::<St::Account>());
        if self.frame.is_none() {
            self.frame = Some(crate::frame::boxed(web::nav::<S, St::Account>));
        }
        let login = get(web::login_form::<St>)
            .post(web::login::<St>)
            .layer(Extension(web::Home(home)));
        let adding = commands.clone();
        let site = self
            .route("/login", login)
            .route("/logout", post(web::logout::<St>))
            .rate_limit("/login", 5)
            .command(
                "add-user",
                "NAME",
                "make an account (its password prompted for, or on stdin)",
                move |ctx| cli::command(adding.clone(), "add-user", ctx),
            )
            .command(
                "set-password",
                "NAME",
                "change a password, signing its sessions out",
                move |ctx| cli::command(commands.clone(), "set-password", ctx),
            );
        if !sign_up {
            return site;
        }
        let mut site = site
            .route(
                "/signup",
                get(web::signup_form::<St>)
                    .post(web::signup::<St>)
                    .layer(Extension(web::Home(home))),
            )
            .rate_limit("/signup", 5);
        // For the nav's "Sign up".
        site.layers
            .push(Box::new(|router| router.layer(Extension(web::SignUpPage))));
        site
    }
}

/// A route for the signed in, as [`Action::signed_in`](crate::Action) is
/// for an SSH action.
///
/// Signed out, a page goes to `/login` and comes back after; a post goes
/// back to the page it came from (its own URL is POST-only); htmx is sent
/// there as a whole-page visit.
pub fn signed_in<S: Clone + Send + Sync + 'static>(route: MethodRouter<S>) -> MethodRouter<S> {
    route.layer(from_fn(web::require))
}

/// The signed-in account, the site's own model: a handler's argument on a
/// [`signed_in`] route (otherwise a 401), or `Option<SignedIn<_>>` on a
/// public one.
#[derive(Clone, Debug)]
pub struct SignedIn<A>(pub A);

impl<S: Send + Sync, A: Account> FromRequestParts<S> for SignedIn<A> {
    type Rejection = StatusCode;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, StatusCode> {
        Ok(Self(
            web::current::<A>(parts).ok_or(StatusCode::UNAUTHORIZED)?,
        ))
    }
}

impl<S: Send + Sync, A: Account> axum::extract::OptionalFromRequestParts<S> for SignedIn<A> {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut Parts,
        _: &S,
    ) -> Result<Option<Self>, std::convert::Infallible> {
        Ok(web::current::<A>(parts).map(Self))
    }
}
