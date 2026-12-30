//! SSH frontend — serves the site as a ratatui TUI over SSH.
//!
//! Two screens, each a scrollable text view with a key-hint footer:
//! - **Doc** — a single document. At the content root the footer shows the nav
//!   (each entry's key is the first free letter of its label; collisions fall
//!   through). Nested docs show `b` back to their listing, `h` home.
//! - **Listing** — a directory's paginated entries (10/page); digits `1`-`9`/`0`
//!   open an entry (doc or subdirectory), `>`/`<` page, `b` up, `h` home.
//! - **Route** — a registered route's terminal version (`Site::screen`),
//!   reached by its nav key and loaded when opened; `r` reloads, `h` home.
//!
//! Nav and lists derive from the discovered content, so adding content needs
//! no change here. Rendered by ratatui through a `CrosstermBackend`
//! writing ANSI into a `Vec`, flushed down the SSH channel after every
//! `Terminal::draw`; ratatui buys us scrolling (arrows / space / PageUp-Down)
//! and resize handling. Terminal size comes from the PTY request and is kept
//! current by `window_change` (resize) events. Public access: any auth accepted.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Alignment, Constraint, Flex, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Paragraph, Wrap};
use ratatui::{Frame, TerminalOptions, Viewport};
use russh::keys::{PrivateKey, ssh_key};
use russh::server::ChannelOpenHandle;
use russh::server::{Auth, Config, Handler, Msg, Server, Session};
use russh::{Channel, ChannelId, MethodKind, MethodSet, Pty};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;

use crate::content::{Content, Doc, Listing, NavLink, Target};
use crate::identity::{self, IdentityFn, LinkFn, Linked};
use crate::input::{Decoder, Key, LineInput};
use crate::layouts;
use crate::markdown;
use crate::screen::{self, Action, ActionFn, Outcome, ScreenContext, ScreenFn};

// The site's route screens, by path, shared by every connection.
pub type Screens<S> = Arc<Vec<(&'static str, ScreenFn<S>)>>;

// The site's screen actions, by path.
pub type Actions<S> = Arc<Vec<(&'static str, Action, ActionFn<S>)>>;

// What the site added to the SSH frontend beyond its content.
pub struct Extras<S> {
    pub state: S,
    pub screens: Screens<S>,
    pub actions: Actions<S>,
    pub identity: Option<IdentityFn<S>>,
    pub link: Option<LinkFn<S>>,
    pub layout: Option<LayoutFn<S>>,
}

/// A site's own SSH layout (`Site::ssh_layout`), replacing the default.
///
/// It draws the whole screen and gets every key. The engine keeps SSH,
/// sign-in, sizing and output; Ctrl-C and Ctrl-D still quit.
pub trait SshLayout: Send {
    /// Draw the screen. Set the frame's cursor position to show a cursor.
    fn draw(&mut self, frame: &mut Frame);
    /// A key the visitor pressed. The screen is redrawn after each.
    fn key(&mut self, key: Key) -> Step;
}

/// What happens after a key, for `SshLayout::key`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Step {
    /// Keep going.
    Stay,
    /// End the session (as `q` does in the default layout).
    Quit,
}

// A site's layout factory, run once a session's shell opens.
pub type LayoutFn<S> = Arc<dyn Fn(ScreenContext<S>) -> Box<dyn SshLayout> + Send + Sync>;

// Longest line a visitor can type into an action's prompt.
const MAX_INPUT_CHARS: usize = 1000;

// Clear the screen and home the cursor (erase display, cursor to top-left).
const CLEAR: &[u8] = b"\x1b[2J\x1b[H";

pub async fn serve<S: Clone + Send + Sync + 'static>(
    addr: SocketAddr,
    host_key_pem: Option<&str>,
    content: Arc<Content>,
    extras: Extras<S>,
) -> std::io::Result<()> {
    let config = Arc::new(config(host_key(host_key_pem)?, extras.identity.is_some()));

    // Bind first so "listening" is only logged once it's true.
    let listener = TcpListener::bind(addr).await?;
    tracing::info!("ssh listening on {addr}");
    let server = AppServer { content, extras };
    accept(server, config, listener, Limits::default()).await;
    Ok(())
}

// What one SSH server allows, so idle or abandoned connections can't use up
// the process (which serves HTTP too).
#[derive(Clone, Copy)]
struct Limits {
    // Connections open at once; more are closed on accept. Each holds a task,
    // a socket and, once a terminal opens, its buffers (under 3 MB: see
    // MAX_COLS), so 32 stay under ~100 MB at worst.
    // ponytail: one total cap; per-client caps need the client's address,
    // which behind a proxy means the PROXY protocol (ROADMAP step 6 part 3).
    connections: usize,
    // How long a connection may take to sign in (anonymous counts) before
    // its socket is shut down. Signed-in sessions then close after russh's
    // `inactivity_timeout` with no traffic at all.
    sign_in: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            connections: 32,
            sign_in: Duration::from_secs(30),
        }
    }
}

// russh's accept loop (`run_on_socket`), plus the connection cap and the
// sign-in deadline.
async fn accept<S: Clone + Send + Sync + 'static>(
    mut server: AppServer<S>,
    config: Arc<Config>,
    listener: TcpListener,
    limits: Limits,
) {
    let permits = Arc::new(Semaphore::new(limits.connections));
    loop {
        let (socket, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            // Out of file descriptors, say: keep serving, without spinning.
            Err(err) => {
                tracing::warn!("ssh accept failed: {err}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        // Debug, not warn: once the cap is full, a client could otherwise
        // write a log line per connect.
        let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
            tracing::debug!(
                "ssh connection from {peer} refused: {} already open",
                limits.connections
            );
            continue;
        };
        let (socket, closer) = match with_closer(socket) {
            Ok(pair) => pair,
            Err(err) => {
                tracing::debug!("ssh connection from {peer} failed: {err}");
                continue;
            }
        };
        let conn = server.new_client(Some(peer));
        let signed_in = Arc::clone(&conn.signed_in);
        let config = Arc::clone(&config);
        tokio::spawn(async move {
            let _permit = permit;
            let deadline = tokio::time::sleep(limits.sign_in);
            tokio::pin!(deadline);
            // The version exchange happens here: a client that never sends
            // one is dropped at the deadline too.
            let session = match tokio::time::timeout_at(
                deadline.deadline(),
                russh::server::run_stream(config, socket, conn),
            )
            .await
            {
                Ok(Ok(session)) => session,
                Ok(Err(err)) => {
                    tracing::debug!("ssh connection from {peer} failed: {err}");
                    return;
                }
                Err(_) => return,
            };
            tokio::pin!(session);
            tokio::select! {
                _ = &mut session => return,
                () = &mut deadline => {}
            }
            // Close the socket itself, not a polite disconnect: russh queues
            // that behind a key exchange the client can stall forever, then
            // waits for the client to hang up.
            if !signed_in.load(Ordering::Relaxed) {
                tracing::debug!("ssh connection from {peer} didn't sign in in time");
                let _ = closer.shutdown(std::net::Shutdown::Both);
            }
            // Hold the permit until the session ends.
            let _ = session.await;
        });
    }
}

// The socket, and a second handle on it that can close it whatever state
// russh's session is in.
fn with_closer(socket: TcpStream) -> std::io::Result<(TcpStream, std::net::TcpStream)> {
    let socket = socket.into_std()?;
    let closer = socket.try_clone()?;
    Ok((TcpStream::from_std(socket)?, closer))
}

// Auth attempts one connection may make when visitors are identified by key:
// "none" is rejected first, then each unlinked key a client tries, before it
// falls back to keyboard-interactive. russh disconnects at the cap, so it must
// cover a well-stocked SSH agent; it also bounds the identity lookups one
// connection can trigger.
const MAX_AUTH_ATTEMPTS: usize = 32;

// The server's russh configuration. `identified`: a `Site::ssh_identity`
// lookup is set.
fn config(host_key: PrivateKey, identified: bool) -> Config {
    Config {
        keys: vec![host_key],
        // Never offer passwords, so clients don't prompt for one: visitors
        // authenticate by key, or not at all (keyboard-interactive, accepted
        // silently as anonymous).
        methods: MethodSet::from(&[MethodKind::PublicKey, MethodKind::KeyboardInteractive][..]),
        // Rejections are padded to a constant time so password checks don't
        // leak by timing; there are none here. Rejecting "none" is just the
        // nudge to offer keys, and each unlinked key a visitor's client tries
        // costs this, so keep it short.
        auth_rejection_time: Duration::from_millis(100),
        auth_rejection_time_initial: Some(Duration::ZERO),
        max_auth_attempts: if identified {
            MAX_AUTH_ATTEMPTS
        } else {
            Config::default().max_auth_attempts
        },
        ..Config::default()
    }
}

// The SSH host key from $SSH_HOST_KEY (an OpenSSH-format private key) so the
// fingerprint stays stable across deploys. Falls back to an ephemeral key when
// unset — fine for local dev, but a redeploy then changes the fingerprint.
fn host_key(pem: Option<&str>) -> std::io::Result<PrivateKey> {
    pem.map_or_else(
        || {
            tracing::warn!("SSH_HOST_KEY unset: using an ephemeral host key");
            PrivateKey::random(&mut rand::rng(), ssh_key::Algorithm::Ed25519)
                .map_err(std::io::Error::other)
        },
        |pem| PrivateKey::from_openssh(pem).map_err(std::io::Error::other),
    )
}

struct AppServer<S> {
    content: Arc<Content>,
    extras: Extras<S>,
}

impl<S: Clone + Send + Sync + 'static> Server for AppServer<S> {
    type Handler = Conn<S>;

    fn new_client(&mut self, peer: Option<SocketAddr>) -> Conn<S> {
        Conn {
            peer,
            content: self.content.clone(),
            state: self.extras.state.clone(),
            screens: Arc::clone(&self.extras.screens),
            actions: Arc::clone(&self.extras.actions),
            identity: self.extras.identity.clone(),
            link: self.extras.link.clone(),
            unlinked: None,
            link_tries: 0,
            layout_fn: self.extras.layout.clone(),
            layout: None,
            user: None,
            account: None,
            decoder: Decoder::default(),
            prompt: None,
            route_text: Text::default(),
            loaded_at: None,
            size: (80, 24),
            term: None,
            app: App::new(self.content.home.unwrap_or(0)),
            signed_in: Arc::default(),
        }
    }
}

// The ANSI-emitting backend: ratatui writes escape sequences into a Vec, which
// `Conn::render` drains and sends over the SSH channel after each draw.
type Term = Terminal<CrosstermBackend<Vec<u8>>>;

struct Conn<S> {
    content: Arc<Content>,
    // The site's state, for its screens, actions and SSH lookup.
    state: S,
    screens: Screens<S>,
    actions: Actions<S>,
    // Bytes to keys, carrying split sequences between reads.
    decoder: Decoder,
    // An action's prompt, while the visitor is typing into it.
    prompt: Option<Prompt>,
    // The site's key lookup, if it has one, and who it found.
    identity: Option<IdentityFn<S>>,
    user: Option<String>,
    account: Option<Arc<dyn std::any::Any + Send + Sync>>,
    // Linking a key over SSH (`Site::ssh_keys`): the site's link, the first
    // key the visitor proved they hold that isn't linked (what they'd
    // link), and wrong codes tried (`MAX_LINK_TRIES` ends the offer).
    link: Option<LinkFn<S>>,
    unlinked: Option<crate::SshKey>,
    link_tries: u8,
    // Who's connecting, for the log of wrong codes.
    peer: Option<SocketAddr>,
    // The site's own layout, if it has one (made when the shell opens), in
    // place of the default `App` and `ui`.
    layout_fn: Option<LayoutFn<S>>,
    layout: Option<Box<dyn SshLayout>>,
    // Set once the connection has signed in (anonymous counts), for the
    // accept loop's deadline.
    signed_in: Arc<AtomicBool>,
    // The open route screen's text, as last loaded, and when that load ended.
    route_text: Text<'static>,
    loaded_at: Option<std::time::Instant>,
    size: (u16, u16),
    term: Option<Term>,
    app: App,
}

// Entries shown per listing page; digits 1-9 then 0 select the ten slots.
const PAGE_SIZE: usize = 10;

// Which screen the session is showing, as an index into content.docs /
// content.listings / the route screens; a listing's current page is
// App.list_page, which belongs to listing App.list_of.
#[derive(Clone, Copy)]
enum Screen {
    Doc(usize),
    Listing(usize),
    Route(usize),
}

// An open prompt: which action (into `Conn::actions`), or None for linking
// the visitor's key; what's typed, the last refusal, and whether Enter was
// pressed.
struct Prompt {
    action: Option<usize>,
    line: LineInput,
    problem: Option<String>,
    submitted: bool,
}

// What a root nav key opens.
#[derive(Clone, Copy)]
enum Open {
    Content(Target),
    Route(usize),
}

/// A scrollable page of text, for an SSH layout: drawn wrapped into its area,
/// its scroll kept within the text. The default layout's page body is one.
#[derive(Debug, Default)]
pub struct PageView {
    scroll: u16,
    // The area and wrapped text it was last drawn with, so scrolling between
    // draws clamps against the real layout.
    height: u16,
    lines: u16,
}

impl PageView {
    /// A view at the top of its page.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            scroll: 0,
            height: 0,
            lines: 0,
        }
    }

    /// Draw `text` into `area`, wrapped, at the current scroll.
    pub fn render(&mut self, frame: &mut Frame, area: Rect, text: Text<'_>) {
        let paragraph = Paragraph::new(text).wrap(Wrap { trim: false });
        self.lines = u16::try_from(paragraph.line_count(area.width)).unwrap_or(u16::MAX);
        self.height = area.height;
        self.scroll = self.scroll.min(self.max_scroll());
        frame.render_widget(paragraph.scroll((self.scroll, 0)), area);
    }

    /// Scroll for `Up` and `Down` (a line), `PageUp` and `PageDown` (a screen).
    /// Returns whether `key` was one of them.
    pub fn key(&mut self, key: Key) -> bool {
        match key {
            Key::Up => self.scroll_up(1),
            Key::Down => self.scroll_down(1),
            Key::PageUp => self.scroll_up(self.page()),
            Key::PageDown => self.page_down(),
            _ => return false,
        }
        true
    }

    /// Down `lines`, stopping where the text's end meets the area's.
    pub fn scroll_down(&mut self, lines: u16) {
        self.scroll = self.scroll.saturating_add(lines).min(self.max_scroll());
    }

    /// Up `lines`, stopping at the top.
    pub const fn scroll_up(&mut self, lines: u16) {
        self.scroll = self.scroll.saturating_sub(lines);
    }

    /// Down a screen.
    pub fn page_down(&mut self) {
        self.scroll_down(self.page());
    }

    /// Back to the top, for a new page.
    pub const fn to_top(&mut self) {
        self.scroll = 0;
    }

    const fn page(&self) -> u16 {
        if self.height == 0 { 1 } else { self.height }
    }

    const fn max_scroll(&self) -> u16 {
        self.lines.saturating_sub(self.height)
    }
}

