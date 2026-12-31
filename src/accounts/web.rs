// Logging in and out, the guard on `signed_in` routes, the signed-in account
// for handlers, the nav's account line, and a page for an outage.
use axum::Extension;
use axum::Form;
use axum::body::HttpBody;
use axum::extract::{FromRequestParts, Query, Request};
use axum::http::header::{HOST, REFERER};
use axum::http::request::Parts;
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{Html, IntoResponse, Redirect, Response};
use maud::{Markup, html};
use serde::Deserialize;
use tower_sessions::Session;

use super::backend::{self, AuthSession, Credentials, Signed};
use super::rules::{after_login, check_name, check_password};
use super::{Account, Inserted, SignedIn, Store};
use crate::{FrameRequest, Htmx, Retarget, SiteContent, page};

// Where a login goes without a `next`, from `Accounts::home`.
#[derive(Clone, Copy)]
pub struct Home(pub &'static str);

// Whether anyone is signed in, for `require` (which doesn't know the
// model's type).
#[derive(Clone, Copy)]
struct Anyone(bool);

// Inside the auth layer: the session's account, for everything after, as
// `Option<SignedIn<A>>` (public, so a site's own frame can read it).
pub async fn resolve<St: Store>(auth: AuthSession<St>, mut req: Request, next: Next) -> Response {
    let account = auth.user().await.map(|signed| SignedIn(signed.account));
    req.extensions_mut().insert(Anyone(account.is_some()));
    req.extensions_mut().insert(account);
    next.run(req).await
}

pub fn current<A: Account>(parts: &Parts) -> Option<A> {
    let signed = parts.extensions.get::<Option<SignedIn<A>>>()?;
    signed.as_ref().map(|SignedIn(account)| account.clone())
}

// A response from inside the auth layer: the site's own, never the outage.
#[derive(Clone, Copy)]
struct Inside;

// Just inside the auth layer: marks every response that got past it.
pub async fn mark(req: Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    res.extensions_mut().insert(Inside);
    res
}

// `signed_in`'s guard. Signed out, a page goes to the login (coming back
// after), and htmx is told to go there too (a whole-page visit,
// `HX-Redirect`), rather than swapping the login page into part of one.
pub async fn require(hx: Htmx, req: Request, next: Next) -> Response {
    if req
        .extensions()
        .get::<Anyone>()
        .is_some_and(|anyone| anyone.0)
    {
        return next.run(req).await;
    }
    // Back to this page after, for a GET; for a post (a tick, a save), to
    // the page it was posted from, as the post's own URL is POST-only.
    let back = if req.method() == Method::GET || req.method() == Method::HEAD {
        req.uri().path_and_query().map(|pq| pq.as_str().to_owned())
    } else {
        came_from(&req)
    };
    let login = back.map_or_else(
        || "/login".to_owned(),
        |back| {
            let query = form_urlencoded::Serializer::new(String::new())
                .append_pair("next", &back)
                .finish();
            format!("/login?{query}")
        },
    );
    if hx.request {
        (StatusCode::UNAUTHORIZED, [("hx-redirect", login)]).into_response()
    } else {
        Redirect::to(&login).into_response()
    }
}

// The path of the page a request came from (htmx's `HX-Current-URL`, else
// `Referer`), if it's on this site.
fn came_from(req: &Request) -> Option<String> {
    let headers = req.headers();
    // `Host`, else the URI's authority (HTTP/2 has no `Host`).
    let host = headers
        .get(HOST)
        .and_then(|host| host.to_str().ok())
        .or_else(|| {
            req.uri()
                .authority()
                .map(axum::http::uri::Authority::as_str)
        })?;
    let url = headers
        .get("hx-current-url")
        .or_else(|| headers.get(REFERER))?
        .to_str()
        .ok()?;
    let (_, rest) = url.split_once("://")?;
    let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
    (authority == host).then(|| format!("/{path}"))
}

const UNAVAILABLE: &str = "This site can't reach its database right now. Try again in a moment.";

// With the database down, the session layer answers first, before any page
// renders: an empty 500, even for a content page or the stylesheet. This
// (outside it) puts the message there; for htmx, as the whole page (a
// fragment's target, a row, would get a page's nav and heading). Only the
// session layer's own: a response from inside it (`mark`), a site's empty
// 500 included, is left alone.
pub async fn outage(content: SiteContent, hx: Htmx, req: Request, next: Next) -> Response {
    let res = next.run(req).await;
    if res.status() != StatusCode::INTERNAL_SERVER_ERROR
        || res.body().size_hint().exact() != Some(0)
        || res.extensions().get::<Inside>().is_some()
    {
        return res;
    }
    let page = message(&content, StatusCode::INTERNAL_SERVER_ERROR, UNAVAILABLE);
    if hx.fragment() {
        (Retarget::new("body", "innerHTML show:window:top"), page).into_response()
    } else {
        page
    }
}

fn message(content: &SiteContent, status: StatusCode, text: &str) -> Response {
    crate::message(content, status, "Unavailable", text, ("/", "Home"))
}

pub(super) fn failed(content: &SiteContent, err: &dyn std::fmt::Display) -> Response {
    tracing::error!("accounts: {err}");
    message(content, StatusCode::INTERNAL_SERVER_ERROR, UNAVAILABLE)
}

// The nav's account line: who's signed in and Log out, else Log in.
pub async fn nav<S, A: Account>(req: FrameRequest<S>) -> Option<Markup> {
    let current = req.extension::<Option<SignedIn<A>>>()?;
    Some(html! {
        @if let Some(SignedIn(account)) = current {
            "Signed in as " strong { (account.name()) } " · "
            @if req.extension::<super::keys::KeysPage>().is_some() {
                a href="/keys" { "SSH keys" } " · "
            }
            form method="post" action="/logout" { button.button-link { "Log out" } }
        } @else {
            a href="/login" { "Log in" }
            @if req.extension::<SignUpPage>().is_some() {
                " · " a href="/signup" { "Sign up" }
            }
        }
    })
}

// Set when sign-up is open (`Accounts::sign_up`): the nav offers it.
#[derive(Clone, Copy)]
pub(super) struct SignUpPage;

// What the sign-up form posts. Missing fields are empty, refused by the
// rules rather than axum.
#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct NewAccount {
    username: String,
    password: String,
}

