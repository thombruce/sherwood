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

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use include_dir::Dir;
use layouts::Layouts;
use tokio::signal;

mod assets;
pub mod content;
pub mod layouts;
pub mod markdown;
mod routes;
mod ssh;
mod view;

pub use content::Content;
pub use layouts::{DocLayout, IndexLayout};
pub use routes::Factory;
pub use view::page;
// Layouts build terminal text from ratatui types; re-exported so a site uses
// the engine's exact (pinned) version.
pub use ratatui;

// A site: its content tree, and the routes and layouts it registers in code.
pub struct Site {
    content: &'static Dir<'static>,
    routes: Vec<(&'static str, Factory)>,
    layouts: Layouts,
}

impl Site {
    #[must_use]
    pub fn new(content: &'static Dir<'static>) -> Self {
        Self {
            content,
            routes: Vec::new(),
            layouts: Layouts::default(),
        }
    }

    // Register a dynamic route. Registered routes win: content at the same
    // path is skipped with a warning.
    #[must_use]
    pub fn route(mut self, path: &'static str, factory: Factory) -> Self {
        self.routes.push((path, factory));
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
        routes::app(content, &self.routes)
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