// UI state, kept separate from the SSH plumbing so its navigation logic is
// testable without a live session.
struct App {
    screen: Screen,
    home: usize,
    list_page: usize,
    list_of: usize,
    view: PageView,
    // A route screen to (re)load before the next draw.
    needs_load: bool,
}

impl App {
    const fn new(home: usize) -> Self {
        Self {
            screen: Screen::Doc(home),
            home,
            list_page: 0,
            list_of: 0,
            view: PageView::new(),
            needs_load: false,
        }
    }

    // Open a route screen; its text loads before the next draw.
    const fn open_route(&mut self, idx: usize) {
        self.screen = Screen::Route(idx);
        self.view.to_top();
        self.needs_load = true;
    }

    // Open a doc, or enter a listing fresh at its first page.
    const fn open(&mut self, target: Target) {
        self.screen = match target {
            Target::Doc(idx) => Screen::Doc(idx),
            Target::Listing(idx) => {
                self.list_page = 0;
                self.list_of = idx;
                Screen::Listing(idx)
            }
        };
        self.view.to_top();
    }

    // Return from a doc to its listing, keeping the list page we came from —
    // unless that page belonged to a different listing (the doc was reached
    // some other way, e.g. by nav key), in which case start at its first page.
    const fn back_to_listing(&mut self, idx: usize) {
        if self.list_of != idx {
            self.list_page = 0;
            self.list_of = idx;
        }
        self.screen = Screen::Listing(idx);
        self.view.to_top();
    }

    const fn go_home(&mut self) {
        self.open(Target::Doc(self.home));
    }

    // Paging starts the new list page at its top: entries with detail lines
    // (e.g. `projects`) can make a page taller than the screen.
    const fn next_list_page(&mut self, entry_count: usize) {
        if self.list_page.saturating_add(1).saturating_mul(PAGE_SIZE) < entry_count {
            self.list_page = self.list_page.saturating_add(1);
            self.view.to_top();
        }
    }

    const fn prev_list_page(&mut self) {
        self.list_page = self.list_page.saturating_sub(1);
        self.view.to_top();
    }
}

impl<S: Clone + Send + Sync + 'static> Handler for Conn<S> {
    type Error = russh::Error;

    async fn auth_succeeded(&mut self, _: &mut Session) -> Result<(), Self::Error> {
        self.signed_in.store(true, Ordering::Relaxed);
        Ok(())
    }

    // Authentication. Without `Site::ssh_identity` everyone is anonymous and
    // let straight in. With it: reject "none" so the client offers its keys;
    // accept every *offered* key (russh's default), since rejecting unknown
    // ones there would let anyone holding a public key (GitHub publishes
    // them) probe whether it's linked; then, once a key's signature is
    // verified, ask the site who holds it. A known key signs the visitor in;
    // an unknown one is rejected so the client tries its next; with none
    // left it ends at keyboard-interactive, accepted as anonymous. The login
    // name (`ssh ada@…`) is the client's choice, so it's never trusted.
    async fn auth_none(&mut self, _user: &str) -> Result<Auth, Self::Error> {
        if self.identity.is_none() {
            return Ok(Auth::Accept);
        }
        Ok(keys_then_anonymous())
    }

    async fn auth_publickey(
        &mut self,
        _user: &str,
        key: &ssh_key::PublicKey,
    ) -> Result<Auth, Self::Error> {
        let Some(lookup) = &self.identity else {
            return Ok(Auth::Accept);
        };
        if let Some(found) = identity::identify(lookup, self.state.clone(), key).await {
            self.user = Some(found.name);
            self.account = found.account;
            return Ok(Auth::Accept);
        }
        // Verified, so theirs: the one they'd link (their client's first, as
        // it tries its keys in order).
        if self.unlinked.is_none() {
            self.unlinked = crate::SshKey::from_public(key).ok();
        }
        Ok(keys_then_anonymous())
    }

    async fn auth_keyboard_interactive<'a>(
        &'a mut self,
        _user: &str,
        _submethods: &str,
        _response: Option<russh::server::Response<'a>>,
    ) -> Result<Auth, Self::Error> {
        // No prompts: just the way in for a visitor with no linked key.
        Ok(Auth::Accept)
    }

    async fn channel_open_session(
        &mut self,
        _channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        reply.accept().await;
        Ok(())
    }

    async fn pty_request(
        &mut self,
        channel: ChannelId,
        _term: &str,
        col_width: u32,
        row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        _modes: &[(Pty, u32)],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.size = (dim(col_width, MAX_COLS), dim(row_height, MAX_ROWS));
        session.channel_success(channel)?;
        Ok(())
    }

    async fn window_change_request(
        &mut self,
        channel: ChannelId,
        col_width: u32,
        row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.size = (dim(col_width, MAX_COLS), dim(row_height, MAX_ROWS));
        if let Some(term) = self.term.as_mut() {
            let (w, h) = self.size;
            // resize() resets the back buffer, so the next draw is a full redraw;
            // wipe the client screen too so stale cells at the old size are gone.
            term.resize(Rect::new(0, 0, w, h))?;
            term.backend_mut().writer_mut().extend_from_slice(CLEAR);
        }
        self.render(channel, session)?;
        Ok(())
    }

    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)?;
        self.ensure_term()?;
        if let Some(make) = &self.layout_fn {
            self.layout = Some(make(self.context()));
        }
        self.render(channel, session)?;
        Ok(())
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        // A site's layout is made when the shell opens; keys before then
        // mustn't drive the default UI (or load its screens) instead.
        if self.layout_fn.is_some() && self.layout.is_none() {
            return Ok(());
        }
        let mut dirty = false;
        for key in self.decoder.decode(data) {
            // Ctrl-C and Ctrl-D always quit; a site's layout decides the
            // rest; in the default, q quits unless typing.
            let quit = matches!(key, Key::CtrlC | Key::CtrlD)
                || match self.layout.as_mut() {
                    Some(layout) => layout.key(key) == Step::Quit,
                    None => self.prompt.is_none() && matches!(key, Key::Char('q' | 'Q')),
                };
            if quit {
                // Show the cursor again before leaving.
                session.data(channel, b"\x1b[?25h\r\nBye.\r\n".to_vec())?;
                session.close(channel)?;
                return Ok(());
            }
            if self.layout.is_some() {
                dirty = true;
                continue;
            }
            if self.prompt.is_some() {
                dirty |= self.handle_prompt_key(key);
                // Submit before anything typed after Enter.
                if self.prompt.as_ref().is_some_and(|p| p.submitted) {
                    break;
                }
                continue;
            }
            if self.app.view.key(key) {
                dirty = true;
                continue;
            }
            dirty |= match key {
                Key::Esc => self.handle_key(0x1b),
                Key::Char(c) => {
                    self.open_action(c)
                        || self.open_link(c)
                        || u8::try_from(c).is_ok_and(|b| self.handle_key(b))
                }
                _ => false,
            };
        }
        if self.prompt.as_ref().is_some_and(|p| p.submitted) {
            self.submit().await;
            dirty = true;
        }
        if self.app.needs_load {
            self.load_route().await;
            dirty = true;
        }
        if dirty {
            self.render(channel, session)?;
        }
        Ok(())
    }
}

