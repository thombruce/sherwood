//! The per-request part of every page's nav (`Site::frame`): "Signed in as
//! ada · Log out", say, which content pages rendered at startup can't know.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::http::Extensions;
use maud::Markup;

/// What a frame hook gets for each page: the site's state, the request's path,
/// and its extensions (where layers such as `axum-login` leave the visitor).
#[non_exhaustive]
pub struct FrameRequest<S = ()> {
    /// The site's state (`Site::with_state`).
    pub state: S,
    /// The path being served.
    pub path: String,
    extensions: Extensions,
}

impl<S> FrameRequest<S> {
    /// A request extension a layer set, e.g. `axum-login`'s `AuthSession`.
    #[must_use]
    pub fn extension<T: Clone + Send + Sync + 'static>(&self) -> Option<T> {
        self.extensions.get::<T>().cloned()
    }
}

type Framed = Pin<Box<dyn Future<Output = Option<Markup>> + Send>>;

// A site's hook, boxed.
pub type FrameFn<S> = Arc<dyn Fn(FrameRequest<S>) -> Framed + Send + Sync>;

pub fn boxed<S, F, Fut>(frame: F) -> FrameFn<S>
where
    F: Fn(FrameRequest<S>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Option<Markup>> + Send + 'static,
{
    Arc::new(move |req| Box::pin(frame(req)))
}

// The hook with the site's state already bound, so requests can run it
// without knowing `S` (middleware with `()` state included). A request
// extension, set by the router.
#[derive(Clone)]
pub struct FrameSource(Arc<dyn Fn(Extensions, String) -> Framed + Send + Sync>);

impl FrameSource {
    pub fn new<S: Clone + Send + Sync + 'static>(frame: FrameFn<S>, state: S) -> Self {
        Self(Arc::new(move |extensions, path| {
            frame(FrameRequest {
                state: state.clone(),
                path,
                extensions,
            })
        }))
    }

    // This request's frame. A hook that takes too long or panics is logged
    // and left out, so one slow lookup or bug can't break every page. Its own
    // task, so a panic stays there.
    pub async fn run(&self, extensions: Extensions, path: String) -> Option<Markup> {
        let mut task = tokio::spawn((self.0)(extensions, path));
        match tokio::time::timeout(TIMEOUT, &mut task).await {
            Ok(Ok(frame)) => frame,
            Ok(Err(err)) => {
                tracing::warn!("frame hook failed: {err}");
                None
            }
            Err(_) => {
                task.abort();
                tracing::warn!("frame hook timed out after {}s", TIMEOUT.as_secs());
                None
            }
        }
    }
}

const TIMEOUT: Duration = Duration::from_secs(2);
