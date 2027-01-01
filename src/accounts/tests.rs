#![allow(clippy::panic_in_result_fn)]
// Accounts through a whole site: an in-memory `Store` (which keeps the
// contract) and session store, standing in for a site's database.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use axum::Router;
use axum::http::header::{COOKIE, LOCATION, SET_COOKIE};
use axum::http::{HeaderValue, StatusCode};
use axum::response::IntoResponse;
use axum::routing;
use include_dir::{Dir, include_dir};
use tokio::sync::Mutex;
use tower::ServiceExt as _;
use tower_sessions::session::{Id, Record};
use tower_sessions::session_store::{self, SessionStore};
use tower_sessions::{ExpiredDeletion, MemoryStore};

use super::{Account, Accounts, Inserted, SignUp, SignedIn, SignedUp, Store, cli, signed_in};
use crate::Site;
use crate::testing::{
    BoxError, accounts_contract, body_string, get, get_builder, htmx, post, post_builder, sign_in,
};

static FIXTURES: Dir = include_dir!("$CARGO_MANIFEST_DIR/fixtures-accounts");

const PASSWORD: &str = "correct horse";
// Hashed once: argon2 is slow by design.
static HASH: LazyLock<String> = LazyLock::new(|| password_auth::generate_hash(PASSWORD));

#[derive(Clone, Debug)]
struct User {
    id: i64,
    name: String,
    hash: String,
}

impl Account for User {
    fn id(&self) -> i64 {
        self.id
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn password_hash(&self) -> &str {
        &self.hash
    }
}

// Accounts, and linked keys: (id, account, fingerprint).
#[derive(Clone, Default)]
struct Users(Arc<Mutex<Vec<User>>>, Arc<Mutex<Vec<(i64, i64, String)>>>);

impl Users {
    // Links `key` to `account`: its id.
    async fn link(&self, account: i64, key: &crate::SshKey) -> Result<i64, BoxError> {
        match super::KeyStore::link_key(self, account, key).await? {
            Inserted::Made(key) => Ok(key.id),
            Inserted::Taken => Err("taken".into()),
        }
    }
}

impl super::KeyStore for Users {
    async fn by_fingerprint(&self, fingerprint: &str) -> Result<Option<User>, Self::Error> {
        let account = self
            .1
            .lock()
            .await
            .iter()
            .find(|k| k.2 == fingerprint)
            .map(|k| k.1);
        match account {
            Some(id) => self.by_id(id).await,
            None => Ok(None),
        }
    }

    async fn link_key(
        &self,
        account: i64,
        key: &crate::SshKey,
    ) -> Result<Inserted<super::Key>, Self::Error> {
        let mut keys = self.1.lock().await;
        if keys.iter().any(|k| k.2 == key.fingerprint()) {
            return Ok(Inserted::Taken);
        }
        let id = keys
            .iter()
            .map(|k| k.0)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        keys.push((id, account, key.fingerprint().to_owned()));
        drop(keys);
        Ok(Inserted::Made(super::Key::new(id, key.fingerprint())))
    }

    async fn keys(&self, account: i64) -> Result<Vec<super::Key>, Self::Error> {
        let keys = self.1.lock().await;
        Ok(keys
            .iter()
            .filter(|k| k.1 == account)
            .map(|k| super::Key::new(k.0, k.2.clone()))
            .collect())
    }

    async fn unlink_key(&self, account: i64, key: i64) -> Result<bool, Self::Error> {
        let mut keys = self.1.lock().await;
        let before = keys.len();
        keys.retain(|k| !(k.0 == key && k.1 == account));
        Ok(keys.len() < before)
    }
}

impl Store for Users {
    type Account = User;
    type Error = std::convert::Infallible;

    async fn by_id(&self, id: i64) -> Result<Option<User>, Self::Error> {
        Ok(self.0.lock().await.iter().find(|u| u.id == id).cloned())
    }

    async fn by_name(&self, name: &str) -> Result<Option<User>, Self::Error> {
        let users = self.0.lock().await;
        Ok(users
            .iter()
            .find(|u| u.name.eq_ignore_ascii_case(name))
            .cloned())
    }

    async fn insert(&self, name: &str, hash: &str) -> Result<Inserted<User>, Self::Error> {
        let mut users = self.0.lock().await;
        if users.iter().any(|u| u.name.eq_ignore_ascii_case(name)) {
            return Ok(Inserted::Taken);
        }
        let id = i64::try_from(users.len())
            .unwrap_or(i64::MAX)
            .saturating_add(1);
        let user = User {
            id,
            name: name.to_owned(),
            hash: hash.to_owned(),
        };
        users.push(user.clone());
        drop(users);
        Ok(Inserted::Made(user))
    }