impl<S: Clone + Send + Sync + 'static> Conn<S> {
    // What the site's screens, actions and layout get: the state, the
    // content, and who's visiting (one place, so all three get the same).
    fn context(&self) -> ScreenContext<S> {
        ScreenContext {
            state: self.state.clone(),
            content: Arc::clone(&self.content),
            user: self.user.clone(),
            account: self.account.clone(),
        }
    }

    // The actions the open route screen offers this visitor, with their index
    // into `self.actions`: those on its path, minus signed-in-only ones for
    // an anonymous visitor.
    fn route_actions(&self) -> Vec<(usize, Action)> {
        let Screen::Route(idx) = self.app.screen else {
            return Vec::new();
        };
        let Some((path, _)) = self.screens.get(idx) else {
            return Vec::new();
        };
        self.actions
            .iter()
            .enumerate()
            .filter(|(_, (p, action, _))| p == path && (!action.signed_in || self.user.is_some()))
            .map(|(i, (_, action, _))| (i, *action))
            .collect()
    }

    // Open the prompt for the route screen's action on `key`, if it has one.
    fn open_action(&mut self, key: char) -> bool {
        let Some((action, _)) = self.route_actions().into_iter().find(|(_, a)| a.key == key) else {
            return false;
        };
        self.prompt = Some(Prompt {
            action: Some(action),
            line: LineInput::new(MAX_INPUT_CHARS),
            problem: None,
            submitted: false,
        });
        true
    }

    // The key that offers linking the visitor's key: to an anonymous visitor
    // who proved they hold one that isn't linked, with `Site::ssh_keys`,
    // until too many wrong codes. `l`, unless this screen uses it (a root
    // nav key, a route's action), then `+`; neither, if it uses both.
    fn link_key(&self) -> Option<char> {
        let offered = self.link.is_some()
            && self.user.is_none()
            && self.unlinked.is_some()
            && self.link_tries < MAX_LINK_TRIES;
        if !offered {
            return None;
        }
        let uses = |key: char| match self.app.screen {
            Screen::Doc(idx) => {
                let root = self
                    .content
                    .docs
                    .get(idx)
                    .is_some_and(|d| d.parent.is_none());
                root && nav_keys(&self.content.nav, &self.screen_paths()).contains(&Some(key))
            }
            Screen::Route(_) => self.route_actions().iter().any(|(_, a)| a.key == key),
            Screen::Listing(_) => false,
        };
        // Neither free (a route's actions on both): not on this screen.
        ['l', '+'].into_iter().find(|&key| !uses(key))
    }

    // Open the link prompt on its key, if it's offered.
    fn open_link(&mut self, key: char) -> bool {
        if self.link_key() != Some(key) {
            return false;
        }
        self.prompt = Some(Prompt {
            action: None,
            line: LineInput::new(MAX_INPUT_CHARS),
            problem: None,
            submitted: false,
        });
        true
    }

    // Send the typed code to link the visitor's key. Linked, the session is
    // signed in as its account at once; a wrong code is counted, and too
    // many end the offer (a fresh connection gets another go: 60 bits of
    // code, expiring in minutes, bounds guessing).
    async fn submit_link(&mut self) {
        let (Some(link), Some(key)) = (self.link.clone(), self.unlinked.clone()) else {
            self.prompt = None;
            return;
        };
        let code = self
            .prompt
            .as_ref()
            .map(|p| p.line.text().to_owned())
            .unwrap_or_default();
        let problem = if self.link_tries >= MAX_LINK_TRIES {
            Some(TOO_MANY_TRIES)
        } else {
            let linking = link(self.state.clone(), code, key);
            match tokio::time::timeout(LINK_TIMEOUT, linking).await {
                Ok(Ok(Linked::Signed(found))) => {
                    self.user = Some(found.name);
                    self.account = found.account;
                    self.unlinked = None;
                    self.prompt = None;
                    self.app.needs_load = true;
                    return;
                }
                Ok(Ok(Linked::WrongCode)) => {
                    self.link_tries = self.link_tries.saturating_add(1);
                    // ponytail: logged, not acted on (#59): a burst from one
                    // address could be refused, or every live code dropped.
                    // Each try at debug, the offer ending once a connection
                    // at warn, so reconnecting can't flood the log.
                    let peer = self.peer.map_or_else(String::new, |p| p.to_string());
                    tracing::debug!(%peer, tries = self.link_tries, "ssh link: a wrong code");
                    Some(if self.link_tries >= MAX_LINK_TRIES {
                        tracing::warn!(%peer, "ssh link: too many wrong codes");
                        TOO_MANY_TRIES
                    } else {
                        "That code isn't right, or it's expired: get a new one on the web's SSH keys page."
                    })
                }
                // The code's used up too.
                Ok(Ok(Linked::Taken)) => Some(
                    "That key is linked to an account already: get a new code to link another.",
                ),
                // The code's used up either way, and on a timeout the link
                // may have gone through.
                Ok(Err(err)) => {
                    tracing::error!("ssh link: {err}");
                    Some(LINK_FAILED)
                }
                Err(_) => {
                    tracing::error!("ssh link: timed out");
                    Some(LINK_FAILED)
                }
            }
        };
        if let Some(prompt) = self.prompt.as_mut() {
            prompt.problem = problem.map(str::to_owned);
        }
    }

    // A key while typing into a prompt: edit, cancel (Esc) or submit (Enter).
    fn handle_prompt_key(&mut self, key: Key) -> bool {
        let Some(prompt) = self.prompt.as_mut() else {
            return false;
        };
        match key {
            Key::Esc => {
                self.prompt = None;
                true
            }
            Key::Enter => {
                prompt.submitted = true;
                false
            }
            // Its line is drawn with a trailing `_`, not a cursor, so the
            // cursor stays at the end.
            Key::Left | Key::Right | Key::Home | Key::End => false,
            other => prompt.line.edit(other),
        }
    }

    // Send the prompt's text to its action. Done closes the prompt and
    // reloads the screen; a refusal keeps the prompt open with its message.
    async fn submit(&mut self) {
        let ctx = self.context();
        let Some(prompt) = self.prompt.as_mut() else {
            return;
        };
        prompt.submitted = false;
        let Some(action) = prompt.action else {
            self.submit_link().await;
            return;
        };
        let Some((path, _, act)) = self.actions.get(action) else {
            self.prompt = None;
            return;
        };
        match screen::act(act, path, ctx, prompt.line.text().to_owned()).await {
            Outcome::Done => {
                self.prompt = None;
                self.app.needs_load = true;
                self.load_route().await;
            }
            Outcome::Rejected(problem) => prompt.problem = Some(problem),
        }
    }

    // The paths that have screens, in registration order (so an index into
    // this is an index into `self.screens`).
    fn screen_paths(&self) -> Vec<&'static str> {
        self.screens.iter().map(|(path, _)| *path).collect()
    }

    // Load the open route screen's text from the site.
    async fn load_route(&mut self) {
        self.app.needs_load = false;
        let Screen::Route(idx) = self.app.screen else {
            return;
        };
        if let Some((path, screen)) = self.screens.get(idx) {
            let ctx = self.context();
            self.route_text = screen::load(screen, path, ctx).await;
            self.loaded_at = Some(std::time::Instant::now());
        }
    }

    // A reload, unless one just finished. russh runs this session's handlers
    // one at a time, so keys pressed during a slow load arrive right after it;
    // without this, each impatient `r` would queue another full load.
    // ponytail: the session still waits on a slow load (up to screen.rs's
    // timeout) with no "Loading…": output written mid-handler only reaches
    // the client after the handler returns. Loading in a spawned task that
    // redraws through a russh Handle would fix that.
    fn reload(&mut self) {
        let settled = self
            .loaded_at
            .is_none_or(|at| at.elapsed() >= std::time::Duration::from_secs(1));
        if settled {
            self.app.needs_load = true;
        }
    }

    // Create the terminal on first use, sized to the PTY. A Fixed viewport uses
    // our size directly and never queries the (server-side) tty for dimensions.
    fn ensure_term(&mut self) -> Result<(), russh::Error> {
        if self.term.is_some() {
            return Ok(());
        }
        let (w, h) = self.size;
        let backend = CrosstermBackend::new(Vec::new());
        let mut term = Terminal::with_options(
            backend,
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, 0, w, h)),
            },
        )?;
        term.hide_cursor()?;
        // Clear the client screen with a raw escape rather than Terminal::clear():
        // its Fixed-viewport path goes through a crossterm call that opens the
        // controlling tty, which fails (ENXIO) on this headless SSH server. The
        // first draw then paints every cell, so a blank baseline is all we need.
        term.backend_mut().writer_mut().extend_from_slice(CLEAR);
        self.term = Some(term);
        Ok(())
    }

    // What a route screen shows beyond the content (and the link offer and
    // prompt, on any screen), built before the terminal is borrowed.
    fn route_view(&self) -> RouteView {
        RouteView {
            text: self.route_text.clone(),
            actions: self
                .route_actions()
                .into_iter()
                .map(|(_, action)| (action.key, action.label))
                .collect(),
            prompt: self.prompt.as_ref().map(|prompt| PromptView {
                // Linking names the key, so a visitor with several sees
                // which.
                label: prompt.action.map_or_else(
                    || LINK_PROMPT.to_owned(),
                    |action| {
                        let action = self.actions.get(action);
                        action.map_or("", |(_, a, _)| a.prompt).to_owned()
                    },
                ),
                text: prompt.line.text().to_owned(),
                // Linking names the key above the input (the label stays
                // short, so the code shows on a narrow terminal), as the
                // first verified key is offered and a visitor may have
                // several.
                problem: match (&prompt.problem, prompt.action, &self.unlinked) {
                    (problem, None, Some(key)) => Some(problem.as_ref().map_or_else(
                        || format!("Linking {}.", key.fingerprint()),
                        |problem| format!("{problem} (Linking {}.)", key.fingerprint()),
                    )),
                    (problem, _, _) => problem.clone(),
                },
                anywhere: prompt.action.is_none(),
            }),
            link_key: self.link_key(),
        }
    }

    // Draw the UI and flush the accumulated ANSI down the channel.
    fn render(&mut self, channel: ChannelId, session: &mut Session) -> Result<(), russh::Error> {
        if let (Some(layout), Some(term)) = (self.layout.as_mut(), self.term.as_mut()) {
            term.draw(|f| layout.draw(f))?;
            return flush(term, channel, session);
        }
        let route = self.route_view();
        let screens = self.screen_paths();
        let Some(term) = self.term.as_mut() else {
            return Ok(());
        };
        let app = &mut self.app;
        let content = self.content.as_ref();
        let user = self.user.as_deref();
        term.draw(|f| ui(f, app, content, &screens, &route, user))?;
        flush(term, channel, session)
    }

    // Handle one non-escape byte, dispatched by the current screen. Returns
    // whether it changed anything (so the caller knows to redraw). Space pages
    // docs down; other keys are screen-specific.
    fn handle_key(&mut self, b: u8) -> bool {
        match self.app.screen {
            Screen::Doc(idx) => {
                let parent = self.content.docs.get(idx).and_then(|d| d.parent);
                match (b, parent) {
                    (b' ', _) => self.app.view.page_down(),
                    // 'b' or Esc returns to the doc's listing; 'h' goes home.
                    (b'b' | 0x1b, Some(p)) => self.app.back_to_listing(p),
                    (b'h', Some(_)) => self.app.go_home(),
                    // At the root, a nav key jumps to its doc, listing or route.
                    (_, None) => match self.nav_key_target(char::from(b).to_ascii_lowercase()) {
                        Some(Open::Content(target)) => self.app.open(target),
                        Some(Open::Route(idx)) => self.app.open_route(idx),
                        None => return false,
                    },
                    _ => return false,
                }
            }
            Screen::Listing(idx) => {
                let Some(listing) = self.content.listings.get(idx) else {
                    return false;
                };
                match b {
                    b'>' | b'.' => self.app.next_list_page(listing.entries.len()),
                    b'<' | b',' => self.app.prev_list_page(),
                    // 'b' or Esc goes up a level (home from a top-level listing).
                    b'b' | 0x1b => match listing.parent {
                        Some(p) => self.app.open(Target::Listing(p)),
                        None => self.app.go_home(),
                    },
                    b'h' => self.app.go_home(),
                    // A digit opens the matching entry on the current list page.
                    _ => {
                        let entry = digit_offset(b).and_then(|off| {
                            listing.entries.get(
                                self.app
                                    .list_page
                                    .saturating_mul(PAGE_SIZE)
                                    .saturating_add(off),
                            )
                        });
                        match entry {
                            Some(e) => self.app.open(e.target),
                            None => return false,
                        }
                    }
                }
            }
            // A route screen: reload, or back home (it's reached from the root).
            Screen::Route(_) => match b {
                b' ' => self.app.view.page_down(),
                b'r' => self.reload(),
                b'h' | b'b' | 0x1b => self.app.go_home(),
                _ => return false,
            },
        }
        true
    }

    // Resolve a nav key to the doc, listing or route screen it opens.
    fn nav_key_target(&self, key: char) -> Option<Open> {
        let screens = &self.screen_paths();
        let idx = nav_keys(&self.content.nav, screens)
            .iter()
            .position(|k| *k == Some(key))?;
        let link = self.content.nav.get(idx)?;
        link.target
            .map(Open::Content)
            .or_else(|| screen_index(screens, &link.path).map(Open::Route))
    }
}

// Send what the last draw wrote down the channel.
fn flush(term: &mut Term, channel: ChannelId, session: &mut Session) -> Result<(), russh::Error> {
    let buf = std::mem::take(term.backend_mut().writer_mut());
    if !buf.is_empty() {
        session.data(channel, buf)?;
    }
    Ok(())
}

impl Content {
    /// A page's terminal rendering, by path: a doc through its layout's
    /// terminal version, a listing as its intro and every entry. None if no
    /// doc or listing has that path. For a site's own SSH layout.
    #[must_use]
    pub fn terminal_text(&self, path: &str) -> Option<Text<'static>> {
        if let Some(doc) = self.docs.iter().find(|d| d.path == path) {
            return Some(layouts::doc_text(doc, self));
        }
        let listing = self.listings.iter().find(|l| l.path == path)?;
        Some(Text::from(listing_text(listing, None, self)))
    }
}

// Map an entry-select key to a 0-based slot on the current list page: '1'-'9'
// select 0-8, '0' selects the tenth. Anything else is not a selection key.
fn digit_offset(b: u8) -> Option<usize> {
    match b {
        b'1'..=b'9' => Some(usize::from(b.saturating_sub(b'1'))),
        b'0' => Some(9),
        _ => None,
    }
}

// Clamp a client-supplied PTY dimension into a sane terminal size. The upper
// bound matters for safety, not just sanity: ratatui eagerly allocates two
// width*height cell buffers, so an unclamped size (up to u16::MAX each) would
// let one connection request a multi-gigabyte allocation and OOM the process.
// At 48 bytes a cell, MAX_COLS x MAX_ROWS keeps one terminal under 3 MB, so
// `Limits::connections` of them fit a small machine. A bigger terminal just
// draws in its top-left 300x100; the text sits in a reading column anyway.
const MAX_COLS: u16 = 300;
const MAX_ROWS: u16 = 100;

fn dim(v: u32, max: u16) -> u16 {
    // Values above u16::MAX saturate, then clamp bounds them into [1, max].
    u16::try_from(v).unwrap_or(u16::MAX).clamp(1, max)
}

// Reject an auth attempt, steering the client to its keys or, failing those,
// keyboard-interactive (accepted as anonymous).
fn keys_then_anonymous() -> Auth {
    Auth::Reject {
        proceed_with_methods: Some(MethodSet::from(
            &[MethodKind::PublicKey, MethodKind::KeyboardInteractive][..],
        )),
        partial_success: false,
    }
}

// Linking a key: the prompt's label, wrong codes allowed per connection,
// and how long the link may take.
const LINK_PROMPT: &str = "Code from the web's SSH keys page";
const LINK_FAILED: &str =
    "Couldn't link it: get a new code and try again (or reconnect, if it went through).";
const MAX_LINK_TRIES: u8 = 5;
const TOO_MANY_TRIES: &str = "Too many wrong codes: reconnect to try again.";
const LINK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

// Max reading-column width; the column is centered when the terminal is wider.
const CONTENT_WIDTH: u16 = 80;

// Max footer height; past this the footer clips rather than squeeze the body.
const MAX_FOOTER_LINES: u16 = 3;