// GET /signup: the form; the signed in go home.
pub async fn signup_form<St: Store>(
    content: SiteContent,
    Extension(Home(home)): Extension<Home>,
    current: Option<SignedIn<St::Account>>,
) -> Response {
    if current.is_some() {
        return Redirect::to(home).into_response();
    }
    Html(page("Sign up", &signup_page("", None), &content)).into_response()
}

// POST /signup: made and signed in, then home; else the form again, the
// refused field marked (busy: a message for the form, no field marked).
// The signed in go home, as from the form: a form left open while they
// signed in elsewhere mustn't make a second account and switch to it.
pub(super) async fn signup<St: Store>(
    content: SiteContent,
    Extension(Home(home)): Extension<Home>,
    current: Option<SignedIn<St::Account>>,
    sign_up: SignUp<St>,
    Form(new): Form<NewAccount>,
) -> Response {
    if current.is_some() {
        return Redirect::to(home).into_response();
    }
    let name = new.username.trim();
    let refused = |status, field, message| {
        let problem = crate::form::Refusal { field, message };
        let body = signup_page(name, Some(problem));
        (status, Html(page("Sign up", &body, &content))).into_response()
    };
    match sign_up.create(name, &new.password).await {
        Ok(SignedUp::Made(_)) => Redirect::to(home).into_response(),
        Ok(SignedUp::Refused { field, message }) => {
            refused(StatusCode::UNPROCESSABLE_ENTITY, field.id(), message)
        }
        Err(backend::Error::Busy) => refused(
            StatusCode::SERVICE_UNAVAILABLE,
            "signup",
            "Busy: try again in a moment.",
        ),
        Err(err) => failed(&content, &err),
    }
}

