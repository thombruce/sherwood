//! Sherwood: a website from a Markdown content tree plus server-side routes,
//! served as HTML over HTTP and as a terminal UI over SSH.
//!
//! A site embeds its `content/` directory and hands it to a [`Site`], adding
//! any dynamic routes of its own:
//!
//! ```ignore
//! static CONTENT: Dir = include_dir!("$CARGO_MANIFEST_DIR/content");
//!
//! Site::new(&CONTENT)
//!     .route("/count", get(count::show))
//!     .layout(project::LAYOUT)
//!     .serve()
//!     .await
//! ```
//!
//! The site's name (the `<title>` suffix) is the `site` key in the root
//! `index.md` frontmatter. The engine serves the drizzle-css stylesheet at
//! `/style.css`, and a site's own files ([`Site::assets`]) under `/assets/`.

use std::convert::Infallible;
use std::fmt;
use std::io::IsTerminal;
use std::io::Write as _;
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::Arc;

use axum::Router;
use axum::extract::Request;
use axum::http::HeaderName;
use axum::response::IntoResponse;
use axum::routing::{MethodRouter, Route};
use include_dir::Dir;
use layouts::Layouts;
use tokio::signal;
use tower::{Layer, Service};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::LevelFilter;

#[cfg(feature = "accounts")]
pub mod accounts;
mod assets;
mod client_ip;
mod command;
pub mod content;
mod cross_origin;
pub mod form;
mod frame;
mod htmx;
mod identity;
mod input;
pub mod layouts;
pub mod markdown;
#[cfg(feature = "sqlx")]
mod migrations;
mod rate_limit;
mod routes;
mod screen;
mod ssh;
#[cfg(feature = "testing")]
pub mod testing;
mod view;

pub use client_ip::ClientIp;
pub use command::CommandContext;
pub use content::Content;
pub use frame::FrameRequest;
pub use htmx::{Htmx, Retarget};
pub use identity::SshKey;
pub use layouts::{DocLayout, IndexLayout};
pub use routes::SiteContent;
pub use screen::{Action, Outcome, ScreenContext};
pub use view::{message, page};

/// Building blocks for a site's own SSH layout (`Site::ssh_layout`).
pub mod tui {
    pub use crate::input::{Key, LineInput};
    pub use crate::ssh::{PageView, SshLayout, Step};
}
// Layouts build terminal text from ratatui types; re-exported so a site uses
// the engine's exact (pinned) version.
pub use ratatui;