// What a route screen shows beyond the content: its text, its actions'
// footer hints, and an open prompt. Owned, so it can be built from the
// connection before the terminal is borrowed to draw.
#[derive(Default)]
struct RouteView {
    text: Text<'static>,
    actions: Vec<(char, &'static str)>,
    prompt: Option<PromptView>,
    // The key that offers linking the visitor's key, if it's offered.
    link_key: Option<char>,
}

// `anywhere`: shown on any screen (linking a key), not just a route's.
struct PromptView {
    label: String,
    text: String,
    problem: Option<String>,
    anywhere: bool,
}

fn ui(
    frame: &mut Frame,
    app: &mut App,
    content: &Content,
    screens: &[&'static str],
    route: &RouteView,
    user: Option<&str>,
) {
    // Body text and footer both depend on which screen we're on.
    let (text, foot_text) = match app.screen {
        Screen::Doc(idx) => content.docs.get(idx).map_or_else(
            || (Text::default(), nav_footer(&content.nav, screens)),
            |doc| {
                (
                    layouts::doc_text(doc, content),
                    doc_footer(doc, content, screens),
                )
            },
        ),
        Screen::Route(_) => (route.text.clone(), route_footer(route)),
        Screen::Listing(idx) => content
            .listings
            .get(idx)
            .map(|l| {
                (
                    Text::from(listing_text(l, Some(app.list_page), content)),
                    listing_footer(l, app.list_page),
                )
            })
            .unwrap_or_default(),
    };

    // Linking a key: its prompt's keys on any screen, else the offer.
    let foot_text = match (&route.prompt, route.link_key) {
        (Some(p), _) if p.anywhere && !matches!(app.screen, Screen::Route(_)) => {
            "[enter] send  [esc] cancel".to_owned()
        }
        (None, Some(key)) => format!("[{key}] link this key  {foot_text}"),
        _ => foot_text,
    };
    // A visitor recognised by their SSH key sees who they're signed in as.
    let foot_text = match user {
        Some(name) => format!("{name}  ·  {foot_text}"),
        None => foot_text,
    };

    // Footer spans the full terminal width (not the reading column) and wraps
    // when even that is too narrow. NBSP glues each "[k]" to its label, so a
    // wrap never splits a hint from its key.
    let footer = Paragraph::new(foot_text.replace("] ", "]\u{a0}"))
        .alignment(Alignment::Center)
        .style(Style::default().add_modifier(Modifier::DIM))
        .wrap(Wrap { trim: true });
    let foot_h = u16::try_from(footer.line_count(frame.area().width))
        .unwrap_or(u16::MAX)
        .min(MAX_FOOTER_LINES);
    // An open prompt sits between the body and the footer: its refusal, if
    // any, above the input line.
    let prompt = route
        .prompt
        .as_ref()
        .filter(|p| p.anywhere || matches!(app.screen, Screen::Route(_)));
    // The refusal wraps (up to MAX_PROBLEM_LINES) at the reading column.
    let column_w = frame.area().width.min(CONTENT_WIDTH);
    let problem = prompt.and_then(|p| p.problem.as_deref()).map(problem_text);
    let problem_h = problem.as_ref().map_or(0, |para| {
        u16::try_from(para.line_count(column_w))
            .unwrap_or(u16::MAX)
            .min(MAX_PROBLEM_LINES)
    });
    let prompt_h = prompt.map_or(0, |_| problem_h.saturating_add(1));
    let [main, prompt_area, foot] = Layout::vertical([
        Constraint::Min(1),
        Constraint::Length(prompt_h),
        Constraint::Length(foot_h),
    ])
    .areas(frame.area());
    // Only the body (and prompt) is held to a centered max-width reading column.
    let column = |area| {
        let [inner] = Layout::horizontal([Constraint::Max(CONTENT_WIDTH)])
            .flex(Flex::Center)
            .areas(area);
        inner
    };
    let body = column(main);
    if let Some(prompt) = prompt {
        let [problem_area, input_area] =
            Layout::vertical([Constraint::Length(problem_h), Constraint::Length(1)])
                .areas(column(prompt_area));
        if let Some(problem) = problem {
            frame.render_widget(problem, problem_area);
        }
        frame.render_widget(input_line(prompt, input_area.width), input_area);
    }

    // Body left-aligned (centered prose reads badly); footer centered.
    app.view.render(frame, body, text);
    frame.render_widget(footer, foot);
}

// A route screen's footer: typing keys while a prompt is open; otherwise its
// actions, then refresh, home, scroll and quit.
fn route_footer(route: &RouteView) -> String {
    if route.prompt.is_some() {
        return "[enter] send  [esc] cancel".to_owned();
    }
    let mut out = String::new();
    for (key, label) in &route.actions {
        out.push('[');
        out.push(*key);
        out.push_str("] ");
        out.push_str(label);
        out.push_str("  ");
    }
    out.push_str("[r] refresh  [h] home  [space] scroll  [q] quit");
    out
}

// Max lines a refusal may wrap to above the prompt.
const MAX_PROBLEM_LINES: u16 = 3;

// The site's refusal, bold, wrapped to the column.
fn problem_text(problem: &str) -> Paragraph<'static> {
    Paragraph::new(problem.to_owned())
        .style(Style::default().add_modifier(Modifier::BOLD))
        .wrap(Wrap { trim: true })
}

// `Label: typed_`, showing the end of what's typed when it's wider than the
// column. Measured in terminal columns, not characters: CJK and most emoji
// take two, so counting characters would push the cursor off the edge.
fn input_line(prompt: &PromptView, width: u16) -> Line<'static> {
    let lead = format!("{}: ", prompt.label);
    let columns = |s: &str| Span::raw(s).width();
    let room = usize::from(width)
        .saturating_sub(columns(&lead))
        .saturating_sub(1);
    // Take characters from the end until the next would overflow.
    let mut used = 0usize;
    let mut tail: Vec<char> = Vec::new();
    for c in prompt.text.chars().rev() {
        let w = columns(c.encode_utf8(&mut [0; 4]));
        if used.saturating_add(w) > room {
            break;
        }
        used = used.saturating_add(w);
        tail.push(c);
    }
    let typed: String = tail.into_iter().rev().collect();
    Line::from(format!("{lead}{typed}_"))
}

// Assign each label a unique nav key: the first of its letters not already
// taken, scanning left to right. Collisions (Colophon and Contact both want
// 'c') fall through to the next free letter, so every entry stays reachable.
// 'q' is pre-reserved for quit. None if all a label's letters are taken.
fn assign_keys(labels: &[&str]) -> Vec<Option<char>> {
    let mut used = vec!['q'];
    labels
        .iter()
        .map(|label| {
            let key = label
                .chars()
                .map(|c| c.to_ascii_lowercase())
                .find(|c| c.is_ascii_alphanumeric() && !used.contains(c));
            if let Some(k) = key {
                used.push(k);
            }
            key
        })
        .collect()
}

