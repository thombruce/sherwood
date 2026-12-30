//! Terminal versions of registered routes, for the SSH frontend.

use std::any::Any;
use std::fmt::Display;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use ratatui::text::Text;

use crate::content::Content;

/// What the site's SSH code is given: a route's terminal screen and its
/// actions when opened, refreshed or used, and `Site::ssh_layout`'s factory
/// when a session's shell opens.
#[non_exhaustive]
pub struct ScreenContext<S = ()> {
    /// The site's state (`Site::with_state`), as HTTP routes get it.
    pub state: S,
    /// The site's loaded content.
    pub content: Arc<Content>,
    /// Who's visiting, if their SSH key is linked (`Site::ssh_identity`, or
    /// `Site::ssh_keys`): the name they're known by. None for an anonymous
    /// visitor.
    pub user: Option<String>,
    // Their account, with `Site::ssh_keys`: `account()`.
    pub(crate) account: Option<Arc<dyn Any + Send + Sync>>,
}

impl<S> ScreenContext<S> {
    /// The visitor's account, the site's own model (`ctx.account::<User>()`),
    /// if their key is linked to one (`Site::ssh_keys`). Name the type your
    /// `Store`'s `Account` is, itself (not `Arc<User>`): any other finds no
    /// one, and logs a warning once.
    #[must_use]
    pub fn account<A: Clone + 'static>(&self) -> Option<A> {
        let found = self.account.as_ref()?.downcast_ref::<A>().cloned();
        if found.is_none() && !WRONG_TYPE.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                "ScreenContext::account::<{}>(): the account is another type (the Store's Account)",
                std::any::type_name::<A>()
            );
        }
        found
    }
}

// Whether `account` has warned of a wrong type, so it warns once.
static WRONG_TYPE: AtomicBool = AtomicBool::new(false);

type Loaded = Result<Text<'static>, String>;

// A registered screen: an async function from the context to its text, with
// the site's error type already turned into a message.
pub type ScreenFn<S> =
    Arc<dyn Fn(ScreenContext<S>) -> Pin<Box<dyn Future<Output = Loaded> + Send>> + Send + Sync>;

// Box a site's screen function.
pub fn boxed<S, F, Fut, E>(screen: F) -> ScreenFn<S>
where
    F: Fn(ScreenContext<S>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Text<'static>, E>> + Send + 'static,
    E: Display,
{
    Arc::new(move |ctx| {
        let loading = screen(ctx);
        Box::pin(async move { loading.await.map_err(|err| err.to_string()) })
    })
}

/// Something a visitor can do from a route's terminal screen: a key in its
/// footer that opens a one-line prompt; Enter sends what was typed to the
/// site (`Site::action`).
#[derive(Clone, Copy, Debug)]
pub struct Action {
    pub(crate) key: char,
    pub(crate) label: &'static str,
    pub(crate) prompt: &'static str,
    pub(crate) signed_in: bool,
}

impl Action {
    /// `key` opens it (shown in the footer as `[key] label`); `prompt` labels
    /// the input line.
    #[must_use]
    pub const fn new(key: char, label: &'static str, prompt: &'static str) -> Self {
        Self {
            key,
            label,
            prompt,
            signed_in: false,
        }
    }

    /// Offer it only to visitors recognised by their SSH key
    /// (`Site::ssh_identity`, or `Site::ssh_keys`).
    #[must_use]
    pub const fn signed_in(mut self) -> Self {
        self.signed_in = true;
        self
    }
}

/// What an action did with the visitor's input.
#[derive(Debug)]
pub enum Outcome {
    /// It worked: the prompt closes and the screen reloads.
    Done,
    /// The input was refused, with this message; the prompt stays open with
    /// what was typed, so the visitor can fix it.
    Rejected(String),
}

type Acted = Result<Outcome, String>;

// A registered action: an async function from the context and the typed text
// to an outcome, the site's error already turned into a message.
pub type ActionFn<S> = Arc<
    dyn Fn(ScreenContext<S>, String) -> Pin<Box<dyn Future<Output = Acted> + Send>> + Send + Sync,
>;

// Box a site's action function.
pub fn boxed_action<S, F, Fut, E>(action: F) -> ActionFn<S>
where
    F: Fn(ScreenContext<S>, String) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Outcome, E>> + Send + 'static,
    E: Display,
{
    Arc::new(move |ctx, input| {
        let acting = action(ctx, input);
        Box::pin(async move { acting.await.map_err(|err| err.to_string()) })
    })
}

// Run an action. An error or a timeout is logged, and the visitor is asked to
// try again, keeping what they typed.
pub async fn act<S>(
    action: &ActionFn<S>,
    path: &str,
    ctx: ScreenContext<S>,
    input: String,
) -> Outcome {
    let failure = match tokio::time::timeout(TIMEOUT, action(ctx, input)).await {
        Ok(Ok(outcome)) => return outcome,
        Ok(Err(err)) => err,
        Err(_) => format!("timed out after {}s", TIMEOUT.as_secs()),
    };
    tracing::error!("action on {path}: {failure}");
    Outcome::Rejected("That didn't work just now. Try again in a moment.".to_owned())
}

// Longest a screen may take to load, or an action to run, before the session
// shows an error, so a hung query can't freeze a terminal.
const TIMEOUT: Duration = Duration::from_secs(10);

// Run a screen. On an error or a timeout, log it and show a message instead.
pub async fn load<S>(screen: &ScreenFn<S>, path: &str, ctx: ScreenContext<S>) -> Text<'static> {
    let failure = match tokio::time::timeout(TIMEOUT, screen(ctx)).await {
        Ok(Ok(text)) => return text,
        Ok(Err(err)) => err,
        Err(_) => format!("timed out after {}s", TIMEOUT.as_secs()),
    };
    tracing::error!("screen {path}: {failure}");
    Text::from("This page can't be reached right now. Press r to try again.")
}

// Tests are allowed to panic (asserts); the panic-restriction lints target the
// long-running server, not the test harness.
#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use super::{TIMEOUT, boxed, load};
    use crate::content::Content;
    use ratatui::text::Text;
    use std::sync::Arc;

    fn content() -> Arc<Content> {
        Arc::new(Content {
            docs: Vec::new(),
            listings: Vec::new(),
            nav: Vec::new(),
            home: None,
            layouts: crate::layouts::Layouts::default(),
            assets: crate::assets::Assets::default(),
            htmx: false,
        })
    }

    // Paused time auto-advances, so a screen that never finishes hits the
    // timeout at once instead of after 10 real seconds.
    #[tokio::test(start_paused = true)]
    async fn a_screen_that_hangs_times_out_with_a_message() {
        let hangs = boxed(|_| async {
            tokio::time::sleep(TIMEOUT.saturating_mul(6)).await;
            Ok::<_, String>(Text::from("too late"))
        });
        let started = tokio::time::Instant::now();
        let ctx = super::ScreenContext {
            state: (),
            content: content(),
            user: None,
            account: None,
        };
        let text = load(&hangs, "/slow", ctx).await;
        assert_eq!(started.elapsed(), TIMEOUT, "cut off at the timeout");
        let shown: String = text.lines.iter().map(ToString::to_string).collect();
        assert!(shown.contains("can't be reached right now"), "{shown}");
    }
}