// The sign-up form, the refused field marked and focused (else the name;
// a refusal of the form, `signup`, marks neither). The password is never
// echoed back.
fn signup_page(name: &str, problem: Option<crate::form::Refusal>) -> Markup {
    use crate::form::Marks;
    let name_marks = Marks::of(problem, Field::Name.id());
    let password_marks = Marks::of(problem, Field::Password.id());
    html! {
        h1 { "Sign up" }
        form method="post" action="/signup" {
            @if let Some(problem) = problem { (problem.error()) }
            label for="username" { "Name" }
            input id="username" name="username" value=(name) required
                autocomplete="username" autofocus[!password_marks.focus]
                aria-invalid=[name_marks.invalid] aria-describedby=[name_marks.described];
            label for="password" { "Password" }
            input id="password" name="password" type="password" required
                autocomplete="new-password" autofocus[password_marks.focus]
                aria-invalid=[password_marks.invalid]
                aria-describedby=[password_marks.described];
            button { "Sign up" }
        }
        p { "Have an account? " a href="/login" { "Log in" } "." }
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Then {
    next: String,
}

// GET /login (`?next=` where to go after). Signed in already: straight on.
pub async fn login_form<St: Store>(
    content: SiteContent,
    Extension(Home(home)): Extension<Home>,
    auth: AuthSession<St>,
    Query(then): Query<Then>,
) -> Response {
    if auth.user().await.is_some() {
        return Redirect::to(after_login(&then.next, home)).into_response();
    }
    let body = login_page("", &then.next, None);
    Html(page("Log in", &body, &content)).into_response()
}

// POST /login, then on to `next` (else home). A new session id every time,
// so a session planted before can't become this one.
pub async fn login<St: Store>(
    content: SiteContent,
    Extension(Home(home)): Extension<Home>,
    auth: AuthSession<St>,
    session: Session,
    Form(creds): Form<Credentials>,
) -> Response {
    let username = creds.username.trim().to_owned();
    let next = after_login(&creds.next, home).to_owned();
    let signed = match auth.authenticate(creds.clone()).await {
        Ok(Some(signed)) => signed,
        // One message for an unknown name or a wrong password, so the form
        // doesn't confirm which names exist.
        Ok(None) => {
            let body = login_page(&username, &creds.next, Some("Wrong name or password."));
            let page = page("Log in", &body, &content);
            return (StatusCode::UNPROCESSABLE_ENTITY, Html(page)).into_response();
        }
        // Too many logins being checked at once: try again shortly.
        Err(axum_login::Error::Backend(backend::Error::Busy)) => {
            let body = login_page(&username, &creds.next, Some("Busy: try again in a moment."));
            let page = page("Log in", &body, &content);
            return (StatusCode::SERVICE_UNAVAILABLE, Html(page)).into_response();
        }
        Err(err) => return failed(&content, &err),
    };
    match sign_in(&auth, &session, &signed).await {
        Ok(()) => Redirect::to(&next).into_response(),
        Err(err) => failed(&content, &err),
    }
}

// Always a new id, though axum-login gives one itself from signed out: it
// doesn't over another's login, nor over a session whose account has gone
// (no user, but its data kept).
async fn sign_in<St: Store>(
    auth: &AuthSession<St>,
    session: &Session,
    signed: &Signed<St::Account>,
) -> Result<(), String> {
    session.cycle_id().await.map_err(|err| err.to_string())?;
    auth.login(signed).await.map_err(|err| err.to_string())
}

// POST /logout, then home.
pub async fn logout<St: Store>(content: SiteContent, auth: AuthSession<St>) -> Response {
    match auth.logout().await {
        Ok(_) => Redirect::to("/").into_response(),
        Err(err) => failed(&content, &err),
    }
}

// The login form. `problem` marks both fields, one message for an unknown
// name or a wrong password.
fn login_page(username: &str, next: &str, problem: Option<&str>) -> Markup {
    let invalid = problem.map(|_| "true");
    let described = problem.map(|_| crate::form::error_id("login"));
    html! {
        h1 { "Log in" }
        form method="post" action="/login" {
            @if let Some(problem) = problem {
                (crate::form::error("login", problem))
            }
            input type="hidden" name="next" value=(next);
            label for="username" { "Name" }
            input id="username" name="username" value=(username) required
                autocomplete="username" autofocus[problem.is_none()]
                aria-invalid=[invalid] aria-describedby=[described.as_deref()];
            label for="password" { "Password" }
            input id="password" name="password" type="password" required
                autocomplete="current-password" autofocus[problem.is_some()]
                aria-invalid=[invalid] aria-describedby=[described.as_deref()];
            button { "Log in" }
        }
    }
}

/// For a site's own sign-up route (who may sign up is the site's call):
/// checks the name and password, stores the account, and signs it in.
///
/// ```ignore
/// async fn sign_up(sign_up: SignUp<Pool>, Form(form): Form<NewAccount>) -> Response {
///     match sign_up.create(&form.name, &form.password).await {
///         Ok(SignedUp::Made(user)) => Redirect::to("/book").into_response(),
///         Ok(SignedUp::Refused { field, message }) => /* the form, marked */,
///         Err(err) => /* a 500 */,
///     }
/// }
/// ```
pub struct SignUp<St: Store> {
    auth: AuthSession<St>,
    session: Session,
}

/// What [`SignUp::create`] did.
pub enum SignedUp<A> {
    /// Made and signed in.
    Made(A),
    /// Not made: which field, and why (a sentence for the form).
    Refused { field: Field, message: &'static str },
}

/// A sign-up form's field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    Name,
    Password,
}

impl Field {
    /// Its input's id, as Sherwood's forms name it (`"username"`,
    /// `"password"`), for a [`Refusal`](crate::form::Refusal).
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Name => "username",
            Self::Password => "password",
        }
    }
}

impl<St: Store> SignUp<St> {
    /// # Errors
    /// [`Error::Busy`](super::Error::Busy) when too many passwords are being
    /// hashed at once (say "try again"), else the store or sessions failing.
    pub async fn create(
        &self,
        name: &str,
        password: &str,
    ) -> Result<SignedUp<St::Account>, backend::Error> {
        let name = name.trim();
        let refused = |field, message| Ok(SignedUp::Refused { field, message });
        if let Err(message) = check_name(name) {
            return refused(Field::Name, message);
        }
        if let Err(message) = check_password(password) {
            return refused(Field::Password, message);
        }
        let hash = backend::hash(password).await?;
        let store = &self.auth.backend().store;
        let inserted = store.insert(name, &hash).await;
        let account = match inserted.map_err(|err| backend::Error::Store(err.to_string()))? {
            Inserted::Made(account) => account,
            Inserted::Taken => return refused(Field::Name, "That name is taken."),
        };
        let signed = Signed::new(account.clone());
        sign_in(&self.auth, &self.session, &signed)
            .await
            .map_err(backend::Error::Store)?;
        Ok(SignedUp::Made(account))
    }
}

impl<S: Send + Sync, St: Store> FromRequestParts<S> for SignUp<St> {
    type Rejection = StatusCode;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, StatusCode> {
        let auth = parts
            .extensions
            .get::<AuthSession<St>>()
            .cloned()
            .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
        let session = Session::from_request_parts(parts, state)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        Ok(Self { auth, session })
    }
}