// The route screen registered for `path`, if any.
fn screen_index(screens: &[&'static str], path: &str) -> Option<usize> {
    screens.iter().position(|p| *p == path)
}

// Nav keys, aligned with the content's nav entries. A registered route gets a
// key only if it has a terminal screen (`Site::screen`); otherwise it stays
// out of the footer.
fn nav_keys(nav: &[NavLink], screens: &[&'static str]) -> Vec<Option<char>> {
    let openable = |n: &NavLink| n.target.is_some() || screen_index(screens, &n.path).is_some();
    let labels: Vec<&str> = nav
        .iter()
        .filter(|n| openable(n))
        .map(|n| n.label.as_str())
        .collect();
    let mut keys = assign_keys(&labels).into_iter();
    nav.iter()
        .map(|n| {
            if openable(n) {
                keys.next().flatten()
            } else {
                None
            }
        })
        .collect()
}

// Root-doc footer: each nav key + label, then scroll/quit.
fn nav_footer(nav: &[NavLink], screens: &[&'static str]) -> String {
    let mut out = String::new();
    for (link, key) in nav.iter().zip(nav_keys(nav, screens)) {
        if let Some(key) = key {
            out.push('[');
            out.push(key);
            out.push_str("] ");
            out.push_str(&link.label.to_lowercase());
            out.push_str("  ");
        }
    }
    out.push_str("[space] scroll  [q] quit");
    out
}

// A doc's footer: the nav at the root; otherwise back to its listing, and home.
fn doc_footer(doc: &Doc, content: &Content, screens: &[&'static str]) -> String {
    doc.parent
        .and_then(|p| content.listings.get(p))
        .map_or_else(
            || nav_footer(&content.nav, screens),
            |listing| {
                format!(
                    "[b] {}  [h] home  [space] scroll  [q] quit",
                    listing.title.to_lowercase()
                )
            },
        )
}

// A listing's body: its intro (or title), then the current page's numbered
// entries, with a page counter when there's more than one page; or, with no
// page, every entry, bulleted. The listing's layout may add detail lines
// under each entry (see layouts/).
fn listing_text(listing: &Listing, page: Option<usize>, content: &Content) -> String {
    use std::fmt::Write as _;
    let mut out = if listing.intro.trim().is_empty() {
        listing.title.clone()
    } else {
        markdown::text(&listing.intro)
    };
    out.push_str("\n\n");
    if listing.entries.is_empty() {
        out.push_str("Nothing here yet.");
        return out;
    }
    let total_pages = listing.entries.len().div_ceil(PAGE_SIZE);
    // Writing to a String is infallible; discard the formatter Results.
    if let Some(list_page) = page.filter(|_| total_pages > 1) {
        let _ = writeln!(out, "Page {}/{total_pages}\n", list_page.saturating_add(1));
    }
    let (start, count) = page.map_or((0, usize::MAX), |p| {
        (p.saturating_mul(PAGE_SIZE), PAGE_SIZE)
    });
    for (i, entry) in listing.entries.iter().skip(start).take(count).enumerate() {
        if page.is_some() {
            // Slot labels are 1-9 then 0 for the tenth, matching digit_offset.
            let slot = if i == 9 { 0 } else { i.saturating_add(1) };
            let _ = write!(out, "  {slot}. {}", entry.title);
        } else {
            let _ = write!(out, "  - {}", entry.title);
        }
        if let Some(date) = &entry.date {
            let _ = write!(out, "  ({date})");
        }
        out.push('\n');
        for line in layouts::entry_detail(listing, entry, content) {
            let _ = writeln!(out, "     {line}");
        }
    }
    out
}

// Listing footer: open/paging hints only where they apply.
fn listing_footer(listing: &Listing, list_page: usize) -> String {
    let mut out = String::new();
    if !listing.entries.is_empty() {
        out.push_str("[1-0] open  ");
    }
    if list_page > 0 {
        out.push_str("[<] prev  ");
    }
    if list_page.saturating_add(1).saturating_mul(PAGE_SIZE) < listing.entries.len() {
        out.push_str("[>] next  ");
    }
    if listing.parent.is_some() {
        out.push_str("[b] back  ");
    }
    // Always shown, like a doc's `[space] scroll`: a page of entries with
    // detail lines can overflow the screen. (Space doesn't scroll here.)
    out.push_str("[↑↓] scroll  [h] home  [q] quit");
    out
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use std::time::Duration;

    use super::{
        App, CLEAR, Conn, Content, Doc, Listing, MAX_COLS, MAX_ROWS, NavLink, Screen, Screens,
        Target, Text, digit_offset, dim, listing_footer, listing_text, nav_footer, nav_keys, ui,
    };
    use crate::content::Entry;
    use crate::layouts::doc_text;
    use crate::screen;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::sync::Arc;

    fn doc(title: &str, body: &str, date: Option<&str>, parent: Option<usize>) -> Doc {
        Doc {
            path: format!("/{}", title.to_ascii_lowercase()),
            title: title.to_owned(),
            meta: date
                .map(|d| ("date".to_owned(), d.to_owned()))
                .into_iter()
                .collect(),
            body: body.to_owned(),
            parent,
            layout: None,
        }
    }

    fn nav(labels: &[&str]) -> Vec<NavLink> {
        labels
            .iter()
            .enumerate()
            .map(|(i, l)| NavLink {
                label: (*l).to_owned(),
                path: format!("/{}", l.to_ascii_lowercase()),
                target: Some(Target::Doc(i)),
            })
            .collect()
    }

    // A listing of `n` entries titled "Post 0".."Post n-1", each targeting doc i.
    fn listing(n: usize, parent: Option<usize>) -> Listing {
        Listing {
            path: "/blog".to_owned(),
            title: "Blog".to_owned(),
            intro: String::new(),
            entries: (0..n)
                .map(|i| Entry {
                    title: format!("Post {i}"),
                    path: format!("/blog/post-{i}"),
                    date: Some("2025-01-01".to_owned()),
                    target: Target::Doc(i),
                })
                .collect(),
            parent,
            layout: None,
        }
    }

    // Home + About at the root, then a 12-post Blog listing (listing 0) whose
    // entries are docs 2..14; nav: Home, About, Blog.
    fn content() -> Content {
        let mut docs = vec![
            doc("Home", "# Welcome\n\nHello", None, None),
            doc("About", "About me", None, None),
        ];
        let mut blog = listing(12, None);
        for (i, entry) in blog.entries.iter_mut().enumerate() {
            entry.target = Target::Doc(docs.len());
            docs.push(doc(
                &format!("Post {i}"),
                "Body.",
                Some("2025-01-01"),
                Some(0),
            ));
        }
        let mut links = nav(&["Home", "About", "Blog"]);
        if let Some(b) = links.get_mut(2) {
            b.target = Some(Target::Listing(0));
        }
        Content {
            docs,
            listings: vec![blog],
            nav: links,
            home: Some(0),
            layouts: crate::layouts::Layouts::default(),
            assets: crate::assets::Assets::default(),
            htmx: false,
        }
    }

    #[test]
    fn dim_clamps_hostile_sizes() {
        // A client-controlled huge dimension must be bounded, or ratatui's
        // eager width*height buffer allocation OOMs the process.
        assert_eq!(dim(0, MAX_COLS), 1, "zero floored to 1 cell");
        assert_eq!(dim(80, MAX_COLS), 80, "normal size passes through");
        assert_eq!(dim(u32::MAX, MAX_COLS), 300, "hostile width capped");
        assert_eq!(dim(u32::MAX, MAX_ROWS), 100, "hostile height capped");
    }

    #[test]
    fn nav_footer_lists_keys() {
        assert_eq!(
            nav_footer(&nav(&["Home", "About", "Blog"]), &[]),
            "[h] home  [a] about  [b] blog  [space] scroll  [q] quit"
        );
    }

    #[test]
    fn nav_keys_resolve_collisions() {
        // Colophon takes 'c'; Contact falls through to 'o'; Code to 'd'.
        assert_eq!(
            nav_keys(&nav(&["Colophon", "Contact", "Code"]), &[]),
            vec![Some('c'), Some('o'), Some('d')]
        );
    }

    // A screen at "/book" whose text counts its loads, or always fails.
    fn book_screens(fail: bool) -> Screens<()> {
        let loads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        Arc::new(vec![(
            "/book",
            screen::boxed(move |_| {
                let n = loads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                async move {
                    if fail {
                        Err("database is down")
                    } else {
                        Ok(Text::from(format!("entries, load {n}")))
                    }
                }
            }),
        )])
    }

    // The test content plus a "Book" nav entry for the registered route /book.
    fn conn(screens: Screens<()>) -> Conn<()> {
        let mut c = content();
        c.nav.push(NavLink {
            label: "Book".to_owned(),
            path: "/book".to_owned(),
            target: None,
        });
        Conn {
            content: Arc::new(c),
            state: (),
            screens,
            actions: Arc::new(Vec::new()),
            decoder: crate::input::Decoder::default(),
            prompt: None,
            identity: None,
            link: None,
            unlinked: None,
            link_tries: 0,
            peer: None,
            layout_fn: None,
            layout: None,
            user: None,
            account: None,
            route_text: Text::default(),
            loaded_at: None,
            size: (80, 24),
            term: None,
            app: App::new(0),
            signed_in: Arc::default(),
        }
    }

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    // A fresh public key.
    fn public_key() -> Result<russh::keys::PublicKey, russh::keys::ssh_key::Error> {
        russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519)
            .map(|k| k.public_key().clone())
    }

    // A lookup that finds an account (`Site::ssh_keys`'): screens get it.
    #[tokio::test]
    async fn screens_get_the_visitors_account() -> TestResult {
        use russh::server::{Auth, Handler};
        let ada = public_key()?;
        let screens: Screens<()> = Arc::new(vec![(
            "/book",
            screen::boxed(|ctx: screen::ScreenContext| async move {
                let account = ctx
                    .account::<u32>()
                    .map_or_else(String::new, |id| id.to_string());
                Ok::<_, String>(Text::from(account))
            }),
        )]);
        let mut c = conn(screens);
        c.identity = Some(Arc::new(|(), _| {
            Box::pin(async {
                Ok(Some(crate::identity::Identified {
                    name: "ada".to_owned(),
                    account: Some(Arc::new(7_u32)),
                }))
            })
        }));
        assert!(matches!(
            c.auth_publickey("x", &ada).await,
            Ok(Auth::Accept)
        ));
        c.handle_key(b'o');
        c.load_route().await;
        assert_eq!(c.route_text, Text::from("7"));
        // Actions and a site's layout are made from the same context.
        assert_eq!(c.context().account::<u32>(), Some(7));
        assert_eq!(c.context().user.as_deref(), Some("ada"));
        Ok(())
    }

    #[tokio::test]
    async fn ssh_identity_signs_in_a_linked_key_and_lets_others_in_anonymously() -> TestResult {
        use russh::server::{Auth, Handler};
        let ada = public_key()?;
        let linked = crate::identity::SshKey::from_public(&ada)?
            .openssh()
            .to_owned();
        // The screen shows who it was opened by.
        let screens: Screens<()> = Arc::new(vec![(
            "/book",
            screen::boxed(|ctx: screen::ScreenContext| async move {
                Ok::<_, String>(Text::from(ctx.user.unwrap_or_else(|| "anonymous".into())))
            }),
        )]);
        let mut c = conn(screens);
        c.identity = Some(crate::identity::boxed(move |(): (), key: crate::SshKey| {
            let known = key.openssh() == linked;
            async move { Ok::<_, String>(known.then(|| "ada".to_owned())) }
        }));

        // "none" is refused, steering the client to its keys.
        let none = c.auth_none("whoever").await;
        assert!(matches!(none, Ok(Auth::Reject { .. })));
        // An unlinked key is passed over; the login name is ignored.
        let other = c.auth_publickey("ada", &public_key()?).await;
        assert!(matches!(other, Ok(Auth::Reject { .. })));
        assert_eq!(c.user, None);
        // The linked key signs the visitor in, whatever login name they used.
        let signed = c.auth_publickey("not-ada", &ada).await;
        assert!(matches!(signed, Ok(Auth::Accept)));
        assert_eq!(c.user.as_deref(), Some("ada"));
        // Screens see who it is.
        c.handle_key(b'o');
        c.load_route().await;
        assert_eq!(c.route_text, Text::from("ada"));

        // A visitor with no linked key still gets in, anonymously.
        let mut stranger = conn(Arc::new(Vec::new()));
        stranger.identity = c.identity.clone();
        let kbd = stranger.auth_keyboard_interactive("x", "", None).await;
        assert!(matches!(kbd, Ok(Auth::Accept)));
        assert_eq!(stranger.user, None);
        Ok(())
    }

    // A real server on a free local port, run through russh with `config`.
    async fn serve_with<S: Clone + Send + Sync + 'static>(
        content: Content,
        extras: super::Extras<S>,
    ) -> Result<std::net::SocketAddr, Box<dyn std::error::Error>> {
        serve_limited(content, extras, super::Limits::default()).await
    }

    async fn serve_limited<S: Clone + Send + Sync + 'static>(
        content: Content,
        extras: super::Extras<S>,
        limits: super::Limits,
    ) -> Result<std::net::SocketAddr, Box<dyn std::error::Error>> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let identified = extras.identity.is_some();
        let server = super::AppServer {
            content: Arc::new(content),
            extras,
        };
        let host_key =
            russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519)?;
        let config = Arc::new(super::config(host_key, identified));
        tokio::spawn(super::accept(server, config, listener, limits));
        Ok(addr)
    }

    // A lookup that knows only `linked`, as ada.
    fn knows_only<S: Send + 'static>(
        linked: &russh::keys::PublicKey,
    ) -> Result<crate::identity::IdentityFn<S>, String> {
        let linked = crate::identity::SshKey::from_public(linked)?;
        Ok(crate::identity::boxed(move |_: S, key: crate::SshKey| {
            let known = key == linked;
            async move { Ok::<_, String>(known.then(|| "ada".to_owned())) }
        }))
    }

    // A server whose identity lookup knows only `linked`.
    async fn serve_identified(
        linked: &russh::keys::PublicKey,
    ) -> Result<std::net::SocketAddr, Box<dyn std::error::Error>> {
        let extras = super::Extras {
            state: (),
            screens: Arc::new(Vec::new()),
            actions: Arc::new(Vec::new()),
            identity: Some(knows_only(linked)?),
            link: None,
            layout: None,
        };
        serve_with(content(), extras).await
    }

    struct Client;

    impl russh::client::Handler for Client {
        type Error = russh::Error;

        async fn check_server_key(
            &mut self,
            _: &russh::keys::PublicKey,
        ) -> Result<bool, Self::Error> {
            Ok(true)
        }
    }

    // `n` fresh keys a visitor's agent might hold, none of them linked.
    fn unlinked(n: usize) -> Result<Vec<russh::keys::PrivateKey>, russh::keys::ssh_key::Error> {
        (0..n)
            .map(|_| {
                russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519)
            })
            .collect()
    }

    // Through russh's own client and server sequencing (probe, signature,
    // attempt cap), unlike the handler-level tests: a visitor whose agent
    // holds a dozen unlinked keys still gets in anonymously, and one whose
    // linked key comes after them is signed in.
    #[tokio::test]
    async fn a_dozen_unlinked_keys_still_get_in_over_real_ssh() -> TestResult {
        use russh::client::{self, AuthResult, KeyboardInteractiveAuthResponse};
        use russh::keys::PrivateKeyWithHashAlg;
        let ada =
            russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519)?;
        let addr = serve_identified(ada.public_key()).await?;
        let try_keys = async |keys: Vec<russh::keys::PrivateKey>| -> Result<client::Handle<Client>, Box<dyn std::error::Error>> {
            let mut session = client::connect(Arc::new(client::Config::default()), addr, Client).await?;
            assert!(!session.authenticate_none("visitor").await?.success(), "none refused");
            for key in keys {
                let attempt = PrivateKeyWithHashAlg::new(Arc::new(key), None);
                let result = session.authenticate_publickey("visitor", attempt).await?;
                assert!(matches!(result, AuthResult::Failure { .. }), "unlinked key refused");
            }
            Ok(session)
        };

        // Twelve unlinked keys, then the anonymous way in.
        let mut session = try_keys(unlinked(12)?).await?;
        let anonymous = session
            .authenticate_keyboard_interactive_start("visitor", None)
            .await?;
        assert!(matches!(
            anonymous,
            KeyboardInteractiveAuthResponse::Success
        ));

        // Twelve unlinked keys, then the linked one.
        let mut session = try_keys(unlinked(12)?).await?;
        let ada = PrivateKeyWithHashAlg::new(Arc::new(ada), None);
        assert!(
            session
                .authenticate_publickey("not-ada", ada)
                .await?
                .success()
        );
        Ok(())
    }

    fn plain_extras() -> super::Extras<()> {
        super::Extras {
            state: (),
            screens: Arc::new(Vec::new()),
            actions: Arc::new(Vec::new()),
            identity: None,
            link: None,
            layout: None,
        }
    }

    // Whether the server closes `stream` within `wait`, reading (and
    // dropping) whatever it sends first.
    async fn closes_within(stream: &mut tokio::net::TcpStream, wait: Duration) -> bool {
        use tokio::io::AsyncReadExt;
        let mut sink = Vec::new();
        // EOF or a reset both mean closed; only the timeout means open.
        tokio::time::timeout(wait, stream.read_to_end(&mut sink))
            .await
            .is_ok()
    }

    async fn banner(
        addr: std::net::SocketAddr,
    ) -> Result<tokio::net::TcpStream, Box<dyn std::error::Error>> {
        use tokio::io::AsyncReadExt;
        let mut stream = tokio::net::TcpStream::connect(addr).await?;
        let mut start = [0u8; 4];
        tokio::time::timeout(Duration::from_secs(2), stream.read_exact(&mut start)).await??;
        assert_eq!(&start, b"SSH-");
        Ok(stream)
    }

    #[tokio::test]
    async fn connections_over_the_cap_are_closed_until_one_ends() -> TestResult {
        let limits = super::Limits {
            connections: 1,
            sign_in: Duration::from_secs(30),
        };
        let addr = serve_limited(content(), plain_extras(), limits).await?;
        let first = banner(addr).await?;
        let mut second = tokio::net::TcpStream::connect(addr).await?;
        assert!(
            closes_within(&mut second, Duration::from_secs(2)).await,
            "over the cap"
        );
        // The first connection's end frees its place.
        drop(first);
        let mut again = Err("never served".into());
        for _ in 0..20 {
            again = banner(addr).await;
            if again.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        again?;
        Ok(())
    }

    #[tokio::test]
    async fn a_connection_that_doesnt_sign_in_is_shut_down_at_the_deadline() -> TestResult {
        use russh::client;
        let limits = super::Limits {
            connections: 64,
            sign_in: Duration::from_millis(300),
        };
        let addr = serve_limited(content(), plain_extras(), limits).await?;
        // Silent after the banner: never even sends its version.
        let mut silent = banner(addr).await?;
        assert!(
            closes_within(&mut silent, Duration::from_secs(3)).await,
            "silent client"
        );

        // Sends its version, then stalls the key exchange, keeping the
        // connection alive with a packet now and then (an unencrypted
        // SSH_MSG_IGNORE resets russh's inactivity timer).
        {
            use tokio::io::AsyncWriteExt;
            let mut stalled = banner(addr).await?;
            stalled.write_all(b"SSH-2.0-stall\r\n").await?;
            let ignore = [0, 0, 0, 12, 10, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
            for _ in 0..10 {
                tokio::time::sleep(Duration::from_millis(200)).await;
                if stalled.write_all(&ignore).await.is_err() {
                    break;
                }
            }
            assert!(
                closes_within(&mut stalled, Duration::from_secs(1)).await,
                "stalled client"
            );
        }

        // Through the handshake, but never authenticates.
        let config = Arc::new(client::Config::default());
        let idle = client::connect(Arc::clone(&config), addr, Client).await?;
        // Signed in (anonymously): still open past the deadline.
        let mut visitor = client::connect(config, addr, Client).await?;
        assert!(visitor.authenticate_none("visitor").await?.success());
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert!(idle.is_closed(), "unauthenticated client");
        assert!(!visitor.is_closed(), "signed-in visitor");
        visitor.channel_open_session().await?;
        Ok(())
    }

    #[test]
    fn terminal_text_finds_docs_and_listings_by_path() {
        let c = content();
        let about = c.terminal_text("/about").map(|t| t.to_string());
        assert!(about.is_some_and(|t| t.contains("About me")));
        let blog = c
            .terminal_text("/blog")
            .map(|t| t.to_string())
            .unwrap_or_default();
        assert!(
            blog.contains("  - Post 0") && blog.contains("  - Post 11"),
            "every entry: {blog}"
        );
        assert!(!blog.contains("Page 1/"), "no pages: {blog}");
        assert!(c.terminal_text("/nope").is_none());
    }

    // A site layout that echoes what's typed, and records it in the site's
    // state when Enter ends the session.
    struct Echo {
        line: crate::input::LineInput,
        done: Arc<std::sync::Mutex<String>>,
    }

    impl super::SshLayout for Echo {
        fn draw(&mut self, frame: &mut ratatui::Frame) {
            let lead = ratatui::text::Span::raw(format!("$ {}", self.line.before_cursor())).width();
            frame.render_widget(
                ratatui::text::Line::from(format!("$ {}", self.line.text())),
                frame.area(),
            );
            frame.set_cursor_position((u16::try_from(lead).unwrap_or(0), 0));
        }

        fn key(&mut self, key: crate::input::Key) -> super::Step {
            if key == crate::input::Key::Enter {
                if let Ok(mut done) = self.done.lock() {
                    *done = self.line.text().to_owned();
                }
                return super::Step::Quit;
            }
            self.line.edit(key);
            super::Step::Stay
        }
    }

    // Through a real SSH session: the site's layout gets every key (`q` is
    // text, not quit; arrows edit), draws a cursor, and Quit ends the session.
    #[tokio::test]
    async fn a_site_layout_gets_the_keys_and_can_quit() -> TestResult {
        use russh::ChannelMsg;
        use russh::client;
        type Done = Arc<std::sync::Mutex<String>>;
        let done: Done = Arc::default();
        let extras = super::Extras {
            state: Arc::clone(&done),
            screens: Arc::new(Vec::new()),
            actions: Arc::new(Vec::new()),
            identity: None,
            link: None,
            layout: Some(Arc::new(|ctx: screen::ScreenContext<Done>| {
                let echo: Box<dyn super::SshLayout> = Box::new(Echo {
                    line: crate::input::LineInput::new(100),
                    done: ctx.state,
                });
                echo
            })),
        };
        let addr = serve_with(content(), extras).await?;
        let mut session =
            client::connect(Arc::new(client::Config::default()), addr, Client).await?;
        assert!(session.authenticate_none("visitor").await?.success());
        let mut channel = session.channel_open_session().await?;
        channel
            .request_pty(false, "xterm", 80, 24, 0, 0, &[])
            .await?;
        channel.request_shell(false).await?;
        // q, h, i, Left, !, Enter.
        for chunk in [&b"qhi"[..], b"\x1b[D", b"!", b"\r"] {
            channel.data_bytes(chunk.to_vec()).await?;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let mut out = Vec::new();
        let closed = tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(msg) = channel.wait().await {
                match msg {
                    ChannelMsg::Data { data } => out.extend_from_slice(&data),
                    ChannelMsg::Close | ChannelMsg::Eof => return,
                    _ => {}
                }
            }
        })
        .await;
        assert!(closed.is_ok(), "Quit ends the session");
        assert_eq!(*done.lock().map_err(|e| e.to_string())?, "qh!i");
        let out = String::from_utf8_lossy(&out);
        // Quitting shows the cursor too, so look only before the goodbye.
        let drawn = out.rsplit_once("\x1b[?25h\r\nBye.").map(|(drawn, _)| drawn);
        assert!(
            drawn.is_some_and(|d| d.contains("\x1b[?25h")),
            "the layout's cursor is shown: {out:?}"
        );
        Ok(())
    }

    struct Idle;

    impl super::SshLayout for Idle {
        fn draw(&mut self, _: &mut ratatui::Frame) {}

        fn key(&mut self, _: crate::input::Key) -> super::Step {
            super::Step::Stay
        }
    }

    // A key sent before the shell opens (so before the site's layout exists)
    // mustn't drive the default UI: here, Book's nav key would load its
    // screen.
    #[tokio::test]
    async fn keys_before_the_shell_dont_reach_the_default_ui() -> TestResult {
        use russh::client;
        use std::sync::atomic::{AtomicUsize, Ordering};
        type Loads = Arc<AtomicUsize>;
        let loads: Loads = Arc::default();
        let mut site_content = content();
        site_content.nav.push(NavLink {
            label: "Book".to_owned(),
            path: "/book".to_owned(),
            target: None,
        });
        let extras = super::Extras {
            state: Arc::clone(&loads),
            screens: Arc::new(vec![(
                "/book",
                screen::boxed(|ctx: screen::ScreenContext<Loads>| async move {
                    ctx.state.fetch_add(1, Ordering::Relaxed);
                    Ok::<_, String>(Text::from("book"))
                }),
            )]),
            actions: Arc::new(Vec::new()),
            identity: None,
            link: None,
            layout: Some(Arc::new(|_: screen::ScreenContext<Loads>| {
                let idle: Box<dyn super::SshLayout> = Box::new(Idle);
                idle
            })),
        };
        let addr = serve_with(site_content, extras).await?;
        let mut session =
            client::connect(Arc::new(client::Config::default()), addr, Client).await?;
        assert!(session.authenticate_none("visitor").await?.success());
        let channel = session.channel_open_session().await?;
        channel
            .request_pty(false, "xterm", 80, 24, 0, 0, &[])
            .await?;
        // Book's key is `o` (h, a, b are taken).
        channel.data_bytes(b"o".to_vec()).await?;
        tokio::time::sleep(Duration::from_millis(100)).await;
        channel.request_shell(false).await?;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(loads.load(Ordering::Relaxed), 0);
        Ok(())
    }

    // Through a real SSH session (the byte-level `data` handler and its key
    // decoder): sign in by key, open Book by its nav key, press `s`, and
    // type a message containing a `q` (a letter here, not quit) and a
    // character split across two packets; Enter sends it to the action.
    #[tokio::test]
    async fn signing_over_real_ssh_reaches_the_action() -> TestResult {
        // The site's state: where signatures are recorded. The screen,
        // the action and the lookup all get it, rather than capturing it.
        type Log = Arc<std::sync::Mutex<Vec<String>>>;
        use russh::client;
        use russh::keys::PrivateKeyWithHashAlg;
        let ada =
            russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519)?;
        let signed: Log = Arc::default();
        let mut site_content = content();
        site_content.nav.push(NavLink {
            label: "Book".to_owned(),
            path: "/book".to_owned(),
            target: None,
        });
        let extras = super::Extras {
            state: Arc::clone(&signed),
            screens: Arc::new(vec![(
                "/book",
                screen::boxed(|ctx: screen::ScreenContext<Log>| async move {
                    let count = ctx.state.lock().map_err(|e| e.to_string())?.len();
                    Ok::<_, String>(Text::from(format!("{count} signed")))
                }),
            )]),
            actions: Arc::new(vec![(
                "/book",
                screen::Action::new('s', "sign", "Message").signed_in(),
                screen::boxed_action(
                    |ctx: screen::ScreenContext<Log>, input: String| async move {
                        let by = ctx.user.unwrap_or_default();
                        ctx.state
                            .lock()
                            .map_err(|e| e.to_string())?
                            .push(format!("{by}: {input}"));
                        Ok::<_, String>(screen::Outcome::Done)
                    },
                ),
            )]),
            identity: Some(knows_only::<Log>(ada.public_key())?),
            link: None,
            layout: None,
        };
        let addr = serve_with(site_content, extras).await?;

        let mut session =
            client::connect(Arc::new(client::Config::default()), addr, Client).await?;
        let key = PrivateKeyWithHashAlg::new(Arc::new(ada), None);
        assert!(session.authenticate_publickey("ada", key).await?.success());
        let channel = session.channel_open_session().await?;
        channel
            .request_pty(false, "xterm", 80, 24, 0, 0, &[])
            .await?;
        channel.request_shell(false).await?;
        // Book's key is `o` (h, a, b are taken); `€` is split mid-character.
        for chunk in [&b"o"[..], b"s", b"hi q \xe2\x82", b"\xac!\r"] {
            channel.data_bytes(chunk.to_vec()).await?;
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        for _ in 0..40 {
            if !signed.lock().map_err(|e| e.to_string())?.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(*signed.lock().map_err(|e| e.to_string())?, ["ada: hi q €!"]);
        Ok(())
    }

    #[tokio::test]
    async fn without_ssh_identity_everyone_is_let_straight_in() -> TestResult {
        use russh::server::{Auth, Handler};
        let mut c = conn(Arc::new(Vec::new()));
        assert!(matches!(c.auth_none("x").await, Ok(Auth::Accept)));
        assert!(matches!(
            c.auth_publickey("x", &public_key()?).await,
            Ok(Auth::Accept)
        ));
        assert_eq!(c.user, None);
        Ok(())
    }

    // A conn with the Book screen open, offering a signed-in-only "sign"
    // action that refuses an empty message and records what it's sent.
    async fn signing_conn(signed: Arc<std::sync::Mutex<Vec<String>>>) -> Conn<()> {
        let mut c = conn(book_screens(false));
        let record = Arc::clone(&signed);
        c.actions = Arc::new(vec![(
            "/book",
            screen::Action::new('s', "sign", "Message").signed_in(),
            screen::boxed_action(move |ctx: screen::ScreenContext, input: String| {
                let record = Arc::clone(&record);
                async move {
                    if input.trim().is_empty() {
                        return Ok::<_, String>(screen::Outcome::Rejected("Add a message.".into()));
                    }
                    let by = ctx.user.unwrap_or_default();
                    record
                        .lock()
                        .map_err(|e| e.to_string())?
                        .push(format!("{by}: {input}"));
                    Ok(screen::Outcome::Done)
                }
            }),
        )]);
        c.handle_key(b'o');
        c.load_route().await;
        c
    }

    #[tokio::test]
    async fn a_signed_in_action_prompts_refuses_and_then_succeeds() -> TestResult {
        use crate::input::Key;
        let signed = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut c = signing_conn(Arc::clone(&signed)).await;

        // Anonymous: not offered, so `s` doesn't open it.
        assert!(c.route_actions().is_empty());
        assert!(!c.open_action('s'));

        c.user = Some("ada".to_owned());
        assert_eq!(c.route_actions().len(), 1);
        assert!(c.open_action('s'));

        // An empty message is refused; the prompt stays, with the message.
        c.handle_prompt_key(Key::Enter);
        c.submit().await;
        let prompt = c.prompt.as_ref().ok_or("prompt closed")?;
        assert_eq!(prompt.problem.as_deref(), Some("Add a message."));

        // `q` is a letter while typing; Enter sends it all.
        for ch in "quite good".chars() {
            c.handle_prompt_key(Key::Char(ch));
        }
        c.handle_prompt_key(Key::Enter);
        c.submit().await;
        assert!(c.prompt.is_none(), "done closes the prompt");
        assert_eq!(
            *signed.lock().map_err(|e| e.to_string())?,
            ["ada: quite good"]
        );
        assert_eq!(
            c.route_text,
            Text::from("entries, load 1"),
            "screen reloaded"
        );

        // Alt keys (readline habits like Alt-b) neither cancel nor type.
        c.open_action('s');
        c.handle_prompt_key(Key::Char('x'));
        c.handle_prompt_key(Key::Alt('b'));
        let prompt = c.prompt.as_ref().ok_or("Alt-b cancelled the prompt")?;
        assert_eq!(prompt.line.text(), "x");
        c.prompt = None;

        // Esc cancels without sending.
        c.open_action('s');
        c.handle_prompt_key(Key::Char('x'));
        c.handle_prompt_key(Key::Esc);
        assert!(c.prompt.is_none());
        assert_eq!(signed.lock().map_err(|e| e.to_string())?.len(), 1);
        Ok(())
    }

    #[test]
    fn the_prompt_fits_wide_characters_and_wraps_a_long_refusal() {
        let prompt = super::PromptView {
            label: "Message".to_owned(),
            text: "漢字".repeat(30),
            problem: Some(
                "That message is far too long to fit on one line of this narrow screen.".into(),
            ),
            anywhere: false,
        };
        // 20 columns: the line stays within them and keeps its cursor, though
        // each character takes two.
        let line = super::input_line(&prompt, 20);
        assert!(line.width() <= 20, "{line:?} is {} wide", line.width());
        assert!(line.to_string().ends_with("字_"), "{line}");

        let view = super::RouteView {
            prompt: Some(prompt),
            ..super::RouteView::default()
        };
        let c = conn(book_screens(false));
        let mut app = App::new(0);
        app.screen = Screen::Route(0);
        let mut term = Terminal::new(TestBackend::new(30, 12)).unwrap_or_else(|e| match e {});
        term.draw(|f| ui(f, &mut app, &c.content, &[], &view, None))
            .unwrap_or_else(|e| match e {});
        let screen = term.backend().to_string();
        assert!(
            screen.contains("narrow screen."),
            "refusal wrapped, not cut:\n{screen}"
        );
        assert!(screen.contains('_'), "cursor shown:\n{screen}");
    }

    #[tokio::test]
    async fn a_signed_in_visitor_sees_their_name_in_the_footer() {
        let mut c = conn(book_screens(false));
        c.user = Some("ada".to_owned());
        let mut term = Terminal::new(TestBackend::new(80, 6)).unwrap_or_else(|e| match e {});
        let screens = c.screen_paths();
        let user = c.user.as_deref();
        term.draw(|f| {
            ui(
                f,
                &mut c.app,
                &c.content,
                &screens,
                &super::RouteView::default(),
                user,
            );
        })
        .unwrap_or_else(|e| match e {});
        let screen = term.backend().to_string();
        assert!(screen.contains("ada  ·  [h]"), "{screen}");
    }

    #[test]
    fn a_route_footer_shows_actions_or_typing_keys() {
        let mut view = super::RouteView {
            actions: vec![('s', "sign")],
            ..super::RouteView::default()
        };
        assert_eq!(
            super::route_footer(&view),
            "[s] sign  [r] refresh  [h] home  [space] scroll  [q] quit"
        );
        view.prompt = Some(super::PromptView {
            label: "Message".to_owned(),
            text: "hi".to_owned(),
            problem: None,
            anywhere: false,
        });
        assert_eq!(super::route_footer(&view), "[enter] send  [esc] cancel");
    }

    #[test]
    fn a_route_with_a_screen_gets_a_nav_key() {
        let c = conn(book_screens(false));
        // Home, About, Blog take h, a, b; Book falls through to o.
        assert_eq!(
            nav_keys(&c.content.nav, &c.screen_paths()),
            vec![Some('h'), Some('a'), Some('b'), Some('o')]
        );
        let without = conn(Arc::new(Vec::new()));
        assert_eq!(nav_keys(&without.content.nav, &[]).last(), Some(&None));
    }

    #[tokio::test]
    async fn a_route_screen_opens_from_the_nav_and_reloads() {
        let mut c = conn(book_screens(false));
        assert!(c.handle_key(b'o'), "Book's key");
        assert!(matches!(c.app.screen, Screen::Route(0)));
        assert!(c.app.needs_load);
        c.load_route().await;
        assert_eq!(c.route_text, Text::from("entries, load 0"));

        assert!(!c.app.needs_load, "loading clears the request");

        // An `r` that arrives straight after a load queued up during it, so
        // it's dropped; one pressed a second or more later reloads.
        c.handle_key(b'r');
        assert!(!c.app.needs_load, "too soon after a load");
        c.loaded_at = std::time::Instant::now().checked_sub(std::time::Duration::from_secs(2));
        c.handle_key(b'r');
        assert!(c.app.needs_load, "r asks for a reload");
        c.load_route().await;
        assert_eq!(c.route_text, Text::from("entries, load 1"));

        assert!(c.handle_key(b'h'));
        assert!(matches!(c.app.screen, Screen::Doc(0)), "h goes home");
    }

    // A link that knows one code ("good"), and one key linked elsewhere
    // ("taken"); any other code is wrong.
    fn test_link() -> super::LinkFn<()> {
        Arc::new(|(), code: String, _| {
            Box::pin(async move {
                Ok(match code.as_str() {
                    "good" => super::Linked::Signed(crate::identity::Identified {
                        name: "ada".to_owned(),
                        account: Some(Arc::new(7_u32)),
                    }),
                    "taken" => super::Linked::Taken,
                    _ => super::Linked::WrongCode,
                })
            })
        })
    }

    // Typed into the open prompt, then Enter.
    async fn enter(c: &mut Conn<()>, text: &str) {
        use crate::input::Key;
        while c.prompt.as_ref().is_some_and(|p| !p.line.text().is_empty()) {
            c.handle_prompt_key(Key::Backspace);
        }
        for ch in text.chars() {
            c.handle_prompt_key(Key::Char(ch));
        }
        c.handle_prompt_key(Key::Enter);
        c.submit().await;
    }

    // An anonymous visitor who proved they hold an unlinked key is offered
    // linking it, on any screen; a right code signs the session in at once,
    // as the code's account.
    #[tokio::test]
    async fn an_unlinked_key_can_be_linked_and_signs_in() -> TestResult {
        use russh::server::{Auth, Handler};
        let mut c = conn(book_screens(false));
        c.identity = Some(crate::identity::boxed(|(), _: crate::SshKey| async {
            Ok::<_, String>(None)
        }));
        c.link = Some(test_link());
        assert_eq!(c.link_key(), None, "no key proved yet");
        let rejected = c.auth_publickey("x", &public_key()?).await;
        assert!(
            matches!(rejected, Ok(Auth::Reject { .. })),
            "still passed over"
        );
        let theirs = c.unlinked.clone().ok_or("the verified key isn't kept")?;
        // A second key doesn't replace the first.
        c.auth_publickey("x", &public_key()?).await?;
        assert_eq!(c.unlinked.as_ref(), Some(&theirs));

        // Offered on the home screen, which isn't a route.
        assert_eq!(c.link_key(), Some('l'));
        assert!(c.open_link('l'));
        enter(&mut c, "wrong").await;
        let problem = c.prompt.as_ref().and_then(|p| p.problem.clone());
        assert!(problem.is_some_and(|p| p.contains("isn't right")));
        enter(&mut c, "taken").await;
        let problem = c.prompt.as_ref().and_then(|p| p.problem.clone());
        assert!(problem.is_some_and(|p| p.contains("linked to an account already")));
        enter(&mut c, "good").await;
        assert!(c.prompt.is_none(), "linked closes the prompt");
        assert_eq!(c.user.as_deref(), Some("ada"));
        assert_eq!(c.context().account::<u32>(), Some(7));
        assert_eq!(c.link_key(), None, "signed in: no longer offered");
        Ok(())
    }

    // Wrong codes end the offer; and where `l` is taken, it's `+`.
    #[tokio::test]
    async fn too_many_wrong_codes_end_the_offer_and_l_gives_way() -> TestResult {
        let mut c = conn(book_screens(false));
        c.link = Some(test_link());
        c.unlinked = Some(crate::SshKey::from_public(&public_key()?)?);
        c.actions = Arc::new(vec![(
            "/book",
            screen::Action::new('l', "like", "Entry"),
            screen::boxed_action(|_, _| async { Ok::<_, String>(screen::Outcome::Done) }),
        )]);
        c.handle_key(b'o');
        assert_eq!(c.link_key(), Some('+'), "the route's own action keeps l");
        assert!(c.open_link('+'));
        for _ in 0..super::MAX_LINK_TRIES {
            enter(&mut c, "wrong").await;
        }
        let problem = c.prompt.as_ref().and_then(|p| p.problem.clone());
        assert_eq!(problem.as_deref(), Some(super::TOO_MANY_TRIES));
        enter(&mut c, "good").await;
        assert_eq!(c.user, None, "not even the right code, now");
        assert_eq!(c.link_key(), None);
        Ok(())
    }

    // Only an anonymous visitor is offered linking; at the root, a nav key
    // on `l` moves it to `+`, and a route using both has none; the prompt
    // names the key.
    #[test]
    fn the_offer_is_for_the_anonymous_on_a_free_key() -> TestResult {
        let mut c = conn(book_screens(false));
        c.link = Some(test_link());
        let key = crate::SshKey::from_public(&public_key()?)?;
        c.unlinked = Some(key.clone());
        assert_eq!(c.link_key(), Some('l'));
        c.user = Some("ada".to_owned());
        assert_eq!(c.link_key(), None, "signed in by another key: not offered");
        c.user = None;

        let mut content = content();
        content.nav.push(NavLink {
            label: "Log".to_owned(),
            path: "/log".to_owned(),
            target: Some(Target::Doc(1)),
        });
        c.content = Arc::new(content);
        assert_eq!(c.link_key(), Some('+'), "the root's nav keeps l");

        let done = || screen::boxed_action(|_, _| async { Ok::<_, String>(screen::Outcome::Done) });
        c.actions = Arc::new(vec![
            ("/book", screen::Action::new('l', "like", "Entry"), done()),
            ("/book", screen::Action::new('+', "add", "Entry"), done()),
        ]);
        c.app.open_route(0);
        assert_eq!(c.link_key(), None, "a route using both");

        c.app.go_home();
        assert!(c.open_link('+'));
        for ch in "ABCD-EFGH-JKMN".chars() {
            c.handle_prompt_key(crate::input::Key::Char(ch));
        }
        // At 80 columns, the usual terminal, both show.
        let mut term = Terminal::new(TestBackend::new(80, 8)).unwrap_or_else(|e| match e {});
        let (route, screens) = (c.route_view(), c.screen_paths());
        let content = Arc::clone(&c.content);
        term.draw(|f| ui(f, &mut c.app, &content, &screens, &route, None))
            .unwrap_or_else(|e| match e {});
        let screen = term.backend().to_string();
        assert!(
            screen.contains(key.fingerprint()),
            "the prompt names the key: {screen}"
        );
        assert!(
            screen.contains("ABCD-EFGH-JKMN"),
            "and the code typed shows: {screen}"
        );
        Ok(())
    }

    // The offer is in the footer; its prompt shows on a content screen.
    #[test]
    fn the_link_offer_and_prompt_draw_on_any_screen() {
        let mut c = conn(book_screens(false));
        let draw = |c: &mut Conn<()>, route: &super::RouteView| {
            let mut term = Terminal::new(TestBackend::new(80, 8)).unwrap_or_else(|e| match e {});
            let (content, screens) = (c.content.as_ref(), c.screen_paths());
            term.draw(|f| ui(f, &mut c.app, content, &screens, route, None))
                .unwrap_or_else(|e| match e {});
            term.backend().to_string()
        };
        let offer = super::RouteView {
            link_key: Some('l'),
            ..super::RouteView::default()
        };
        let screen = draw(&mut c, &offer);
        assert!(screen.contains("[l]\u{a0}link this key"), "{screen}");
        let prompt = super::RouteView {
            prompt: Some(super::PromptView {
                label: super::LINK_PROMPT.to_owned(),
                text: "ABCD".to_owned(),
                problem: None,
                anywhere: true,
            }),
            ..super::RouteView::default()
        };
        let screen = draw(&mut c, &prompt);
        assert!(
            screen.contains("ABCD") && screen.contains("[enter]"),
            "{screen}"
        );
    }

    #[tokio::test]
    async fn a_route_screen_draws_its_text_and_footer() {
        let mut c = conn(book_screens(false));
        c.handle_key(b'o');
        c.load_route().await;
        let mut term = Terminal::new(TestBackend::new(60, 8)).unwrap_or_else(|e| match e {});
        let route = super::RouteView {
            text: c.route_text.clone(),
            ..super::RouteView::default()
        };
        let (content, screens) = (c.content.as_ref(), c.screen_paths());
        term.draw(|f| ui(f, &mut c.app, content, &screens, &route, None))
            .unwrap_or_else(|e| match e {});
        let screen = term.backend().to_string();
        assert!(screen.contains("entries, load 0"), "{screen}");
        assert!(screen.contains("[r]\u{a0}refresh"), "{screen}");
    }

    #[tokio::test]
    async fn a_failing_route_screen_shows_a_message() {
        let mut c = conn(book_screens(true));
        c.handle_key(b'o');
        c.load_route().await;
        let shown: String = c.route_text.lines.iter().map(ToString::to_string).collect();
        assert!(shown.contains("can't be reached right now"), "{shown}");
    }

    #[test]
    fn route_nav_entries_get_no_key() {
        // Book is a registered route: no SSH screen, so no key, and Blog
        // still gets 'b' rather than falling through.
        let mut links = nav(&["Home", "Book", "Blog"]);
        if let Some(book) = links.get_mut(1) {
            book.target = None;
        }
        assert_eq!(nav_keys(&links, &[]), vec![Some('h'), None, Some('b')]);
        assert_eq!(
            nav_footer(&links, &[]),
            "[h] home  [b] blog  [space] scroll  [q] quit"
        );
    }

    #[test]
    fn digit_offset_maps_slots() {
        assert_eq!(digit_offset(b'1'), Some(0));
        assert_eq!(digit_offset(b'9'), Some(8));
        assert_eq!(digit_offset(b'0'), Some(9), "'0' is the tenth slot");
        assert_eq!(digit_offset(b'a'), None);
    }

    #[test]
    fn screen_transitions_reset_scroll_and_keep_list_page() {
        let mut app = App::new(0);
        app.view.scroll = 4;
        app.list_page = 3;
        app.open(Target::Listing(1));
        assert!(matches!(app.screen, Screen::Listing(1)));
        assert_eq!(
            (app.view.scroll, app.list_page),
            (0, 0),
            "listing entered fresh"
        );

        app.list_page = 1;
        app.view.scroll = 2;
        app.open(Target::Doc(3));
        assert!(matches!(app.screen, Screen::Doc(3)));
        assert_eq!(app.view.scroll, 0);
        app.back_to_listing(1);
        assert_eq!(app.list_page, 1, "back keeps the page we came from");

        // Back into a different listing than the page belonged to: first page.
        app.back_to_listing(2);
        assert!(matches!(app.screen, Screen::Listing(2)));
        assert_eq!(app.list_page, 0, "stale page from another listing reset");

        app.go_home();
        assert!(matches!(app.screen, Screen::Doc(0)));
    }

    #[test]
    fn list_pagination_clamps_to_entry_count() {
        let mut app = App::new(0);
        // 12 entries => two pages (0 and 1); can't advance past the last.
        app.next_list_page(12);
        assert_eq!(app.list_page, 1);
        app.next_list_page(12);
        assert_eq!(app.list_page, 1, "no page beyond the last");
        app.prev_list_page();
        assert_eq!(app.list_page, 0);
        app.prev_list_page();
        assert_eq!(app.list_page, 0, "no page before the first");

        // Paging starts the new page at its top.
        app.view.scroll = 5;
        app.next_list_page(12);
        assert_eq!((app.list_page, app.view.scroll), (1, 0));
        app.view.scroll = 5;
        app.prev_list_page();
        assert_eq!((app.list_page, app.view.scroll), (0, 0));
    }

    #[test]
    fn listing_empty_state() {
        let empty = listing(0, None);
        let body = listing_text(&empty, Some(0), &content());
        assert!(body.contains("Nothing here yet"), "empty body message");
        assert!(!body.contains("Page 1"), "no page counter when empty");
        assert_eq!(
            listing_footer(&empty, 0),
            "[↑↓] scroll  [h] home  [q] quit",
            "no open/paging/back hints when empty at the top level"
        );
        assert!(listing_footer(&listing(0, Some(0)), 0).contains("[b] back"));
    }

    #[test]
    fn listing_numbers_current_page() {
        let l = listing(12, None);
        let page0 = listing_text(&l, Some(0), &content());
        assert!(page0.starts_with("Blog"), "titled when there's no intro");
        assert!(page0.contains("Page 1/2"), "header shows position");
        assert!(
            page0.contains("1. Post 0  (2025-01-01)"),
            "first slot is 1, dated"
        );
        assert!(page0.contains("0. Post 9"), "tenth slot is 0");
        assert!(!page0.contains("Post 10"), "page 1 stops at ten entries");

        let page1 = listing_text(&l, Some(1), &content());
        assert!(page1.contains("Page 2/2"));
        assert!(
            page1.contains("1. Post 10"),
            "second page continues numbering at 1"
        );
    }

    #[test]
    fn scroll_clamps_to_content() {
        let mut app = App::new(0);
        app.view.height = 10;
        app.view.lines = 15; // max scroll = 5
        app.view.scroll_down(10);
        assert_eq!(app.view.scroll, 5, "clamped to content, not past the end");
        app.view.scroll_up(2);
        assert_eq!(app.view.scroll, 3);
        app.view.scroll_up(99);
        assert_eq!(app.view.scroll, 0, "clamped at the top");
    }

    // Text content, one string per line (styles dropped).
    fn plain(text: &ratatui::text::Text) -> Vec<String> {
        text.lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn doc_text_shows_date_when_present() {
        let c = content();
        let dated = doc_text(&doc("Hello", "Body.", Some("2025-06-01"), None), &c);
        assert_eq!(plain(&dated), ["2025-06-01", "", "Body."]);
        assert_eq!(
            plain(&doc_text(&doc("Hello", "Body.", None, None), &c)),
            ["Body."]
        );
    }

    #[test]
    fn post_text_template_styles_title_without_repeating_it() {
        let mut post = doc("Hello", "# Hello\n\nBody.", Some("2025-06-01"), None);
        post.layout = Some("post".to_owned());
        let text = doc_text(&post, &content());
        assert_eq!(plain(&text), ["Hello", "2025-06-01", "", "Body."]);
        let title_style = text.lines.first().map(|l| l.style);
        assert!(
            title_style.is_some_and(|s| s.add_modifier.contains(ratatui::style::Modifier::BOLD)),
            "title is bold"
        );
    }

    #[test]
    fn ui_renders_every_screen_without_panicking() {
        let c = content();
        // Each screen, at a normal and a degenerate size: layout math must not
        // panic (a clippy-denied subtraction underflow would surface here).
        for screen in [Screen::Doc(0), Screen::Listing(0), Screen::Doc(2)] {
            for (w, h) in [(60, 20), (1, 1)] {
                let mut app = App::new(0);
                app.screen = screen;
                // TestBackend is infallible, so `match e {}` discharges the Result.
                let mut term = Terminal::new(TestBackend::new(w, h)).unwrap_or_else(|e| match e {});
                term.draw(|f| ui(f, &mut app, &c, &[], &super::RouteView::default(), None))
                    .unwrap_or_else(|e| match e {});
            }
        }
    }

    // A footer wider than the terminal wraps instead of clipping: the last
    // hint must still be on screen, with no "[k]" split from its label.
    #[test]
    fn footer_wraps_on_narrow_terminal() {
        let c = Content {
            docs: vec![doc("Home", "", None, None)],
            listings: vec![],
            nav: nav(&["Home", "About", "Projects", "Contact"]),
            home: Some(0),
            layouts: crate::layouts::Layouts::default(),
            assets: crate::assets::Assets::default(),
            htmx: false,
        };
        let mut app = App::new(0);
        let mut term = Terminal::new(TestBackend::new(40, 10)).unwrap_or_else(|e| match e {});
        term.draw(|f| ui(f, &mut app, &c, &[], &super::RouteView::default(), None))
            .unwrap_or_else(|e| match e {});
        let screen = term.backend().to_string();
        assert!(
            screen.contains("quit"),
            "last hint visible after wrapping:\n{screen}"
        );
        assert!(
            screen.contains("[p]\u{a0}projects"),
            "key stays glued to its label"
        );
    }

    // Regression: the real CrosstermBackend render path (raw CLEAR + hide_cursor
    // + draw over a Fixed viewport) must succeed and emit content. Terminal::clear()
    // used to be here and errored with ENXIO on a headless server, killing the
    // session before anything rendered. Also checks a listing renders entries.
    #[test]
    fn crossterm_backend_renders_content() -> Result<(), russh::Error> {
        use ratatui::backend::CrosstermBackend;
        use ratatui::layout::Rect;
        use ratatui::{TerminalOptions, Viewport};

        let c = content();
        let mut app = App::new(0);
        app.screen = Screen::Listing(0);
        let mut term = Terminal::with_options(
            CrosstermBackend::new(Vec::new()),
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, 0, 80, 24)),
            },
        )?;
        term.hide_cursor()?;
        term.backend_mut().writer_mut().extend_from_slice(CLEAR);
        term.draw(|f| ui(f, &mut app, &c, &[], &super::RouteView::default(), None))?;

        // Note: ratatui's cell-diff skips space cells matching the empty
        // baseline, so a cursor move can split "Post 0" in the raw ANSI —
        // assert on single-token words, which stay contiguous.
        let ansi = String::from_utf8_lossy(term.backend_mut().writer_mut());
        assert!(ansi.contains("\x1b[2J"), "clears the client screen");
        assert!(ansi.contains("Blog"), "listing header rendered");
        assert!(ansi.contains("Post"), "an entry rendered");
        assert!(ansi.contains("open"), "listing footer hint rendered");
        Ok(())
    }

    // A client claiming someone else's public key without its private half,
    // over real SSH: it never becomes the key the visitor would link.
    #[derive(Debug)]
    struct ForgeErr;
    impl From<russh::SendError> for ForgeErr {
        fn from(_: russh::SendError) -> Self {
            Self
        }
    }
    // Signs with the attacker's own key (or garbage) while claiming the victim's.
    struct Forger(Option<russh::keys::PrivateKey>);
    impl russh::Signer for Forger {
        type Error = ForgeErr;
        fn auth_sign(
            &mut self,
            _key: &russh::keys::agent::AgentIdentity,
            _hash_alg: Option<russh::keys::HashAlg>,
            mut to_sign: Vec<u8>,
        ) -> impl std::future::Future<Output = Result<Vec<u8>, Self::Error>> + Send {
            use russh::keys::ssh_encoding::Encode;
            // The attacker's own signature, or a garbage one.
            let garbage = || {
                let mut b = Vec::new();
                let encoded = "ssh-ed25519"
                    .encode(&mut b)
                    .and_then(|()| [0u8; 64].as_slice().encode(&mut b));
                encoded.map(|()| b).map_err(|_| ForgeErr)
            };
            let theirs = |k| {
                russh::keys::signature::Signer::<russh::keys::ssh_key::Signature>::try_sign(
                    k, &to_sign,
                )
                .map_err(|_| ForgeErr)
                .and_then(|sig| sig.encode_vec().map_err(|_| ForgeErr))
            };
            let blob = self.0.as_ref().map_or_else(garbage, theirs);
            let signed = blob.and_then(|blob| {
                blob.as_slice().encode(&mut to_sign).map_err(|_| ForgeErr)?;
                Ok(to_sign)
            });
            async move { signed }
        }
    }

    // Who's connecting with the victim's public key: its holder, or a
    // forger signing with garbage or their own key.
    enum Claim {
        Holder,
        Forged(Option<Box<russh::keys::PrivateKey>>),
    }

    async fn link_attempt(claim: Claim) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        use russh::client::{self, KeyboardInteractiveAuthResponse};
        use russh::keys::PrivateKeyWithHashAlg;
        let victim =
            russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519)?;
        let nobody = public_key()?;
        let recorded: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let rec = Arc::clone(&recorded);
        let link: super::LinkFn<()> = Arc::new(move |(), code: String, key: crate::SshKey| {
            let rec = Arc::clone(&rec);
            Box::pin(async move {
                if let Ok(mut r) = rec.lock() {
                    r.push(format!("{code} {}", key.openssh()));
                }
                Ok(super::Linked::Signed(crate::identity::Identified {
                    name: "mallory".to_owned(),
                    account: None,
                }))
            })
        });
        let extras = super::Extras {
            state: (),
            screens: Arc::new(Vec::new()),
            actions: Arc::new(Vec::new()),
            identity: Some(knows_only(&nobody)?),
            link: Some(link),
            layout: None,
        };
        let addr = serve_with(content(), extras).await?;
        let mut session =
            client::connect(Arc::new(client::Config::default()), addr, Client).await?;
        assert!(!session.authenticate_none("v").await?.success());
        let res = match claim {
            Claim::Forged(attacker) => session
                .authenticate_publickey_with(
                    "v",
                    victim.public_key().clone(),
                    None,
                    &mut Forger(attacker.map(|key| *key)),
                )
                .await
                .map_err(|_| "forger err")?,
            Claim::Holder => {
                session
                    .authenticate_publickey(
                        "v",
                        PrivateKeyWithHashAlg::new(Arc::new(victim.clone()), None),
                    )
                    .await?
            }
        };
        assert!(!res.success());
        let kbd = session
            .authenticate_keyboard_interactive_start("v", None)
            .await?;
        assert!(matches!(kbd, KeyboardInteractiveAuthResponse::Success));
        let channel = session.channel_open_session().await?;
        channel
            .request_pty(false, "xterm", 80, 24, 0, 0, &[])
            .await?;
        channel.request_shell(false).await?;
        for chunk in [&b"l"[..], b"good\r"] {
            channel.data_bytes(chunk.to_vec()).await?;
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let got = recorded.lock().map_err(|e| e.to_string())?.clone();
        let victim_ossh = crate::SshKey::from_public(victim.public_key())?
            .openssh()
            .to_owned();
        assert!(got.iter().all(|g| g.ends_with(&victim_ossh)));
        Ok(got)
    }

    #[tokio::test]
    async fn only_a_key_its_visitor_holds_can_be_linked() -> TestResult {
        let honest = link_attempt(Claim::Holder).await?;
        assert_eq!(
            honest.len(),
            1,
            "control: the real holder links: {honest:?}"
        );
        let garbage = link_attempt(Claim::Forged(None)).await?;
        assert!(garbage.is_empty(), "garbage signature: {garbage:?}");
        let attacker =
            russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519)?;
        let wrong = link_attempt(Claim::Forged(Some(Box::new(attacker)))).await?;
        assert!(wrong.is_empty(), "attacker's own signature: {wrong:?}");
        Ok(())
    }
}