/// What can go wrong loading, serving or exporting a site.
#[non_exhaustive]
pub enum Error {
    /// Malformed content: bad frontmatter or names, route clashes, unknown
    /// layout names, a path registered twice.
    Content(String),
    /// [`Site::export`] on a site with registered routes, which need a server.
    Unexportable(Vec<&'static str>),
    /// Binding a listener, serving, or writing exported files. The I/O error
    /// is the [`source`](std::error::Error::source).
    Io(std::io::Error),
    /// An environment variable [`Site::serve`] reads is set but invalid.
    Config(String),
    /// A command ([`Site::command`]) failed, unknown, or given badly: why,
    /// as the command said it.
    Command(String),
    /// The site's migrations (`Site::migrations`, with the `sqlx` feature)
    /// failed, before serving or a command: why.
    Migration(String),
}

// A failed command prints as what it said, as a `main` returning the error
// shows its `Debug`; the rest as derived.
impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Command(msg) | Self::Migration(msg) => f.write_str(msg),
            Self::Content(msg) => f.debug_tuple("Content").field(msg).finish(),
            Self::Unexportable(paths) => f.debug_tuple("Unexportable").field(paths).finish(),
            Self::Io(err) => f.debug_tuple("Io").field(err).finish(),
            Self::Config(msg) => f.debug_tuple("Config").field(msg).finish(),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Content(msg) | Self::Config(msg) | Self::Command(msg) | Self::Migration(msg) => {
                f.write_str(msg)
            }
            Self::Unexportable(paths) => {
                write!(f, "can't export registered routes: {}", paths.join(", "))
            }
            Self::Io(_) => f.write_str("I/O error"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Content(_)
            | Self::Unexportable(_)
            | Self::Config(_)
            | Self::Command(_)
            | Self::Migration(_) => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

// Every environment variable the engine reads, parsed once at startup
// (thombruce/thombruce.com#10). `$RUST_LOG` is read by the log filter. A site
// reads its own (`DATABASE_URL`, …) in `main` and captures them in routes.
struct Config {
    // $PORT, default 3000. Render (and most PaaS) inject it.
    http_port: u16,
    // $SSH_PORT, default 2222: a high port, since privileged ports need root;
    // the host maps :22 to it.
    ssh_port: u16,
    // $SSH_HOST_KEY, an OpenSSH-format private key; unset means ephemeral.
    ssh_host_key: Option<String>,
    // $TRUSTED_PROXY_HEADER, e.g. `Fly-Client-IP`: the header holding the
    // client's address when every request arrives through a proxy. Unset
    // means none is trusted, since on a server reachable directly anyone
    // could forge it.
    trusted_proxy_header: Option<HeaderName>,
    // $RATE_LIMIT: HTTP requests a minute per client (default 600, a burst of
    // as many); `off` or 0 disables it.
    rate_limit: Option<NonZeroU32>,
}

impl Config {
    fn from_env() -> Result<Self, Error> {
        let trusted_proxy_header =
            parse_trusted_proxy_header(std::env::var("TRUSTED_PROXY_HEADER").ok())?;
        let rate_limit = parse_rate_limit(std::env::var("RATE_LIMIT").ok().as_deref())?;
        Ok(Self {
            http_port: env_port("PORT", 3000),
            ssh_port: env_port("SSH_PORT", 2222),
            ssh_host_key: std::env::var("SSH_HOST_KEY").ok(),
            trusted_proxy_header,
            rate_limit,
        })
    }
}

// A site: its content tree, and the routes and layouts it registers in code.
pub struct Site<S = ()> {
    content: &'static Dir<'static>,
    // The site's own state (`with_state`), shared by its routes, screens,
    // actions and SSH lookup.
    state: S,
    routes: Vec<(&'static str, MethodRouter<S>)>,
    nav: Vec<(&'static str, &'static str, Option<i32>)>,
    // Per-route limits from `rate_limit`; None for a quota of 0 (refused at
    // load).
    route_limits: Vec<(&'static str, Option<rate_limit::Limiter>)>,
    // Routes exempt from cross-origin protection, from `allow_cross_origin`.
    cross_origin_allowed: Vec<&'static str>,
    // Terminal versions of registered routes, from `screen`.
    screens: Vec<(&'static str, screen::ScreenFn<S>)>,
    // What visitors can do from screens, from `action`.
    actions: Vec<(&'static str, Action, screen::ActionFn<S>)>,
    // What the binary can be run to do instead of serving, from `command`.
    commands: Vec<command::Command<S>>,
    // The site's migrations, from `migrations`: run before serving and
    // before commands.
    #[cfg(feature = "sqlx")]
    migrate: Option<migrations::MigrateFn>,
    // Who holds an SSH key, from `ssh_identity`.
    identity: Option<identity::IdentityFn<S>>,
    // Linking a key over SSH by a code from the web, from `ssh_keys`.
    link: Option<identity::LinkFn<S>>,
    // The per-request part of every page's nav, from `frame`.
    frame: Option<frame::FrameFn<S>>,
    // A site's own SSH layout, from `ssh_layout`.
    ssh_layout: Option<ssh::LayoutFn<S>>,
    layers: Vec<routes::Wrap>,
    layouts: Layouts,
    // The site's own static files and stylesheet, from `assets`/`stylesheet`.
    assets: Option<&'static Dir<'static>>,
    stylesheet: Option<&'static str>,
    // Whether pages load htmx, from `htmx`.
    htmx: bool,
    // Set by `serve` from `$TRUSTED_PROXY_HEADER` and `$RATE_LIMIT`.
    trusted_proxy_header: Option<HeaderName>,
    rate_limiter: Option<rate_limit::Limiter>,
    // Expired sessions' hourly sweep, from `accounts`, started by `serve`.
    #[cfg(feature = "accounts")]
    sweep: Option<accounts::Sweep>,
    // What `load` checks fit together: which SSH lookups were set, and the
    // account types `accounts` and `ssh_keys` were given.
    identity_from: Option<IdentityFrom>,
    #[cfg(feature = "accounts")]
    accounts_type: Option<std::any::TypeId>,
    #[cfg(feature = "accounts")]
    keys_type: Option<std::any::TypeId>,
}

// Which of `ssh_identity` (names) and `ssh_keys` set the SSH lookup.
#[derive(Clone, Copy, PartialEq, Eq)]
enum IdentityFrom {
    Names,
    // Set by `ssh_keys`, an `accounts` feature.
    #[cfg_attr(not(feature = "accounts"), allow(dead_code))]
    Keys,
    Both,
}

impl IdentityFrom {
    // After `current`, `this` is set too.
    fn and(current: Option<Self>, this: Self) -> Self {
        match current {
            Some(current) if current != this => Self::Both,
            _ => this,
        }
    }
}

impl Site {
    // A site with no state of its own.
    #[must_use]
    pub fn new(content: &'static Dir<'static>) -> Self {
        Self::with_state(content, ())
    }
}

impl<S: Clone + Send + Sync + 'static> Site<S> {
    /// A site with its own state (a database pool, config, clients): the
    /// router's state, so handlers take `State<S>` (or a `FromRef` part of
    /// it), and screens, actions and the SSH lookup get it too. Cloned per
    /// request, so keep it cheap to clone: pools and `Arc`s.
    #[must_use]
    pub fn with_state(content: &'static Dir<'static>, state: S) -> Self {
        Self {
            content,
            state,
            routes: Vec::new(),
            nav: Vec::new(),
            route_limits: Vec::new(),
            cross_origin_allowed: Vec::new(),
            screens: Vec::new(),
            actions: Vec::new(),
            commands: Vec::new(),
            #[cfg(feature = "sqlx")]
            migrate: None,
            identity: None,
            link: None,
            frame: None,
            ssh_layout: None,
            layers: Vec::new(),
            layouts: Layouts::default(),
            assets: None,
            stylesheet: None,
            htmx: false,
            trusted_proxy_header: None,
            rate_limiter: None,
            #[cfg(feature = "accounts")]
            sweep: None,
            identity_from: None,
            #[cfg(feature = "accounts")]
            accounts_type: None,
            #[cfg(feature = "accounts")]
            keys_type: None,
        }
    }

    /// Register a dynamic route: ordinary axum handlers, which take
    /// `State<S>` for the site's state and `SiteContent` to render a page.
    /// Registered routes win: content at the same path is skipped with a
    /// warning.
    #[must_use]
    pub fn route(mut self, path: &'static str, route: MethodRouter<S>) -> Self {
        self.routes.push((path, route));
        self
    }

    /// Add a registered route to the nav under `label`, in the order the
    /// site calls `nav`, after content's `nav`/`order` entries. Over SSH it
    /// gets a key only if the route has a `screen`; `path` must be
    /// registered with `route`, or `load` fails.
    #[must_use]
    pub fn nav(mut self, path: &'static str, label: &'static str) -> Self {
        self.nav.push((path, label, None));
        self
    }

    /// As [`nav`](Self::nav), placed by `order` among content's entries and
    /// other `nav_at` ones (all before `nav`'s): for an entry before or
    /// between content's.
    #[must_use]
    pub fn nav_at(mut self, path: &'static str, label: &'static str, order: i32) -> Self {
        self.nav.push((path, label, Some(order)));
        self
    }

    /// Give a registered route a terminal version, so it opens over SSH: its
    /// nav entry (`nav`) gets a key, and the screen shows the text `screen`
    /// returns, loaded when opened and reloaded with `r`. `screen` may capture
    /// the site's state via `ctx.state`. On an error (or after 10s) the
    /// session logs it and shows a message instead. `path` must be registered
    /// with `route` and given one screen, or `load` fails.
    #[must_use]
    pub fn screen<F, Fut, E>(mut self, path: &'static str, screen: F) -> Self
    where
        F: Fn(ScreenContext<S>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<ratatui::text::Text<'static>, E>> + Send + 'static,
        E: fmt::Display,
    {
        self.screens.push((path, screen::boxed(screen)));
        self
    }

    /// Let visitors act from a route's terminal screen: `action`'s key, shown
    /// in the screen's footer, opens a one-line prompt, and Enter sends the
    /// typed text to `act` with the screen's context (including the visitor,
    /// if recognised). `Outcome::Done` closes the prompt and reloads the
    /// screen; `Outcome::Rejected` shows its message and keeps the text. An
    /// error or a 10s timeout is logged and the visitor asked to try again.
    /// Input reaching `act` is one line of at most 1000 characters, with no
    /// control characters. `path` must have a `screen`, and the key must be
    /// free there (not q, r, h, b or space, nor another action's), or `load`
    /// fails. Over SSH only: the web keeps its own forms.
    #[must_use]
    pub fn action<F, Fut, E>(mut self, path: &'static str, action: Action, act: F) -> Self
    where
        F: Fn(ScreenContext<S>, String) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<Outcome, E>> + Send + 'static,
        E: fmt::Display,
    {
        self.actions.push((path, action, screen::boxed_action(act)));
        self
    }

    /// Something the site's binary can be run to do instead of serving:
    /// `mysite NAME ARGS…` runs `command` and stops, printing what it
    /// returns (or, failing, returning its error from [`serve`](Self::serve),
    /// so `main` exits with it). `usage` is what follows the name (`NAME`,
    /// or `""`), `summary` a line on what it does; `mysite help` lists them.
    /// The function gets a [`CommandContext`]: the site's state, the words
    /// after the name, and `secret` to read a password. A name registered
    /// twice, or `help`, fails `load`.
    ///
    /// With accounts, `add-user NAME` and `set-password NAME` are already
    /// registered.
    #[must_use]
    pub fn command<F, Fut, E>(
        mut self,
        name: &'static str,
        usage: &'static str,
        summary: &'static str,
        command: F,
    ) -> Self
    where
        F: Fn(CommandContext<S>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<String, E>> + Send + 'static,
        E: fmt::Display,
    {
        self.commands.push(command::Command {
            name,
            usage,
            summary,
            run: command::boxed(command),
        });
        self
    }

    /// The site's sqlx migrations, on its pool: run before serving and
    /// before the site's commands (so `add-user` on a fresh database finds
    /// its tables; not `help` or an unknown name), and as the `migrate`
    /// command (a deploy's release step, with a networked database, so a bad
    /// migration stops it before traffic moves). `migrator` is
    /// `sqlx::migrate!()`, which must run in the site's own crate (it embeds
    /// the site's `migrations/`). On Postgres, sqlx's advisory lock makes
    /// concurrent runs wait their turn; on `SQLite`, a concurrent run waits up
    /// to the pool's busy timeout, failing if a migration takes longer. Behind the `sqlx` feature, whose sqlx
    /// must be the site's breaking version.
    ///
    /// ```ignore
    /// Site::with_state(&CONTENT, pool.clone()).migrations(sqlx::migrate!(), pool)
    /// ```
    #[cfg(feature = "sqlx")]
    #[must_use]
    pub fn migrations<DB>(mut self, migrator: sqlx::migrate::Migrator, pool: sqlx::Pool<DB>) -> Self
    where
        DB: sqlx::Database,
        DB::Connection: sqlx::migrate::Migrate,
    {
        let migrate = migrations::boxed(migrator, pool);
        self.migrate = Some(std::sync::Arc::clone(&migrate));
        self.command("migrate", "", "bring the database up to date", move |_| {
            let migrate = std::sync::Arc::clone(&migrate);
            async move { migrate().await.map(|()| "Migrated.".to_owned()) }
        })
    }

    /// Recognise SSH visitors by their key: `identify` gets the key a visitor
    /// proved they hold and returns the name the site knows them by, or None.
    /// Screens see it as `ScreenContext::user`. Without this, SSH is anonymous
    /// as before; with it, clients offer their keys, an unlinked one is
    /// passed over, and a visitor with no linked key is still let in,
    /// anonymously. A failed or slow (2s) lookup is logged and treated as
    /// anonymous. Calling this again replaces the lookup.
    #[must_use]
    pub fn ssh_identity<F, Fut, E>(mut self, identify: F) -> Self
    where
        F: Fn(S, SshKey) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<Option<String>, E>> + Send + 'static,
        E: fmt::Display,
    {
        self.identity = Some(identity::boxed(identify));
        self.identity_from = Some(IdentityFrom::and(self.identity_from, IdentityFrom::Names));
        self
    }

    /// Add a per-request part to every page's nav, after the content's links:
    /// "Signed in as ada · Log out", say. `frame` gets a `FrameRequest` (the
    /// site's state, the path, and request extensions such as axum-login's
    /// `AuthSession`) and returns markup, or None for nothing. It runs for
    /// every page: content pages (spliced into their startup rendering), the
    /// 404, and handlers' `page()` (through `SiteContent`), and again each time
    /// `SiteContent` is extracted, so keep it cheap. Middleware extracting
    /// `SiteContent` sees only what layers outside it have set (a middleware
    /// outside the auth layer sees no visitor). A hook that panics, or waits
    /// over 2s, is logged and left out (blocking code can't be timed out: use
    /// async I/O). Not in static exports. Calling this again replaces the
    /// hook.
    #[must_use]
    pub fn frame<F, Fut>(mut self, frame: F) -> Self
    where
        F: Fn(FrameRequest<S>) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Option<maud::Markup>> + Send + 'static,
    {
        self.frame = Some(frame::boxed(frame));
        self
    }

    /// Replace the SSH frontend's layout: `layout` gets a `ScreenContext`
    /// (the site's state, its content, who's visiting) when a session's shell
    /// opens, and returns the site's `tui::SshLayout`, which draws the whole
    /// screen and gets every key. Build it from the `tui` components and
    /// `Content::terminal_text`. The default layout's screens and actions
    /// (`screen`, `action`) aren't shown by a site's own. Calling this again
    /// replaces the layout.
    #[must_use]
    pub fn ssh_layout<F, L>(mut self, layout: F) -> Self
    where
        F: Fn(ScreenContext<S>) -> L + Send + Sync + 'static,
        L: tui::SshLayout + 'static,
    {
        self.ssh_layout = Some(Arc::new(move |ctx| {
            let boxed: Box<dyn tui::SshLayout> = Box::new(layout(ctx));
            boxed
        }));
        self
    }

    /// Limit a registered route's form posts (and other unsafe methods) to
    /// `per_minute` a minute per client, sustained, after a burst of as many:
    /// tighter than the site-wide `$RATE_LIMIT`, for routes like a login form.
    /// Reads stay under the site-wide limit. Applies with `$RATE_LIMIT` off
    /// too, to public addresses only. `path` must be registered with `route`
    /// and `per_minute` at least 1, or `load` fails.
    #[must_use]
    pub fn rate_limit(mut self, path: &'static str, per_minute: u32) -> Self {
        let limiter = NonZeroU32::new(per_minute).map(rate_limit::limiter);
        self.route_limits.push((path, limiter));
        self
    }

    /// Let other origins' pages post to a registered route. Every registered
    /// route refuses a browser's cross-origin form post (and other unsafe
    /// methods) with a 403 by default, so a page elsewhere can't act with a
    /// visitor's cookies (CSRF). Opt out here for posts other sites send on
    /// purpose: an API called from other origins (with CORS), a sign-in
    /// provider's `form_post` callback, a payment return page. Requests that
    /// aren't from a browser (webhooks, curl) are never refused. Middleware
    /// (`layer`) answering a post before routing isn't covered. `path` must
    /// be registered with `route`, or `load` fails.
    #[must_use]
    pub fn allow_cross_origin(mut self, path: &'static str) -> Self {
        self.cross_origin_allowed.push(path);
        self
    }

    /// Apply a tower layer (sessions, auth, compression) to every
    /// HTTP route, content pages included. Later calls wrap earlier ones.
    /// HTTP only: SSH and `export` don't pass through it.
    #[must_use]
    pub fn layer<L>(mut self, layer: L) -> Self
    where
        L: Layer<Route> + Clone + Send + Sync + 'static,
        L::Service: Service<Request> + Clone + Send + Sync + 'static,
        <L::Service as Service<Request>>::Response: IntoResponse + 'static,
        <L::Service as Service<Request>>::Error: Into<Infallible> + 'static,
        <L::Service as Service<Request>>::Future: Send + 'static,
    {
        self.layers
            .push(Box::new(move |router| router.layer(layer.clone())));
        self
    }

    /// Register a doc layout; one named like a built-in replaces it.
    #[must_use]
    pub fn layout(mut self, layout: DocLayout) -> Self {
        self.layouts.add_doc(layout);
        self
    }

    /// Register a listing layout; one named like a built-in replaces it.
    #[must_use]
    pub fn index_layout(mut self, layout: IndexLayout) -> Self {
        self.layouts.add_index(layout);
        self
    }

    /// Serve the site's own static files (JS, CSS, images, fonts), embedded
    /// with `include_dir!`, under `/assets/`. Link them with
    /// [`Content::asset_href`], which fingerprints the URL so each version is
    /// cached for good. Content and registered routes can't also live under
    /// `/assets/` (`load` fails), and a catch-all route (`/{*rest}`) doesn't
    /// reach it: a missing asset is a bare 404.
    #[must_use]
    pub const fn assets(mut self, assets: &'static Dir<'static>) -> Self {
        self.assets = Some(assets);
        self
    }

    /// Link one of the site's assets as a stylesheet on every page, after
    /// Drizzle's, so it can override it. `path` must be in [`Site::assets`],
    /// or `load` fails.
    #[must_use]
    pub const fn stylesheet(mut self, path: &'static str) -> Self {
        self.stylesheet = Some(path);
        self
    }

    /// Load htmx on every page, with boost on: links and forms are fetched
    /// and the page's body swapped, with no server changes, so navigation
    /// and form posts don't reload the page. Plain forms keep working
    /// without JavaScript. The engine serves a vendored htmx (2.x) at
    /// `/htmx.js`, sends `Vary: HX-Request, HX-Boosted` on the site's pages
    /// and routes, and sets safe defaults: no history cache (Back reloads);
    /// error responses swapped like any other (a form re-rendered with its
    /// errors, a failed login, a 404: htmx ignores them by default, so a
    /// boosted click would do nothing); no injected `<style>`; downloads,
    /// `/assets/`, other origins and other tabs (`target`, a button's
    /// `formaction`/`formtarget`) left to the browser, as is a boosted link
    /// whose response isn't HTML; and focus moved to
    /// `<main>` after a boosted swap, unless something else (`autofocus`)
    /// has it.
    #[must_use]
    pub const fn htmx(mut self) -> Self {
        self.htmx = true;
        self
    }

    // `ssh_keys` needs `accounts` (its page is for the signed in), and is the
    // SSH identity itself: with `ssh_identity` too, one would silently
    // replace the other.
    #[cfg(feature = "accounts")]
    fn check_accounts(&self) -> Result<(), String> {
        if let Some(keys) = self.keys_type {
            match self.accounts_type {
                None => return Err("ssh_keys needs accounts: call Site::accounts too".to_owned()),
                // Its page takes the signed-in account as its store's type.
                Some(accounts) if accounts != keys => {
                    return Err(
                        "ssh_keys's store has another Account type than accounts' store".to_owned(),
                    );
                }
                Some(_) => {}
            }
        }
        if self.identity_from == Some(IdentityFrom::Both) {
            return Err(
                "ssh_keys and ssh_identity are both set: ssh_keys is the SSH identity".to_owned(),
            );
        }
        Ok(())
    }

    /// Discover all content. Content at a registered path is skipped (with a
    /// warning).
    ///
    /// # Errors
    /// Malformed content: bad frontmatter or names, route clashes, unknown
    /// layout names.
    pub fn load(&self) -> Result<Arc<Content>, Error> {
        self.check_route_limits().map_err(Error::Content)?;
        self.check_cross_origin().map_err(Error::Content)?;
        self.check_screens().map_err(Error::Content)?;
        self.check_actions().map_err(Error::Content)?;
        if let Some(why) = command::clash(&self.commands) {
            return Err(Error::Content(why));
        }
        #[cfg(feature = "accounts")]
        self.check_accounts().map_err(Error::Content)?;
        // A registered route there would panic in the router (a catch-all) or
        // silently shadow a file (a static path), so refuse it here.
        if self.assets.is_some()
            && let Some((path, _)) = self
                .routes
                .iter()
                .find(|(path, _)| path.starts_with(assets::PREFIX))
        {
            return Err(Error::Content(format!(
                "route {path} is under {}, where the site's assets are served",
                assets::PREFIX
            )));
        }
        let mut paths: Vec<&'static str> = self.routes.iter().map(|(path, _)| *path).collect();
        // The engine's own route, so content there is skipped and a site
        // route there fails as a duplicate.
        if self.htmx {
            paths.push(htmx::PATH);
        }
        let registry = routes::registry(&paths, &self.nav, &self.layouts);
        let mut content = content::load(self.content, registry).map_err(Error::Content)?;
        content.layouts = self.layouts.clone();
        content.htmx = self.htmx;
        content.assets =
            assets::Assets::load(self.assets, self.stylesheet).map_err(Error::Content)?;
        if self.assets.is_some()
            && let Some(path) = content
                .docs
                .iter()
                .map(|doc| &doc.path)
                .chain(content.listings.iter().map(|listing| &listing.path))
                .find(|path| path.starts_with(assets::PREFIX))
        {
            return Err(Error::Content(format!(
                "{path}: content can't live under {}, where the site's assets are served",
                assets::PREFIX
            )));
        }
        Ok(Arc::new(content))
    }

    // Each `screen` names a registered route, once.
    fn check_screens(&self) -> Result<(), String> {
        let mut seen = std::collections::HashSet::new();
        for (path, _) in &self.screens {
            if !self.routes.iter().any(|(route, _)| route == path) {
                return Err(format!("screen: {path} is not a registered route"));
            }
            if !seen.insert(*path) {
                return Err(format!("route {path} is given more than one screen"));
            }
            // Over SSH a screen is opened by its nav key, so without a nav
            // entry it can't be reached. Not an error: the entry may be added
            // later, or the screen kept for a future frontend.
            if !self.nav.iter().any(|(nav, _, _)| nav == path) {
                tracing::warn!("screen {path} has no nav entry (Site::nav), so SSH can't reach it");
            }
        }
        Ok(())
    }

    // Each `action` is on a route with a screen, with a key free there.
    fn check_actions(&self) -> Result<(), String> {
        let mut seen = std::collections::HashSet::new();
        for (path, action, _) in &self.actions {
            if !self.screens.iter().any(|(screen, _)| screen == path) {
                return Err(format!("action {}: {path} has no screen", action.label));
            }
            if matches!(action.key, 'q' | 'Q' | 'r' | 'h' | 'b' | ' ') || action.key.is_control() {
                return Err(format!(
                    "action {} on {path}: key {:?} is taken by the screen",
                    action.label, action.key
                ));
            }
            if !seen.insert((*path, action.key)) {
                return Err(format!(
                    "action {} on {path}: key {:?} is taken by another action",
                    action.label, action.key
                ));
            }
            // Signed-in only, but nobody can sign in: it could never show.
            if action.signed_in && self.identity.is_none() {
                return Err(format!(
                    "action {} on {path} is signed-in only, but the site has no ssh_identity or ssh_keys",
                    action.label
                ));
            }
        }
        Ok(())
    }

    // Each `rate_limit` names a registered route, once, with a nonzero quota.
    // Each `allow_cross_origin` names a registered route.
    fn check_cross_origin(&self) -> Result<(), String> {
        self.cross_origin_allowed
            .iter()
            .find(|path| !self.routes.iter().any(|(route, _)| route == *path))
            .map_or(Ok(()), |path| {
                Err(format!(
                    "allow_cross_origin: {path} is not a registered route"
                ))
            })
    }

    fn check_route_limits(&self) -> Result<(), String> {
        let mut seen = std::collections::HashSet::new();
        for (path, limiter) in &self.route_limits {
            if !self.routes.iter().any(|(route, _)| route == path) {
                return Err(format!("rate limit: {path} is not a registered route"));
            }
            if !seen.insert(*path) {
                return Err(format!("route {path} is given more than one rate limit"));
            }
            if limiter.is_none() {
                return Err(format!("rate limit for {path}: use at least 1 a minute"));
            }
        }
        Ok(())
    }

    /// The HTTP app for loaded content, as `serve` runs it but without a port
    /// (or the site-wide rate limit, which `serve` adds): for driving with
    /// `tower`'s `oneshot` in tests. See the guide's Testing page.
    pub fn router(&self, content: &Arc<Content>) -> Router {
        routes::app(self, content)
    }

    /// Load content, then serve HTTP on `$PORT` (default 3000) and SSH on
    /// `$SSH_PORT` (default 2222) until SIGTERM/Ctrl+C. Logs to stderr,
    /// filtered by `$RUST_LOG` (default `info`), unless the site installed
    /// its own `tracing` subscriber first.
    ///
    /// Run with arguments (`mysite add-user ada`), it runs that command
    /// ([`Site::command`]) instead and returns, printing what it said: no
    /// content loaded, no environment read, no logging set up.
    ///
    /// # Errors
    /// Malformed content (see [`Site::load`]), or the HTTP listener failing;
    /// with arguments, [`Error::Command`]: the command failed (as it said),
    /// is unknown, an argument isn't UTF-8, or its output couldn't be
    /// written (a closed pipe isn't a failure).
    ///
    /// [`Error::Migration`]: the site's migrations, run before serving or a
    /// command, failed.
    pub async fn serve(mut self) -> Result<(), Error> {
        // A command (`mysite migrate`) runs instead, and stops.
        // (Read whole first: `ArgsOs` isn't `Send`, nor then the future.
        // `args_os`: `args` panics on a word that isn't UTF-8.)
        let (program, args) = {
            let mut words = std::env::args_os();
            let program = words
                .next()
                .and_then(|path| {
                    std::path::Path::new(&path)
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                })
                .unwrap_or_default();
            let args: Option<Vec<String>> = words.map(|word| word.into_string().ok()).collect();
            (program, args)
        };
        let Some(args) = args else {
            return Err(Error::Command("arguments must be UTF-8".to_owned()));
        };
        // A command, after the site's migrations if it needs them (so it
        // finds its tables; not `help`, `migrate` or an unknown name).
        #[cfg(feature = "sqlx")]
        let before = self.migrate.as_ref();
        #[cfg(not(feature = "sqlx"))]
        let before = None;
        let input = command::Input::Stdin;
        if let Some(done) =
            command::run(&self.commands, &self.state, before, &program, &args, input).await
        {
            let said = done.map_err(|failed| match failed {
                command::Failure::Command(why) => Error::Command(why),
                command::Failure::Migration(why) => Error::Migration(why),
            })?;
            // A closed stdout (`mysite big | head -1`) is done, not a failure
            // (`println!` would panic on it).
            return match writeln!(std::io::stdout().lock(), "{said}") {
                Err(err) if err.kind() != std::io::ErrorKind::BrokenPipe => {
                    Err(Error::Command(format!("writing the output: {err}")))
                }
                _ => Ok(()),
            };
        }
        init_tracing();
        let config = Config::from_env()?;
        self.trusted_proxy_header = config.trusted_proxy_header;
        if let Some(per_minute) = config.rate_limit {
            let limiter = rate_limit::limiter(per_minute);
            tokio::spawn(rate_limit::sweep(limiter.clone()));
            self.rate_limiter = Some(limiter);
        }
        let content = self.load()?;
        // The site's migrations, after content and the environment check
        // out and before the ports open.
        #[cfg(feature = "sqlx")]
        if let Some(migrate) = &self.migrate {
            tracing::info!("migrating the database");
            migrate().await.map_err(Error::Migration)?;
        }
        for limiter in self.route_limits.iter().filter_map(|(_, l)| l.clone()) {
            tokio::spawn(rate_limit::sweep(limiter));
        }
        #[cfg(feature = "accounts")]
        if let Some(sweep) = &self.sweep {
            sweep();
        }
        let app = self.router(&content);

        let http_addr = SocketAddr::from(([0, 0, 0, 0], config.http_port));
        let ssh_addr = SocketAddr::from(([0, 0, 0, 0], config.ssh_port));

        // SSH frontend runs in the background; when the HTTP server returns on
        // shutdown, the process exits and this task is dropped.
        // ponytail: no graceful shutdown for SSH connections yet — add if abrupt
        // disconnects on redeploy become a problem.
        let screens = Arc::new(self.screens.clone());
        let identity = self.identity.clone();
        let link = self.link.clone();
        let actions = Arc::new(self.actions.clone());
        let state = self.state.clone();
        let layout = self.ssh_layout.clone();
        tokio::spawn(async move {
            let host_key = config.ssh_host_key.as_deref();
            let extras = ssh::Extras {
                state,
                screens,
                actions,
                identity,
                link,
                layout,
            };
            if let Err(err) = ssh::serve(ssh_addr, host_key, content, extras).await {
                tracing::error!("ssh server error: {err}");
            }
        });

        // run our app with hyper, listening on all interfaces (required in a container)
        let listener = tokio::net::TcpListener::bind(http_addr).await?;
        tracing::info!("http listening on {http_addr}");
        // With connection info, so `ClientIp` can fall back to the peer.
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(shutdown_signal())
        .await?;

        Ok(())
    }

    /// Load content, then write the site as static files under `dir`: each
    /// doc and listing as `<path>/index.html`, plus `style.css`, `htmx.js`
    /// (with [`Site::htmx`]), the site's assets under `assets/`, and
    /// `404.html`.
    /// Links are root-relative, so serve `dir` at a domain's root.
    ///
    /// # Errors
    /// Malformed content (see [`Site::load`]), a registered route (it needs a
    /// server, and a static copy would leave its nav link dead), or a failed
    /// write.
    pub fn export(&self, dir: &Path) -> Result<(), Error> {
        init_tracing();
        if !self.routes.is_empty() {
            let paths = self.routes.iter().map(|(path, _)| *path).collect();
            return Err(Error::Unexportable(paths));
        }
        let content = self.load()?;
        let pages = content
            .docs
            .iter()
            .map(|doc| (&doc.path, view::doc_page(doc, &content, view::Frame::None)))
            .chain(content.listings.iter().map(|listing| {
                let html = view::listing_page(listing, &content, view::Frame::None);
                (&listing.path, html)
            }));
        for (path, html) in pages {
            let page_dir = dir.join(path.trim_start_matches('/'));
            std::fs::create_dir_all(&page_dir)?;
            std::fs::write(page_dir.join("index.html"), html)?;
        }
        std::fs::write(dir.join("style.css"), drizzle_css::CSS_MIN)?;
        if self.htmx {
            std::fs::write(dir.join(htmx::PATH.trim_start_matches('/')), htmx::JS)?;
        }
        for (path, bytes) in content.assets.files() {
            let file = dir.join(assets::PREFIX.trim_start_matches('/')).join(path);
            if let Some(parent) = file.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(file, bytes)?;
        }
        std::fs::write(
            dir.join("404.html"),
            view::not_found(&content, view::Frame::None),
        )?;
        Ok(())
    }
}

// `$TRUSTED_PROXY_HEADER`: unset or empty trusts none. Fails on a value that
// isn't a header name: a security setting that's silently ignored is worse
// than a server that won't start.
fn parse_trusted_proxy_header(value: Option<String>) -> Result<Option<HeaderName>, Error> {
    value
        .filter(|name| !name.is_empty())
        .map(|name| {
            HeaderName::try_from(name.as_str()).map_err(|_| {
                Error::Config(format!(
                    "TRUSTED_PROXY_HEADER: {name:?} isn't a header name"
                ))
            })
        })
        .transpose()
}

// `$RATE_LIMIT`: unset is 600 a minute; `off` (any case) or 0 disables. Fails
// on anything else that isn't a whole number in range.
fn parse_rate_limit(value: Option<&str>) -> Result<Option<NonZeroU32>, Error> {
    const DEFAULT: NonZeroU32 = match NonZeroU32::new(600) {
        Some(n) => n,
        None => NonZeroU32::MIN,
    };
    match value.map(str::trim) {
        None | Some("") => Ok(Some(DEFAULT)),
        Some(off) if off.eq_ignore_ascii_case("off") => Ok(None),
        Some(n) => n.parse::<u32>().map(NonZeroU32::new).map_err(|_| {
            Error::Config(format!(
                "RATE_LIMIT: {n:?} isn't off or a whole number of requests a minute \
                 (0 to {})",
                u32::MAX
            ))
        }),
    }
}

// A default log subscriber to stderr: `$RUST_LOG`, else `info`; colour only on
// a terminal, so hosted logs stay plain. `try_init` leaves a subscriber the
// site installed itself in place, and also routes `log` records (russh's) in.
fn init_tracing() {
    // Lossy: an empty $RUST_LOG means `info`, invalid directives are skipped.
    let filter = EnvFilter::builder()
        .with_default_directive(LevelFilter::INFO.into())
        .from_env_lossy();
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .try_init();
}

fn env_port(var: &str, default: u16) -> u16 {
    std::env::var(var)
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(default)
}

// Resolves when the process receives Ctrl+C or SIGTERM (sent by the host on deploy/stop).
async fn shutdown_signal() {
    let ctrl_c = async {
        // On error installing the handler, never resolve so the other branch still works.
        if signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };

    // unix-only; the host and local dev are both Linux. Add a #[cfg(not(unix))]
    // fallback if a Windows target ever appears.
    let terminate = async {
        match signal::unix::signal(signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
}

// Tests are allowed to panic (asserts); the panic-restriction lints target the
// long-running server, not the test harness.
#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use super::*;
    use include_dir::{DirEntry, File, include_dir};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    // A command registered twice, or named `help`, fails `load`.
    #[test]
    fn a_clashing_command_fails_load() {
        static NONE: Dir = Dir::new("", &[]);
        let ok = |_| async { Ok::<_, String>(String::new()) };
        let twice = Site::new(&NONE)
            .command("x", "", "", ok)
            .command("x", "", "", ok);
        assert!(
            matches!(twice.load(), Err(Error::Content(msg)) if msg.starts_with("command x is registered twice"))
        );
        let help = Site::new(&NONE).command("help", "", "", ok);
        assert!(
            matches!(help.load(), Err(Error::Content(msg)) if msg.contains("can't be named help"))
        );
        assert!(Site::new(&NONE).command("x", "", "", ok).load().is_ok());
        // A failed command prints as what it said.
        assert_eq!(
            format!("{:?}", Error::Command("That name is taken.".to_owned())),
            "That name is taken."
        );
    }

    static FIXTURES: Dir = include_dir!("$CARGO_MANIFEST_DIR/fixtures");
    static ASSETS: Dir = include_dir!("$CARGO_MANIFEST_DIR/fixtures-assets");
    // Content under /assets/, where a site's assets are served.
    static SHADOWING: Dir = Dir::new(
        "",
        &[DirEntry::Dir(Dir::new(
            "assets",
            &[DirEntry::File(File::new("assets/app.md", b"# App\n"))],
        ))],
    );

    // An assets subtree of a bigger embed, as `ROOT.get_dir("static")` gives.
    static EMBED: Dir = Dir::new(
        "",
        &[DirEntry::Dir(Dir::new(
            "static",
            &[
                DirEntry::File(File::new("static/app.css", b"main {}\n")),
                DirEntry::Dir(Dir::new(
                    "static/js",
                    &[DirEntry::File(File::new("static/js/x.js", b"1;\n"))],
                )),
            ],
        ))],
    );

    #[test]
    fn assets_from_a_subtree_are_relative_to_it() -> TestResult {
        let assets = EMBED.get_dir("static").ok_or("no static dir")?;
        let content = Site::new(&FIXTURES)
            .layout(SHOUT)
            .assets(assets)
            .stylesheet("app.css")
            .load()?;
        assert!(
            content
                .asset_href("js/x.js")
                .starts_with("/assets/js/x.js?v=")
        );
        assert_eq!(
            content.asset_href("static/js/x.js"),
            "/assets/static/js/x.js"
        );
        Ok(())
    }

    #[test]
    fn asset_paths_may_start_with_a_slash() -> TestResult {
        let content = Site::new(&FIXTURES)
            .layout(SHOUT)
            .assets(&ASSETS)
            .stylesheet("/app.css")
            .load()?;
        assert_eq!(
            content.asset_href("/app.css"),
            content.asset_href("app.css")
        );
        assert!(content.asset_href("app.css").contains("?v="));
        Ok(())
    }

    #[test]
    fn assets_are_checked_at_load() {
        let missing = Site::new(&FIXTURES)
            .layout(SHOUT)
            .assets(&ASSETS)
            .stylesheet("nope.css");
        assert!(matches!(missing.load(), Err(Error::Content(msg)) if msg.contains("nope.css")),);
        let shadowed = Site::new(&SHADOWING).assets(&ASSETS);
        assert!(matches!(shadowed.load(), Err(Error::Content(msg)) if msg.contains("/assets/app")),);
        let routed = Site::new(&FIXTURES)
            .layout(SHOUT)
            .assets(&ASSETS)
            .route("/assets/{*rest}", axum::routing::get(|| async { "" }));
        assert!(
            matches!(routed.load(), Err(Error::Content(msg)) if msg.contains("/assets/{*rest}")),
        );
        // Without assets, content and routes there are just content and routes.
        assert!(Site::new(&SHADOWING).load().is_ok());
        let routed = Site::new(&FIXTURES)
            .layout(SHOUT)
            .route("/assets/{*rest}", axum::routing::get(|| async { "" }));
        assert!(routed.load().is_ok());
    }

    // fixtures/shout.md selects a site layout, so register one by that name.
    const SHOUT: DocLayout = DocLayout {
        name: "shout",
        html: |_| maud::html! { "LOUD" },
        text: None,
    };

    #[test]
    fn export_writes_every_page() -> TestResult {
        let dir = std::env::temp_dir().join(format!("sherwood-export-{}", std::process::id()));
        let site = Site::new(&FIXTURES).layout(SHOUT).assets(&ASSETS).htmx();
        site.export(&dir)?;

        let content = site.load()?;
        let paths = content
            .docs
            .iter()
            .map(|d| &d.path)
            .chain(content.listings.iter().map(|l| &l.path));
        for path in paths {
            let file = dir.join(path.trim_start_matches('/')).join("index.html");
            assert!(file.is_file(), "{}", file.display());
        }
        assert!(dir.join("index.html").is_file());
        assert!(dir.join("style.css").is_file());
        assert!(dir.join("404.html").is_file());
        assert_eq!(std::fs::read_to_string(dir.join("htmx.js"))?, htmx::JS);
        // Every asset, at its path under assets/.
        assert_eq!(
            std::fs::read(dir.join("assets/app.css"))?,
            ASSETS.get_file("app.css").ok_or("no app.css")?.contents()
        );
        assert_eq!(
            std::fs::read(dir.join("assets/js/app.js"))?,
            ASSETS.get_file("js/app.js").ok_or("no app.js")?.contents()
        );
        // A static export has no request, so no frame and no marker.
        let about = std::fs::read_to_string(dir.join("about/index.html"))?;
        assert!(!about.contains("sherwood:frame"), "{about}");
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn trusted_proxy_header_is_opt_in_and_validated() {
        assert!(matches!(parse_trusted_proxy_header(None), Ok(None)));
        assert!(matches!(
            parse_trusted_proxy_header(Some(String::new())),
            Ok(None)
        ));
        let fly = parse_trusted_proxy_header(Some("Fly-Client-IP".into()));
        assert!(matches!(fly, Ok(Some(name)) if name == "fly-client-ip"));
        let bad = parse_trusted_proxy_header(Some("Fly Client IP".into()));
        assert!(matches!(bad, Err(Error::Config(msg)) if msg.contains("isn't a header name")));
    }

    #[test]
    fn screens_need_a_registered_route_once() {
        let site = || {
            Site::new(&FIXTURES)
                .route("/count", axum::routing::get(|| async { "" }))
                .layout(SHOUT)
        };
        let text = |_: ScreenContext| async { Ok::<_, String>(ratatui::text::Text::from("")) };
        let err = |site: Site| match site.load() {
            Err(Error::Content(msg)) => msg,
            other => format!("not a content error: {:?}", other.err()),
        };
        assert!(site().screen("/count", text).load().is_ok());
        assert_eq!(
            err(site().screen("/nope", text)),
            "screen: /nope is not a registered route"
        );
        assert_eq!(
            err(site().screen("/count", text).screen("/count", text)),
            "route /count is given more than one screen"
        );
    }

    #[test]
    fn actions_need_a_screen_and_a_free_key() {
        let site = || {
            Site::new(&FIXTURES)
                .route("/count", axum::routing::get(|| async { "" }))
                .layout(SHOUT)
        };
        let text = |_: ScreenContext| async { Ok::<_, String>(ratatui::text::Text::from("")) };
        let act = |_: ScreenContext, _: String| async { Ok::<_, String>(Outcome::Done) };
        let err = |site: Site| match site.load() {
            Err(Error::Content(msg)) => msg,
            other => format!("not a content error: {:?}", other.err()),
        };
        let sign = Action::new('s', "sign", "Message");
        assert!(
            site()
                .screen("/count", text)
                .action("/count", sign, act)
                .load()
                .is_ok()
        );
        assert_eq!(
            err(site().action("/count", sign, act)),
            "action sign: /count has no screen"
        );
        assert_eq!(
            err(site().screen("/count", text).action(
                "/count",
                Action::new('r', "redo", "Why"),
                act
            )),
            "action redo on /count: key 'r' is taken by the screen"
        );
        assert_eq!(
            err(site()
                .screen("/count", text)
                .action("/count", sign, act)
                .action("/count", Action::new('s', "say", "What"), act)),
            "action say on /count: key 's' is taken by another action"
        );
        assert_eq!(
            err(site()
                .screen("/count", text)
                .action("/count", sign.signed_in(), act)),
            "action sign on /count is signed-in only, but the site has no ssh_identity or ssh_keys"
        );
        let anyone = |(): (), _: SshKey| async { Ok::<_, String>(None) };
        assert!(
            site()
                .screen("/count", text)
                .action("/count", sign.signed_in(), act)
                .ssh_identity(anyone)
                .load()
                .is_ok()
        );
    }

    #[test]
    fn route_rate_limits_need_a_registered_route_once_and_a_quota() {
        let site = || {
            Site::new(&FIXTURES)
                .route("/count", axum::routing::get(|| async { "" }))
                .layout(SHOUT)
        };
        let err = |site: Site| match site.load() {
            Err(Error::Content(msg)) => msg,
            other => format!("not a content error: {:?}", other.err()),
        };
        assert!(site().rate_limit("/count", 5).load().is_ok());
        assert_eq!(
            err(site().rate_limit("/nope", 5)),
            "rate limit: /nope is not a registered route"
        );
        assert_eq!(
            err(site().rate_limit("/count", 5).rate_limit("/count", 9)),
            "route /count is given more than one rate limit"
        );
        assert_eq!(
            err(site().rate_limit("/count", 0)),
            "rate limit for /count: use at least 1 a minute"
        );
    }

    #[test]
    fn rate_limit_defaults_on_and_can_be_set_or_turned_off() {
        let limit = parse_rate_limit;
        assert!(matches!(limit(None), Ok(Some(n)) if n.get() == 600));
        assert!(matches!(limit(Some("")), Ok(Some(n)) if n.get() == 600));
        assert!(matches!(limit(Some("120")), Ok(Some(n)) if n.get() == 120));
        assert!(matches!(limit(Some("off")), Ok(None)));
        assert!(matches!(limit(Some(" OFF ")), Ok(None)));
        assert!(matches!(limit(Some("0")), Ok(None)));
        assert!(matches!(limit(Some("lots")), Err(Error::Config(_))));
        assert!(matches!(limit(Some("-5")), Err(Error::Config(_))));
        assert!(
            matches!(limit(Some("99999999999")), Err(Error::Config(m)) if m.contains("4294967295"))
        );
    }

    #[test]
    fn io_error_reports_its_cause_once() {
        use std::error::Error as _;
        let err = Error::from(std::io::Error::other("disk full"));
        assert_eq!(err.to_string(), "I/O error");
        assert_eq!(
            err.source().map(ToString::to_string).as_deref(),
            Some("disk full")
        );
    }

    #[test]
    fn export_refuses_registered_routes() {
        let site = Site::new(&FIXTURES)
            .route("/count", axum::routing::get(|| async { "" }))
            .layout(SHOUT);
        let dir = std::env::temp_dir().join("sherwood-export-refused");
        assert!(matches!(
            site.export(&dir),
            Err(Error::Unexportable(paths)) if paths == ["/count"]
        ));
        assert!(!dir.exists());
    }
}