    async fn set_password_hash(&self, name: &str, hash: &str) -> Result<bool, Self::Error> {
        let mut users = self.0.lock().await;
        let user = users.iter_mut().find(|u| u.name.eq_ignore_ascii_case(name));
        let found = user.map(|u| hash.clone_into(&mut u.hash)).is_some();
        drop(users);
        Ok(found)
    }
}

// Memory sessions that can be taken down, as a database can.
#[derive(Clone, Debug, Default)]
struct Sessions {
    store: MemoryStore,
    down: Arc<AtomicBool>,
    // Every record saved, to look into.
    saved: Arc<Mutex<Vec<Record>>>,
}

impl Sessions {
    fn check(&self) -> session_store::Result<()> {
        if self.down.load(Ordering::SeqCst) {
            return Err(session_store::Error::Backend("down".to_owned()));
        }
        Ok(())
    }
}

#[async_trait]
impl SessionStore for Sessions {
    async fn create(&self, record: &mut Record) -> session_store::Result<()> {
        self.check()?;
        self.store.create(record).await?;
        self.saved.lock().await.push(record.clone());
        Ok(())
    }
    async fn save(&self, record: &Record) -> session_store::Result<()> {
        self.check()?;
        self.saved.lock().await.push(record.clone());
        self.store.save(record).await
    }
    async fn load(&self, id: &Id) -> session_store::Result<Option<Record>> {
        self.check()?;
        self.store.load(id).await
    }
    async fn delete(&self, id: &Id) -> session_store::Result<()> {
        self.check()?;
        self.store.delete(id).await
    }
}

#[async_trait]
impl ExpiredDeletion for Sessions {
    async fn delete_expired(&self) -> session_store::Result<()> {
        Ok(())
    }
}

// A site with accounts: `/mine` for the signed in (its account's name),
// `/hello` for anyone (a name if signed in), `/sign-up` open, `/broken` a
// bare 500; and ada.
async fn site() -> Result<(Router, Users, Sessions), BoxError> {
    let users = Users::default();
    users.insert("ada", &HASH).await?;
    let sessions = Sessions::default();
    let site =
        Site::new(&FIXTURES)
            .accounts(Accounts::new(users.clone(), sessions.clone()).home("/mine"))
            .route(
                "/mine",
                signed_in(
                    routing::get(|SignedIn(user): SignedIn<User>| async move { user.name }).post(
                        |SignedIn(user): SignedIn<User>| async move {
                            format!("posted by {}", user.name)
                        },
                    ),
                ),
            )
            .route(
                "/hello",
                routing::get(|user: Option<SignedIn<User>>| async move {
                    user.map_or_else(
                        || "hello".to_owned(),
                        |SignedIn(user)| format!("hello {}", user.name),
                    )
                }),
            )
            .route(
                "/broken",
                routing::get(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
            )
            .route(
                "/sign-up",
                axum::routing::post(
                    |sign_up: SignUp<Users>,
                     axum::Form(form): axum::Form<Vec<(String, String)>>| async move {
                        let field = |name: &str| {
                            form.iter()
                                .find(|(k, _)| k == name)
                                .map_or("", |(_, v)| v.as_str())
                                .to_owned()
                        };
                        match sign_up.create(&field("name"), &field("password")).await {
                            Ok(SignedUp::Made(user)) => {
                                format!("made {}", user.name).into_response()
                            }
                            Ok(SignedUp::Refused { field, message }) => (
                                StatusCode::UNPROCESSABLE_ENTITY,
                                format!("{field:?}: {message}"),
                            )
                                .into_response(),
                            Err(err) => {
                                (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response()
                            }
                        }
                    },
                ),
            );
    let app = site.router(&site.load()?);
    Ok((app, users, sessions))
}

fn location(res: &axum::response::Response) -> Option<&str> {
    res.headers().get(LOCATION).and_then(|v| v.to_str().ok())
}

fn with(
    cookie: &HeaderValue,
    builder: axum::http::request::Builder,
) -> axum::http::request::Builder {
    builder.header(COOKIE, cookie)
}

async fn mine(app: &Router, cookie: &HeaderValue) -> Result<StatusCode, BoxError> {
    let req = with(cookie, get_builder("/mine")).body(axum::body::Body::empty())?;
    Ok(app.clone().oneshot(req).await?.status())
}

// Signed out, a signed-in route's page goes to the login and comes back
// after; a post goes back to the page it came from, if it's this site's;
// htmx is sent there as a whole-page visit. Public routes stay public.
#[tokio::test]
async fn signed_out_pages_go_to_the_login() -> Result<(), BoxError> {
    let (app, _, _) = site().await?;
    let res = app.clone().oneshot(get("/mine?x=1")?).await?;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(location(&res), Some("/login?next=%2Fmine%3Fx%3D1"));
    for (from, to) in [
        (
            Some("https://site.test/hello?x=1"),
            "/login?next=%2Fhello%3Fx%3D1",
        ),
        (Some("https://evil.example/hello"), "/login"),
        (None, "/login"),
    ] {
        let mut req = htmx(post("/mine", "")?);
        req.headers_mut()
            .insert("host", HeaderValue::from_static("site.test"));
        if let Some(from) = from {
            req.headers_mut()
                .insert("hx-current-url", HeaderValue::from_str(from)?);
        }
        let res = app.clone().oneshot(req).await?;
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        let redirect = res
            .headers()
            .get("hx-redirect")
            .and_then(|v| v.to_str().ok());
        assert_eq!(redirect, Some(to), "{from:?}");
    }
    let page = body_string(app.clone().oneshot(get("/hello")?).await?).await?;
    assert_eq!(page, "hello");
    let page = body_string(app.oneshot(get("/")?).await?).await?;
    assert!(page.contains("Log in"), "the nav's account line: {page}");
    Ok(())
}

// A login says only "wrong name or password", for an unknown name too, and
// goes on to `next` if it's a path here, else home; then the account is the
// handler's, and the nav says who.
#[tokio::test]
async fn logging_in_says_little_and_goes_on() -> Result<(), BoxError> {
    let (app, _, _) = site().await?;
    for form in [
        "username=ada&password=wrong+horse",
        "username=nobody&password=correct+horse",
    ] {
        let res = app.clone().oneshot(post("/login", form)?).await?;
        assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let page = body_string(res).await?;
        assert!(page.contains("Wrong name or password."), "{page}");
        assert!(page.contains(r#"aria-describedby="login-error""#), "{page}");
    }
    for (next, to) in [
        ("%2Fhello%3Fx%3D1", "/hello?x=1"),
        ("%2F%09%2Fevil.example", "/mine"),
    ] {
        let form = format!("username=ADA&password=correct+horse&next={next}");
        let res = app.clone().oneshot(post("/login", &form)?).await?;
        assert_eq!(res.status(), StatusCode::SEE_OTHER);
        assert_eq!(location(&res), Some(to));
    }
    let cookie = sign_in(&app, "ada", PASSWORD).await?;
    let req = with(&cookie, get_builder("/mine")).body(axum::body::Body::empty())?;
    assert_eq!(body_string(app.clone().oneshot(req).await?).await?, "ada");
    let req = with(&cookie, get_builder("/hello")).body(axum::body::Body::empty())?;
    assert_eq!(
        body_string(app.clone().oneshot(req).await?).await?,
        "hello ada"
    );
    let req = with(&cookie, get_builder("/")).body(axum::body::Body::empty())?;
    let page = body_string(app.clone().oneshot(req).await?).await?;
    assert!(page.contains("Signed in as <strong>ada</strong>"), "{page}");
    // Signed in, the login page goes straight on.
    let req = with(&cookie, get_builder("/login?next=%2Fhello")).body(axum::body::Body::empty())?;
    assert_eq!(location(&app.oneshot(req).await?), Some("/hello"));
    Ok(())
}

// The cookie is the browser's tightest, and every login a new session.
#[tokio::test]
async fn the_session_cookie_is_tight_and_new_at_each_login() -> Result<(), BoxError> {
    let (app, _, _) = site().await?;
    let res = app
        .clone()
        .oneshot(post("/login", "username=ada&password=correct+horse")?)
        .await?;
    let cookie = res
        .headers()
        .get(SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    for part in [
        "__Host-id=",
        "HttpOnly",
        "SameSite=Lax",
        "Secure",
        "Path=/",
        "Max-Age=",
    ] {
        assert!(cookie.contains(part), "{part} in {cookie}");
    }
    let first = sign_in(&app, "ada", PASSWORD).await?;
    let again = {
        let form = "username=ada&password=correct+horse";
        let req = with(&first, post_builder("/login")).body(axum::body::Body::from(form))?;
        let res = app.clone().oneshot(req).await?;
        let set = res
            .headers()
            .get(SET_COOKIE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        HeaderValue::from_str(set.split(';').next().unwrap_or_default())?
    };
    assert_ne!(first, again, "a login over a login gets a new session");
    assert_eq!(
        mine(&app, &first).await?,
        StatusCode::SEE_OTHER,
        "the old one's gone"
    );
    assert_eq!(mine(&app, &again).await?, StatusCode::OK);
    Ok(())
}

// Logging out ends the session; a password change ends them all.
#[tokio::test]
async fn logging_out_or_a_new_password_ends_sessions() -> Result<(), BoxError> {
    let (app, users, _) = site().await?;
    let cookie = sign_in(&app, "ada", PASSWORD).await?;
    let req = with(&cookie, post_builder("/logout")).body(axum::body::Body::empty())?;
    assert_eq!(location(&app.clone().oneshot(req).await?), Some("/"));
    assert_eq!(mine(&app, &cookie).await?, StatusCode::SEE_OTHER);

    let cookie = sign_in(&app, "ada", PASSWORD).await?;
    assert_eq!(mine(&app, &cookie).await?, StatusCode::OK);
    assert_eq!(
        cli::run(&users, "set-password", "ada", "battery staple").await,
        Ok("Changed ada's password (their sessions end).".to_owned())
    );
    assert_eq!(mine(&app, &cookie).await?, StatusCode::SEE_OTHER);
    sign_in(&app, "ada", "battery staple").await?;
    Ok(())
}

// A request still running when its session is deleted (a logout) doesn't
// write it back: saving only updates a session that's there.
#[tokio::test]
async fn a_deleted_session_stays_deleted() -> Result<(), BoxError> {
    let store = super::sessions::UpdateOnly::new(MemoryStore::default());
    let mut record = Record {
        id: Id::default(),
        data: std::collections::HashMap::default(),
        expiry_date: tower_sessions::cookie::time::OffsetDateTime::now_utc()
            + tower_sessions::cookie::time::Duration::days(1),
    };
    store.create(&mut record).await?;
    store.delete(&record.id).await?;
    store.save(&record).await?;
    assert!(store.load(&record.id).await?.is_none());
    Ok(())
}

// With the sessions' database down, pages say so rather than an empty 500;
// htmx gets it as the whole page.
#[tokio::test]
async fn an_outage_says_so() -> Result<(), BoxError> {
    let (app, _, sessions) = site().await?;
    let cookie = sign_in(&app, "ada", PASSWORD).await?;
    sessions.down.store(true, Ordering::SeqCst);
    let req = with(&cookie, get_builder("/hello")).body(axum::body::Body::empty())?;
    let res = app.clone().oneshot(req).await?;
    assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(body_string(res).await?.contains("can't reach its database"));
    let req = htmx(with(&cookie, get_builder("/hello")).body(axum::body::Body::empty())?);
    let res = app.oneshot(req).await?;
    assert_eq!(
        res.headers()
            .get("hx-retarget")
            .and_then(|v| v.to_str().ok()),
        Some("body")
    );
    Ok(())
}

// Only the session layer's own empty 500 is the outage: a site's is its
// own, left alone.
#[tokio::test]
async fn a_sites_own_failure_isnt_an_outage() -> Result<(), BoxError> {
    let (app, _, _) = site().await?;
    let res = app.oneshot(get("/broken")?).await?;
    assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body_string(res).await?, "");
    Ok(())
}

// A site's own frame sees who's signed in.
#[tokio::test]
async fn a_sites_own_frame_sees_the_account() -> Result<(), BoxError> {
    let users = Users::default();
    users.insert("ada", &HASH).await?;
    let site = Site::new(&FIXTURES)
        .accounts(Accounts::new(users, Sessions::default()))
        .frame(|req: crate::FrameRequest| async move {
            let who = req.extension::<Option<SignedIn<User>>>()?;
            let name = who.map_or_else(|| "nobody".to_owned(), |SignedIn(user)| user.name);
            Some(maud::html! { "custom: " (name) })
        });
    let app = site.router(&site.load()?);
    let page = body_string(app.clone().oneshot(get("/")?).await?).await?;
    assert!(page.contains("custom: nobody"), "{page}");
    let cookie = sign_in(&app, "ada", PASSWORD).await?;
    let req = with(&cookie, get_builder("/")).body(axum::body::Body::empty())?;
    let page = body_string(app.oneshot(req).await?).await?;
    assert!(
        page.contains("custom: ada") && !page.contains("Log out"),
        "{page}"
    );
    Ok(())
}

// An unknown name's login is checked like a known one's (against a dummy
// hash, so it takes as long): with every check taken, it waits its turn and
// is told Busy, not refused at once.
#[tokio::test(start_paused = true)]
async fn an_unknown_name_is_checked_too_and_busy_says_so() -> Result<(), BoxError> {
    let (app, _, _) = site().await?;
    let held = super::backend::CHECKS.acquire_many(4).await?;
    let res = app
        .oneshot(post("/login", "username=nobody&password=correct+horse")?)
        .await?;
    drop(held);
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(body_string(res).await?.contains("Busy"));
    Ok(())
}

// A session holds a digest of the password hash, never the hash.
#[tokio::test]
async fn sessions_hold_a_digest_not_the_hash() -> Result<(), BoxError> {
    let (app, _, sessions) = site().await?;
    sign_in(&app, "ada", PASSWORD).await?;
    // The hash's first bytes ("$argon2id$"), as a session's JSON holds bytes.
    let start = HASH
        .bytes()
        .take(10)
        .map(|b| b.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let saved = sessions.saved.lock().await;
    let data: Vec<String> = saved
        .iter()
        .flat_map(|r| r.data.values())
        .map(ToString::to_string)
        .collect();
    drop(saved);
    assert!(data.iter().any(|d| d.contains("auth_hash")), "{data:?}");
    assert!(
        !data
            .iter()
            .any(|d| d.contains(&start) || d.contains("$argon2")),
        "{data:?}"
    );
    Ok(())
}

// Logins are limited to 5 a minute per client.
#[tokio::test]
async fn logins_are_rate_limited() -> Result<(), BoxError> {
    let (app, _, _) = site().await?;
    let client = std::net::SocketAddr::from(([8, 8, 8, 8], 1234));
    let app = app.layer(axum::extract::connect_info::MockConnectInfo(client));
    let mut statuses = Vec::new();
    for _ in 0..6 {
        let res = app
            .clone()
            .oneshot(post("/login", "username=ada&password=wrong+horse")?)
            .await?;
        statuses.push(res.status());
    }
    assert_eq!(
        statuses.last(),
        Some(&StatusCode::TOO_MANY_REQUESTS),
        "{statuses:?}"
    );
    Ok(())
}

// The commands make and change accounts, keeping the rules; and a site's
// own sign-up makes one and signs it in.
#[tokio::test]
async fn accounts_are_made_by_command_or_sign_up() -> Result<(), BoxError> {
    let (app, users, _) = site().await?;
    assert_eq!(
        cli::run(&users, "add-user", "cyd", PASSWORD).await,
        Ok("Added cyd.".to_owned())
    );
    sign_in(&app, "cyd", PASSWORD).await?;
    for (command, name, password, said) in [
        ("add-user", "ADA", PASSWORD, "ADA is taken."),
        (
            "add-user",
            "c d",
            PASSWORD,
            "Use letters, digits, - or _ in the name.",
        ),
        (
            "add-user",
            "eve",
            "short",
            "Use 8 to 1024 characters for the password.",
        ),
        ("set-password", "nobody", PASSWORD, "There's no nobody."),
        ("rm-user", "ada", PASSWORD, cli::USAGE),
    ] {
        assert_eq!(
            cli::run(&users, command, name, password).await,
            Err(said.to_owned())
        );
    }

    let res = app
        .clone()
        .oneshot(post("/sign-up", "name=Ada&password=correct+horse")?)
        .await?;
    assert_eq!(body_string(res).await?, "Name: That name is taken.");
    let res = app
        .clone()
        .oneshot(post("/sign-up", "name=eve&password=short")?)
        .await?;
    assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        body_string(res).await?,
        "Password: Use 8 to 1024 characters for the password."
    );
    let res = app
        .clone()
        .oneshot(post("/sign-up", "name=+eve+&password=correct+horse")?)
        .await?;
    let set = res
        .headers()
        .get(SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let cookie = HeaderValue::from_str(set.split(';').next().unwrap_or_default())?;
    assert_eq!(body_string(res).await?, "made eve");
    assert_eq!(mine(&app, &cookie).await?, StatusCode::OK, "signed in");
    Ok(())
}

// The test store keeps the contract `accounts_contract` checks; and one
// that minds case doesn't.
#[tokio::test]
async fn stores_are_checked_against_the_contract() -> Result<(), BoxError> {
    #[derive(Clone, Default)]
    struct MindsCase(Users);
    impl Store for MindsCase {
        type Account = User;
        type Error = std::convert::Infallible;
        async fn by_id(&self, id: i64) -> Result<Option<User>, Self::Error> {
            self.0.by_id(id).await
        }
        async fn by_name(&self, name: &str) -> Result<Option<User>, Self::Error> {
            let users = self.0.0.lock().await;
            Ok(users.iter().find(|u| u.name == name).cloned())
        }
        async fn insert(&self, name: &str, hash: &str) -> Result<Inserted<User>, Self::Error> {
            self.0.insert(name, hash).await
        }
        async fn set_password_hash(&self, name: &str, hash: &str) -> Result<bool, Self::Error> {
            self.0.set_password_hash(name, hash).await
        }
    }
    accounts_contract(&Users::default()).await?;

    let err = accounts_contract(&MindsCase::default())
        .await
        .err()
        .map(|e| e.to_string());
    assert_eq!(
        err.as_deref(),
        Some("by_name: a name in another case wasn't found")
    );
    Ok(())
}

// A fresh public key, as a client proves it holds one.
fn public_key() -> Result<russh::keys::PublicKey, BoxError> {
    let private =
        russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519)?;
    Ok(private.public_key().clone())
}

// With `ssh_keys`, a linked key is its account over SSH: its name, and the
// site's own model for screens; an unlinked one is no one.
#[tokio::test]
async fn a_linked_key_is_its_account_over_ssh() -> Result<(), BoxError> {
    let users = Users::default();
    users.insert("ada", &HASH).await?;
    let ada = public_key()?;
    users.link(1, &crate::SshKey::from_public(&ada)?).await?;
    let site = Site::new(&FIXTURES)
        .accounts(Accounts::new(users.clone(), Sessions::default()))
        .ssh_keys(users);
    let lookup = site.identity.clone().ok_or("no lookup")?;
    let found = crate::identity::identify(&lookup, (), &ada)
        .await
        .ok_or("ada not found")?;
    assert_eq!(found.name, "ada");
    let ctx = crate::ScreenContext {
        state: (),
        content: site.load()?,
        user: Some(found.name),
        account: found.account,
    };
    assert_eq!(ctx.account::<User>().map(|user| user.id), Some(1));
    assert!(
        ctx.account::<String>().is_none(),
        "another type finds no one"
    );
    assert!(
        crate::identity::identify(&lookup, (), &public_key()?)
            .await
            .is_none()
    );
    Ok(())
}

// The keys page lists an account's own keys, and removes only its own;
// the nav links it.
#[tokio::test]
async fn the_keys_page_is_an_accounts_own() -> Result<(), BoxError> {
    let users = Users::default();
    users.insert("ada", &HASH).await?;
    users.insert("bob", &HASH).await?;
    let hers = crate::SshKey::from_public(&public_key()?)?;
    let his = crate::SshKey::from_public(&public_key()?)?;
    let her_key = users.link(1, &hers).await?;
    users.link(2, &his).await?;
    let site = Site::new(&FIXTURES)
        .accounts(Accounts::new(users.clone(), Sessions::default()))
        .ssh_keys(users.clone());
    let app = site.router(&site.load()?);
    let res = app.clone().oneshot(get("/keys")?).await?;
    assert_eq!(location(&res), Some("/login?next=%2Fkeys"), "signed out");

    let bob = sign_in(&app, "bob", PASSWORD).await?;
    let page = |cookie: HeaderValue| {
        let app = app.clone();
        async move {
            let req = with(&cookie, get_builder("/keys")).body(axum::body::Body::empty())?;
            body_string(app.oneshot(req).await?).await
        }
    };
    let his_page = page(bob.clone()).await?;
    assert!(his_page.contains(his.fingerprint()) && !his_page.contains(hers.fingerprint()));
    assert!(
        his_page.contains(r#"href="/keys""#),
        "the nav links it: {his_page}"
    );
    let remove = format!("/keys/{her_key}/delete");
    let req = with(&bob, post_builder(&remove)).body(axum::body::Body::empty())?;
    assert_eq!(
        app.clone().oneshot(req).await?.status(),
        StatusCode::NOT_FOUND
    );

    let ada = sign_in(&app, "ada", PASSWORD).await?;
    assert!(
        page(ada.clone()).await?.contains(hers.fingerprint()),
        "hers kept"
    );
    let req = with(&ada, post_builder(&remove)).body(axum::body::Body::empty())?;
    assert_eq!(location(&app.clone().oneshot(req).await?), Some("/keys"));
    assert!(page(ada).await?.contains("No keys linked yet."));
    Ok(())
}

// The test store keeps the keys contract; one removing any account's key
// doesn't.
#[tokio::test]
async fn key_stores_are_checked_against_the_contract() -> Result<(), BoxError> {
    #[derive(Clone, Default)]
    struct AnyKey(Users);
    impl Store for AnyKey {
        type Account = User;
        type Error = std::convert::Infallible;
        async fn by_id(&self, id: i64) -> Result<Option<User>, Self::Error> {
            self.0.by_id(id).await
        }
        async fn by_name(&self, name: &str) -> Result<Option<User>, Self::Error> {
            self.0.by_name(name).await
        }
        async fn insert(&self, name: &str, hash: &str) -> Result<Inserted<User>, Self::Error> {
            self.0.insert(name, hash).await
        }
        async fn set_password_hash(&self, name: &str, hash: &str) -> Result<bool, Self::Error> {
            self.0.set_password_hash(name, hash).await
        }
    }
    impl super::KeyStore for AnyKey {
        async fn by_fingerprint(&self, fingerprint: &str) -> Result<Option<User>, Self::Error> {
            self.0.by_fingerprint(fingerprint).await
        }
        async fn link_key(
            &self,
            account: i64,
            key: &crate::SshKey,
        ) -> Result<Inserted<super::Key>, Self::Error> {
            self.0.link_key(account, key).await
        }
        async fn keys(&self, account: i64) -> Result<Vec<super::Key>, Self::Error> {
            self.0.keys(account).await
        }
        // Whoever's it is.
        async fn unlink_key(&self, _: i64, key: i64) -> Result<bool, Self::Error> {
            let mut keys = self.0.1.lock().await;
            let before = keys.len();
            keys.retain(|k| k.0 != key);
            Ok(keys.len() < before)
        }
    }

    crate::testing::keys_contract(&Users::default()).await?;
    let err = crate::testing::keys_contract(&AnyKey::default())
        .await
        .err()
        .map(|e| e.to_string());
    assert_eq!(
        err.as_deref(),
        Some("unlink_key: an account removed another's key")
    );
    Ok(())
}

// `ssh_keys` needs accounts, and is the SSH identity: `load` refuses it
// without accounts, or with `ssh_identity` too, either way round.
#[test]
fn ssh_keys_fits_with_accounts_and_alone() {
    let named = |(): (), _: crate::SshKey| async { Ok::<_, String>(None) };
    let err = |site: Site| site.load().err().map(|e| e.to_string()).unwrap_or_default();
    let users = Users::default;
    let accounts = || Accounts::new(users(), Sessions::default());
    assert!(err(Site::new(&FIXTURES).ssh_keys(users())).contains("ssh_keys needs accounts"));
    for site in [
        Site::new(&FIXTURES)
            .accounts(accounts())
            .ssh_keys(users())
            .ssh_identity(named),
        Site::new(&FIXTURES)
            .ssh_identity(named)
            .accounts(accounts())
            .ssh_keys(users()),
    ] {
        assert!(err(site).contains("ssh_keys and ssh_identity are both set"));
    }
    assert_eq!(
        err(Site::new(&FIXTURES).accounts(accounts()).ssh_keys(users())),
        ""
    );
    let other = Site::new(&FIXTURES)
        .accounts(accounts())
        .ssh_keys(Other::default());
    assert!(err(other).contains("another Account type"));
}

// A store of another account type (the same accounts, as `Visitor`s), for
// `ssh_keys` given another store than `accounts`.
#[derive(Clone, Debug)]
struct Visitor(User);

impl Account for Visitor {
    fn id(&self) -> i64 {
        self.0.id
    }
    fn name(&self) -> &str {
        &self.0.name
    }
    fn password_hash(&self) -> &str {
        &self.0.hash
    }
}

#[derive(Clone, Default)]
struct Other(Users);

impl Store for Other {
    type Account = Visitor;
    type Error = std::convert::Infallible;
    async fn by_id(&self, id: i64) -> Result<Option<Visitor>, Self::Error> {
        Ok(self.0.by_id(id).await?.map(Visitor))
    }
    async fn by_name(&self, name: &str) -> Result<Option<Visitor>, Self::Error> {
        Ok(self.0.by_name(name).await?.map(Visitor))
    }
    async fn insert(&self, name: &str, hash: &str) -> Result<Inserted<Visitor>, Self::Error> {
        Ok(match self.0.insert(name, hash).await? {
            Inserted::Made(user) => Inserted::Made(Visitor(user)),
            Inserted::Taken => Inserted::Taken,
        })
    }
    async fn set_password_hash(&self, name: &str, hash: &str) -> Result<bool, Self::Error> {
        self.0.set_password_hash(name, hash).await
    }
}

impl super::KeyStore for Other {
    async fn by_fingerprint(&self, fingerprint: &str) -> Result<Option<Visitor>, Self::Error> {
        Ok(self.0.by_fingerprint(fingerprint).await?.map(Visitor))
    }
    async fn link_key(
        &self,
        account: i64,
        key: &crate::SshKey,
    ) -> Result<Inserted<super::Key>, Self::Error> {
        self.0.link_key(account, key).await
    }
    async fn keys(&self, account: i64) -> Result<Vec<super::Key>, Self::Error> {
        self.0.keys(account).await
    }
    async fn unlink_key(&self, account: i64, key: i64) -> Result<bool, Self::Error> {
        self.0.unlink_key(account, key).await
    }
}

// Without `ssh_keys`, the nav doesn't link a keys page; with it, a key's
// added date shows if the site keeps one.
#[tokio::test]
async fn the_nav_links_keys_only_with_a_keys_page() -> Result<(), BoxError> {
    let (app, _, _) = site().await?;
    let cookie = sign_in(&app, "ada", PASSWORD).await?;
    let req = with(&cookie, get_builder("/")).body(axum::body::Body::empty())?;
    let page = body_string(app.oneshot(req).await?).await?;
    assert!(
        page.contains("Log out") && !page.contains(r#"href="/keys""#),
        "{page}"
    );

    let body = super::keys::body(&[super::Key::new(3, "SHA256:abc").added("30 Dec")], None);
    assert!(
        body.into_string()
            .contains("SHA256:abc</code>, added 30 Dec")
    );
    Ok(())
}

// The keys page gives a code; entered over SSH with a key, it links that
// key to the page's account and signs it in, once; a key linked elsewhere
// is refused.
#[tokio::test]
async fn a_code_from_the_keys_page_links_a_key_over_ssh() -> Result<(), BoxError> {
    use crate::identity::Linked;
    let users = Users::default();
    users.insert("ada", &HASH).await?;
    users.insert("bob", &HASH).await?;
    let site = Site::new(&FIXTURES)
        .accounts(Accounts::new(users.clone(), Sessions::default()))
        .ssh_keys(users.clone());
    let link = site.link.clone().ok_or("no link")?;
    let app = site.router(&site.load()?);
    let res = app.clone().oneshot(post("/keys/code", "")?).await?;
    assert_eq!(location(&res), Some("/login"), "signed out");

    let code_for = |name: &'static str| {
        let app = app.clone();
        async move {
            let cookie = sign_in(&app, name, PASSWORD).await?;
            let req = with(&cookie, post_builder("/keys/code")).body(axum::body::Body::empty())?;
            let page = body_string(app.oneshot(req).await?).await?;
            let code = page
                .split("<strong><code>")
                .nth(1)
                .and_then(|rest| rest.split("</code>").next())
                .ok_or_else(|| format!("no code on the page: {page}"))?;
            assert!(page.contains("keep it to yourself"), "{page}");
            Ok::<_, BoxError>(code.to_owned())
        }
    };
    let code = code_for("ada").await?;
    let key = crate::SshKey::from_public(&public_key()?)?;
    let linked = link((), code.clone(), key.clone()).await?;
    let Linked::Signed(found) = linked else {
        return Err("the code didn't link".into());
    };
    assert_eq!(found.name, "ada");
    let account = found
        .account
        .as_ref()
        .and_then(|a| a.downcast_ref::<User>());
    assert_eq!(
        account.map(|user| user.id),
        Some(1),
        "as the site's own model"
    );
    assert_eq!(
        super::KeyStore::by_fingerprint(&users, key.fingerprint())
            .await?
            .map(|u| u.id),
        Some(1)
    );
    assert!(
        matches!(link((), code, key.clone()).await?, Linked::WrongCode),
        "used up"
    );
    // bob's code, with ada's key: taken.
    let code = code_for("bob").await?;
    assert!(matches!(link((), code, key).await?, Linked::Taken));
    Ok(())
}

// A test's screen context is an SSH visitor's: the account as the site's
// own model and its name, or no one.
#[test]
fn a_test_screen_context_is_a_visitors() -> Result<(), BoxError> {
    let content = Site::new(&FIXTURES).load()?;
    let ada = User {
        id: 1,
        name: "ada".to_owned(),
        hash: String::new(),
    };
    let ctx = crate::testing::screen_context((), content.clone(), Some(ada));
    assert_eq!(ctx.account::<User>().map(|user| user.id), Some(1));
    assert_eq!(ctx.user.as_deref(), Some("ada"));
    let anonymous = crate::testing::screen_context((), content, None::<User>);
    assert!(anonymous.account::<User>().is_none() && anonymous.user.is_none());
    Ok(())
}

// A test runs a site's registered screen and actions by path and key, as
// a visitor would: the right function for the key, a signed-in action only
// for the signed in, and no action on a key that has none.
#[tokio::test]
async fn a_test_runs_a_sites_screens_and_actions() -> Result<(), BoxError> {
    use crate::{Action, Outcome};
    let site = Site::new(&FIXTURES)
        .route("/book", routing::get(|| async { "the book" }))
        .screen("/book", |ctx: crate::ScreenContext| async move {
            Ok::<_, String>(ratatui::text::Text::from(ctx.user.unwrap_or_default()))
        })
        .action(
            "/book",
            Action::new('s', "sign", "Message").signed_in(),
            |_, input: String| async move {
                Ok::<_, String>(if input == "hi" {
                    Outcome::Done
                } else {
                    Outcome::Rejected("not hi".into())
                })
            },
        )
        .action(
            "/book",
            Action::new('x', "fail", "Anything"),
            |_, _| async { Err::<Outcome, _>("broken") },
        )
        .ssh_identity(|(): (), _: crate::SshKey| async { Ok::<_, String>(None) });
    let content = site.load()?;
    let ada = User {
        id: 1,
        name: "ada".to_owned(),
        hash: String::new(),
    };
    let signed = || crate::testing::screen_context((), content.clone(), Some(ada.clone()));
    let anonymous = || crate::testing::screen_context((), content.clone(), None::<User>);

    let text = crate::testing::screen(&site, "/book", signed()).await?;
    assert_eq!(text.to_string(), "ada");
    assert!(
        crate::testing::screen(&site, "/nowhere", signed())
            .await
            .is_err()
    );
    assert!(matches!(
        crate::testing::act(&site, "/book", 's', signed(), "hi").await?,
        Outcome::Done
    ));
    assert!(matches!(
        crate::testing::act(&site, "/book", 's', signed(), "no").await?,
        Outcome::Rejected(_)
    ));
    let err = crate::testing::act(&site, "/book", 's', anonymous(), "hi")
        .await
        .err();
    assert!(err.is_some_and(|e| e.to_string().contains("for the signed in")));
    assert!(
        crate::testing::act(&site, "/book", 'z', signed(), "")
            .await
            .is_err(),
        "no action on z"
    );
    // A failure is a refusal to try again, as a visitor sees it.
    let failed = crate::testing::act(&site, "/book", 'x', anonymous(), "").await?;
    assert!(matches!(failed, Outcome::Rejected(message) if message.contains("Try again")));
    Ok(())
}

// The helpers run `load`'s checks: a site that wouldn't start (an action on
// a reserved key) fails the test, not just at serve.
#[tokio::test]
async fn a_test_of_a_site_that_wont_start_fails() -> Result<(), BoxError> {
    use crate::{Action, Outcome};
    let site = Site::new(&FIXTURES)
        .route("/book", routing::get(|| async { "the book" }))
        .screen("/book", |_: crate::ScreenContext| async {
            Ok::<_, String>(ratatui::text::Text::from("book"))
        })
        .action(
            "/book",
            Action::new('q', "quit?", "Anything"),
            |_, _| async { Ok::<_, String>(Outcome::Done) },
        );
    let content = Site::new(&FIXTURES).load()?;
    let ctx = || crate::testing::screen_context((), content.clone(), None::<User>);
    assert!(
        crate::testing::act(&site, "/book", 'q', ctx(), "")
            .await
            .is_err()
    );
    assert!(crate::testing::screen(&site, "/book", ctx()).await.is_err());
    Ok(())
}

// A site with open sign-up (`Accounts::sign_up`), home at `/mine`.
async fn open_site() -> Result<(Router, Users), BoxError> {
    let users = Users::default();
    users.insert("ada", &HASH).await?;
    let site = Site::new(&FIXTURES)
        .accounts(
            Accounts::new(users.clone(), Sessions::default())
                .home("/mine")
                .sign_up(),
        )
        .route(
            "/mine",
            signed_in(routing::get(|SignedIn(user): SignedIn<User>| async move {
                user.name
            })),
        );
    Ok((site.router(&site.load()?), users))
}

// Open sign-up: offered in the nav signed out (not when closed); the form;
// a new account made, signed in and sent home; a refusal at its field,
// the password never echoed; the signed in sent home from the form.
#[tokio::test]
async fn open_sign_up_makes_an_account_and_signs_it_in() -> Result<(), BoxError> {
    let (closed, _, _) = site().await?;
    let page = body_string(closed.clone().oneshot(get("/")?).await?).await?;
    assert!(!page.contains("/signup"), "{page}");
    let res = closed.oneshot(get("/signup")?).await?;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    let (app, users) = open_site().await?;
    let page = body_string(app.clone().oneshot(get("/")?).await?).await?;
    assert!(
        page.contains(r#"<a href="/login">Log in</a> · <a href="/signup">Sign up</a>"#),
        "{page}"
    );
    let form = body_string(app.clone().oneshot(get("/signup")?).await?).await?;
    assert!(
        form.contains(r#"<form method="post" action="/signup">"#),
        "{form}"
    );

    let res = app
        .clone()
        .oneshot(post("/signup", "username=bea&password=short")?)
        .await?;
    assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let page = body_string(res).await?;
    assert!(
        page.contains(r#"<div id="password-error" role="alert">"#),
        "{page}"
    );
    assert!(page.contains(r#"autocomplete="new-password" autofocus aria-invalid="true" aria-describedby="password-error""#), "{page}");
    assert!(
        page.contains(r#"value="bea""#) && !page.contains("short"),
        "{page}"
    );
    let res = app
        .clone()
        .oneshot(post("/signup", "username=ADA&password=correct+horse")?)
        .await?;
    assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let page = body_string(res).await?;
    assert!(
        page.contains(r#"<div id="username-error" role="alert">That name is taken.</div>"#),
        "{page}"
    );

    let res = app
        .clone()
        .oneshot(post("/signup", "username=bea&password=correct+horse")?)
        .await?;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(location(&res), Some("/mine"));
    let cookie = res
        .headers()
        .get(SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .ok_or("no cookie")?;
    let cookie = HeaderValue::from_str(cookie)?;
    assert_eq!(mine(&app, &cookie).await?, StatusCode::OK, "signed in");
    assert!(users.by_name("bea").await?.is_some());
    // Signed in: no "Sign up"; the form and a post both go home, no
    // second account made.
    let home = with(&cookie, get_builder("/")).body(axum::body::Body::empty())?;
    let page = body_string(app.clone().oneshot(home).await?).await?;
    assert!(!page.contains("/signup"), "{page}");
    let res = app
        .clone()
        .oneshot(with(&cookie, get_builder("/signup")).body(axum::body::Body::empty())?)
        .await?;
    assert_eq!(location(&res), Some("/mine"));
    let again = with(&cookie, post_builder("/signup")).body(axum::body::Body::from(
        "username=cat&password=correct+horse",
    ))?;
    let res = app.oneshot(again).await?;
    assert_eq!(location(&res), Some("/mine"));
    assert!(users.by_name("cat").await?.is_none(), "no second account");
    Ok(())
}

// Sign-ups are limited to 5 a minute per client, as logins are.
#[tokio::test]
async fn sign_ups_are_rate_limited() -> Result<(), BoxError> {
    let (app, _) = open_site().await?;
    let client = std::net::SocketAddr::from(([8, 8, 8, 8], 1234));
    let app = app.layer(axum::extract::connect_info::MockConnectInfo(client));
    let mut last = StatusCode::OK;
    for _ in 0..6 {
        last = app
            .clone()
            .oneshot(post("/signup", "username=x&password=short")?)
            .await?
            .status();
    }
    assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);
    Ok(())
}

// Busy (every check taken): a 503 and the form, its message the form's,
// no field marked invalid.
#[tokio::test(start_paused = true)]
async fn a_busy_sign_up_says_so() -> Result<(), BoxError> {
    let (app, _) = open_site().await?;
    let held = super::backend::CHECKS.acquire_many(4).await?;
    let res = app
        .oneshot(post("/signup", "username=bea&password=correct+horse")?)
        .await?;
    drop(held);
    assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
    let page = body_string(res).await?;
    assert!(
        page.contains(r#"<div id="signup-error" role="alert">Busy: try again in a moment.</div>"#),
        "{page}"
    );
    assert!(!page.contains("aria-invalid"), "{page}");
    Ok(())
}

// `Site::accounts` registers `add-user NAME` and `set-password NAME` over
// the site's store: the password from the command's secret (stdin here),
// its rules kept; a name needed.
#[tokio::test]
async fn the_account_commands_are_registered() -> Result<(), BoxError> {
    let users = Users::default();
    let site = Site::new(&FIXTURES).accounts(Accounts::new(users.clone(), Sessions::default()));
    let command = |name, args: &'static [&'static str], stdin| {
        let site = &site;
        async move { crate::testing::command(site, name, args, stdin).await }
    };
    assert_eq!(
        command("add-user", &["cyd"], "correct horse\n").await,
        Ok("Added cyd.".to_owned())
    );
    assert!(users.by_name("cyd").await?.is_some());
    assert_eq!(
        command("add-user", &["eve"], "short").await,
        Err("Use 8 to 1024 characters for the password.".to_owned())
    );
    assert_eq!(
        command("set-password", &["cyd"], "battery staple").await,
        Ok("Changed cyd's password (their sessions end).".to_owned())
    );
    // The name checked before the password is asked for (empty stdin here
    // would otherwise fail reading it), and exactly one.
    for args in [&[][..], &["a", "b"][..], &["--help"][..], &["-h"][..]] {
        let usage = crate::testing::command(&site, "add-user", args, "").await;
        assert!(
            matches!(&usage, Err(why) if why.starts_with("usage: add-user NAME")),
            "{args:?}: {usage:?}"
        );
    }
    Ok(())
}

// `add-user` refuses a bad name before the password is asked for (empty
// stdin here would otherwise fail reading it).
#[tokio::test]
async fn add_user_checks_the_name_first() -> Result<(), BoxError> {
    let site = Site::new(&FIXTURES).accounts(Accounts::new(Users::default(), Sessions::default()));
    let said = crate::testing::command(&site, "add-user", &["c d"], "").await;
    assert_eq!(
        said,
        Err("Use letters, digits, - or _ in the name.".to_owned())
    );
    Ok(())
}
