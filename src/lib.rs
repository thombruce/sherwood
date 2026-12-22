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
//!     .route("/count", count::route)
//!     .layout(project::LAYOUT)
//!     .serve()
//!     .await
//! ```
//!
//! The site's name (the `<title>` suffix) is the `site` key in the root
//! `index.md` frontmatter. The engine serves the drizzle-css stylesheet at
//! `/style.css`.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use axum::Router;
use axum::extract::Request;
use axum::response::IntoResponse;
use axum::routing::{MethodRouter, Route};
use include_dir::Dir;
use layouts::Layouts;
use tokio::signal;
use tower::{Layer, Service};

mod assets;
pub mod content;
pub mod layouts;
pub mod markdown;
mod routes;
mod ssh;
mod view;

pub use content::Content;
pub use layouts::{DocLayout, IndexLayout};
pub use view::page;
// Layouts build terminal text from ratatui types; re-exported so a site uses
// the engine's exact (pinned) version.
pub use ratatui;

// A site: its content tree, and the routes and layouts it registers in code.
pub struct Site {
    content: &'static Dir<'static>,
    routes: Vec<(&'static str, routes::Factory)>,
    layers: Vec<routes::Wrap>,
    layouts: Layouts,
}

impl Site {
    #[must_use]
    pub fn new(content: &'static Dir<'static>) -> Self {
        Self {
            content,
            routes: Vec::new(),
            layers: Vec::new(),
            layouts: Layouts::default(),
        }
    }

    // Register a dynamic route. Registered routes win: content at the same
    // path is skipped with a warning. The factory may be a closure capturing
    // the site's own state; clone it into each handler.
    #[must_use]
    pub fn route(
        mut self,
        path: &'static str,
        factory: impl Fn(Arc<Content>) -> MethodRouter + Send + Sync + 'static,
    ) -> Self {
        self.routes.push((path, Box::new(factory)));
        self
    }

    // Apply a tower layer (sessions, auth, tracing, compression) to every
    // HTTP route, content pages included. Later calls wrap earlier ones.
    // HTTP only: SSH and `export` don't pass through it.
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

    // Register a doc layout; one named like a built-in replaces it.
    #[must_use]
    pub fn layout(mut self, layout: DocLayout) -> Self {
        self.layouts.add_doc(layout);
        self
    }

    // Register a listing layout; one named like a built-in replaces it.
    #[must_use]
    pub fn index_layout(mut self, layout: IndexLayout) -> Self {
        self.layouts.add_index(layout);
        self
    }

    /// Discover all content. Content at a registered path is skipped (with a
    /// warning).
    ///
    /// # Errors
    /// Malformed content: bad frontmatter or names, route clashes, unknown
    /// layout names.
    pub fn load(&self) -> Result<Arc<Content>, String> {
        let registry = routes::registry(&self.routes, &self.layouts);
        let mut content = content::load(self.content, registry)?;
        content.layouts = self.layouts.clone();
        Ok(Arc::new(content))
    }

    // The HTTP router for loaded content.
    pub fn router(&self, content: &Arc<Content>) -> Router {
        routes::app(content, &self.routes, &self.layers)
    }

    /// Load content, then serve HTTP on `$PORT` (default 3000) and SSH on
    /// `$SSH_PORT` (default 2222) until SIGTERM/Ctrl+C.
    ///
    /// # Errors
    /// Malformed content (see [`Site::load`]), or the HTTP listener failing.
    pub async fn serve(self) -> Result<(), Box<dyn std::error::Error>> {
        let content = self.load().map_err(std::io::Error::other)?;
        let app = self.router(&content);

        // Render (and most PaaS) inject the HTTP port via $PORT; fall back for local dev.
        // SSH binds a high port locally (privileged ports need root); a host maps :22 to it.
        let http_addr = SocketAddr::from(([0, 0, 0, 0], env_port("PORT", 3000)));
        let ssh_addr = format!("0.0.0.0:{}", env_port("SSH_PORT", 2222));

        // SSH frontend runs in the background; when the HTTP server returns on
        // shutdown, the process exits and this task is dropped.
        // ponytail: no graceful shutdown for SSH connections yet — add if abrupt
        // disconnects on redeploy become a problem.
        tokio::spawn(async move {
            if let Err(err) = ssh::serve(ssh_addr, content).await {
                eprintln!("ssh server error: {err}");
            }
        });

        // run our app with hyper, listening on all interfaces (required in a container)
        let listener = tokio::net::TcpListener::bind(http_addr).await?;
        axum::serve(listener, app)
            .with_graceful_shutdown(shutdown_signal())
            .await?;

        Ok(())
    }

    /// Load content, then write the site as static files under `dir`: each
    /// doc and listing as `<path>/index.html`, plus `style.css` and `404.html`.
    /// Links are root-relative, so serve `dir` at a domain's root.
    ///
    /// # Errors
    /// Malformed content (see [`Site::load`]), a registered route (it needs a
    /// server, and a static copy would leave its nav link dead), or a failed
    /// write.
    pub fn export(&self, dir: &Path) -> Result<(), Box<dyn std::error::Error>> {
        if !self.routes.is_empty() {
            let paths: Vec<_> = self.routes.iter().map(|(path, _)| *path).collect();
            return Err(format!("can't export registered routes: {}", paths.join(", ")).into());
        }
        let content = self.load()?;
        let pages = content
            .docs
            .iter()
            .map(|doc| (&doc.path, view::doc_page(doc, &content)))
            .chain(
                content
                    .listings
                    .iter()
                    .map(|listing| (&listing.path, view::listing_page(listing, &content))),
            );
        for (path, html) in pages {
            let page_dir = dir.join(path.trim_start_matches('/'));
            std::fs::create_dir_all(&page_dir)?;
            std::fs::write(page_dir.join("index.html"), html)?;
        }
        std::fs::write(dir.join("style.css"), drizzle_css::CSS_MIN)?;
        std::fs::write(dir.join("404.html"), view::not_found(&content))?;
        Ok(())
    }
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
    use include_dir::include_dir;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    static FIXTURES: Dir = include_dir!("$CARGO_MANIFEST_DIR/fixtures");

    // fixtures/shout.md selects a site layout, so register one by that name.
    const SHOUT: DocLayout = DocLayout {
        name: "shout",
        html: |_| maud::html! { "LOUD" },
        text: None,
    };

    #[test]
    fn export_writes_every_page() -> TestResult {
        let dir = std::env::temp_dir().join(format!("sherwood-export-{}", std::process::id()));
        let site = Site::new(&FIXTURES).layout(SHOUT);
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
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn export_refuses_registered_routes() {
        let site = Site::new(&FIXTURES)
            .route("/count", |_| axum::routing::get(|| async { "" }))
            .layout(SHOUT);
        let dir = std::env::temp_dir().join("sherwood-export-refused");
        assert!(site.export(&dir).is_err());
        assert!(!dir.exists());
    }
}
