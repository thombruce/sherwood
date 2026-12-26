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
use std::time::Duration;

use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Alignment, Constraint, Flex, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::Text;
use ratatui::widgets::{Paragraph, Wrap};
use ratatui::{Frame, TerminalOptions, Viewport};
use russh::keys::{PrivateKey, ssh_key};
use russh::server::ChannelOpenHandle;
use russh::server::{Auth, Config, Handler, Msg, Server, Session};
use russh::{Channel, ChannelId, MethodKind, MethodSet, Pty};

use crate::content::{Content, Doc, Listing, NavLink, Target};
use crate::identity::{self, IdentityFn};
use crate::layouts;
use crate::markdown;
use crate::screen::{self, ScreenFn};

// The site's route screens, by path, shared by every connection.
pub type Screens = Arc<Vec<(&'static str, ScreenFn)>>;

// Clear the screen and home the cursor (erase display, cursor to top-left).
const CLEAR: &[u8] = b"\x1b[2J\x1b[H";

pub async fn serve(
    addr: SocketAddr,
    host_key_pem: Option<&str>,
    content: Arc<Content>,
    screens: Screens,
    identity: Option<IdentityFn>,
) -> std::io::Result<()> {
    let config = Arc::new(config(host_key(host_key_pem)?, identity.is_some()));

    // Bind first so "listening" is only logged once it's true.
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!("ssh listening on {addr}");
    let mut server = AppServer {
        content,
        screens,
        identity,
    };
    server.run_on_socket(config, &listener).await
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

struct AppServer {
    content: Arc<Content>,
    screens: Screens,
    identity: Option<IdentityFn>,
}

impl Server for AppServer {
    type Handler = Conn;

    fn new_client(&mut self, _peer: Option<SocketAddr>) -> Conn {
        Conn {
            content: self.content.clone(),
            screens: Arc::clone(&self.screens),
            identity: self.identity.clone(),
            user: None,
            route_text: Text::default(),
            loaded_at: None,
            size: (80, 24),
            term: None,
            app: App::new(self.content.home.unwrap_or(0)),
        }
    }
}

// The ANSI-emitting backend: ratatui writes escape sequences into a Vec, which
// `Conn::render` drains and sends over the SSH channel after each draw.
type Term = Terminal<CrosstermBackend<Vec<u8>>>;

struct Conn {
    content: Arc<Content>,
    screens: Screens,
    // The site's key lookup, if it has one, and who it found.
    identity: Option<IdentityFn>,
    user: Option<String>,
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

// What a root nav key opens.
#[derive(Clone, Copy)]
enum Open {
    Content(Target),
    Route(usize),
}

// UI state, kept separate from the SSH plumbing so its navigation logic is
// testable without a live session. `content_h`/`content_lines` are recorded on
// each render so key handling can page/clamp scrolling against the real layout.
struct App {
    screen: Screen,
    home: usize,
    list_page: usize,
    list_of: usize,
    scroll: u16,
    content_h: u16,
    content_lines: u16,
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
            scroll: 0,
            content_h: 0,
            content_lines: 0,
            needs_load: false,
        }
    }

    // Open a route screen; its text loads before the next draw.
    const fn open_route(&mut self, idx: usize) {
        self.screen = Screen::Route(idx);
        self.scroll = 0;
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
        self.scroll = 0;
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
        self.scroll = 0;
    }

    const fn go_home(&mut self) {
        self.open(Target::Doc(self.home));
    }

    // Paging starts the new list page at its top: entries with detail lines
    // (e.g. `projects`) can make a page taller than the screen.
    const fn next_list_page(&mut self, entry_count: usize) {
        if self.list_page.saturating_add(1).saturating_mul(PAGE_SIZE) < entry_count {
            self.list_page = self.list_page.saturating_add(1);
            self.scroll = 0;
        }
    }

    const fn prev_list_page(&mut self) {
        self.list_page = self.list_page.saturating_sub(1);
        self.scroll = 0;
    }

    fn scroll_down(&mut self, step: u16) {
        let max = self.content_lines.saturating_sub(self.content_h);
        self.scroll = self.scroll.saturating_add(step).min(max);
    }

    const fn scroll_up(&mut self, step: u16) {
        self.scroll = self.scroll.saturating_sub(step);
    }
}

impl Handler for Conn {
    type Error = russh::Error;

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
        match identity::identify(lookup, key).await {
            Some(name) => {
                self.user = Some(name);
                Ok(Auth::Accept)
            }
            None => Ok(keys_then_anonymous()),
        }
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
        self.size = (dim(col_width), dim(row_height));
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
        self.size = (dim(col_width), dim(row_height));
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
        self.render(channel, session)?;
        Ok(())
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let mut dirty = false;
        let mut i = 0;
        while let Some(&b) = data.get(i) {
            // A page's worth of scroll, for space / PageUp / PageDown.
            let page = self.app.content_h.max(1);
            match b {
                // q, Q, Ctrl-C, Ctrl-D quit.
                b'q' | b'Q' | 3 | 4 => {
                    // Show the cursor again before leaving.
                    session.data(channel, b"\x1b[?25h\r\nBye.\r\n".to_vec())?;
                    session.close(channel)?;
                    return Ok(());
                }
                // CSI escape sequences: arrows (ESC [ A/B scroll a line) and
                // PageUp/Down (ESC [ 5~/6~ scroll a page). Scrolling applies on
                // every screen; a lone ESC (no `[`) falls through to handle_key.
                // Any other CSI is consumed whole up to its final byte, so its
                // tail can't leak back in as keystrokes (e.g. Right arrow's `C`
                // being read as a nav key).
                // ponytail: a sequence split across TCP reads is still dropped;
                // add a carry-over buffer for a partial ESC tail if it bites.
                0x1b if data.get(i.saturating_add(1)) == Some(&b'[') => {
                    match data.get(i.saturating_add(2)) {
                        Some(b'A') => self.app.scroll_up(1),
                        Some(b'B') => self.app.scroll_down(1),
                        Some(b'5') if data.get(i.saturating_add(3)) == Some(&b'~') => {
                            self.app.scroll_up(page);
                            i = i.saturating_add(4);
                            dirty = true;
                            continue;
                        }
                        Some(b'6') if data.get(i.saturating_add(3)) == Some(&b'~') => {
                            self.app.scroll_down(page);
                            i = i.saturating_add(4);
                            dirty = true;
                            continue;
                        }
                        // Unrecognized: skip params/intermediates (0x20..=0x3f)
                        // to the final byte (0x40..=0x7e) and consume through it.
                        _ => {
                            i = csi_end(data, i);
                            continue;
                        }
                    }
                    i = i.saturating_add(3);
                    dirty = true;
                }
                // Everything else is screen-specific (nav keys, digits, paging).
                _ => {
                    if self.handle_key(b) {
                        dirty = true;
                    }
                    i = i.saturating_add(1);
                }
            }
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

impl Conn {
    // Load the open route screen's text from the site.
    async fn load_route(&mut self) {
        self.app.needs_load = false;
        let Screen::Route(idx) = self.app.screen else {
            return;
        };
        if let Some((path, screen)) = self.screens.get(idx) {
            let (content, user) = (Arc::clone(&self.content), self.user.clone());
            self.route_text = screen::load(screen, path, content, user).await;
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

    // Draw the UI and flush the accumulated ANSI down the channel.
    fn render(&mut self, channel: ChannelId, session: &mut Session) -> Result<(), russh::Error> {
        let Some(term) = self.term.as_mut() else {
            return Ok(());
        };
        let app = &mut self.app;
        let content = self.content.as_ref();
        let (screens, route_text) = (self.screens.as_slice(), &self.route_text);
        term.draw(|f| ui(f, app, content, screens, route_text))?;
        let buf = std::mem::take(term.backend_mut().writer_mut());
        if !buf.is_empty() {
            session.data(channel, buf)?;
        }
        Ok(())
    }

    // Handle one non-escape byte, dispatched by the current screen. Returns
    // whether it changed anything (so the caller knows to redraw). Space pages
    // docs down; other keys are screen-specific.
    fn handle_key(&mut self, b: u8) -> bool {
        let step = self.app.content_h.max(1);
        match self.app.screen {
            Screen::Doc(idx) => {
                let parent = self.content.docs.get(idx).and_then(|d| d.parent);
                match (b, parent) {
                    (b' ', _) => self.app.scroll_down(step),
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
                b' ' => self.app.scroll_down(step),
                b'r' => self.reload(),
                b'h' | b'b' | 0x1b => self.app.go_home(),
                _ => return false,
            },
        }
        true
    }

    // Resolve a nav key to the doc, listing or route screen it opens.
    fn nav_key_target(&self, key: char) -> Option<Open> {
        let screens = self.screens.as_slice();
        let idx = nav_keys(&self.content.nav, screens)
            .iter()
            .position(|k| *k == Some(key))?;
        let link = self.content.nav.get(idx)?;
        link.target
            .map(Open::Content)
            .or_else(|| screen_index(screens, &link.path).map(Open::Route))
    }
}

// Given `start` at the ESC of a `ESC [ …` sequence, return the index just past
// the sequence's final byte. CSI params/intermediates are 0x20..=0x3f; the final
// byte is 0x40..=0x7e. If the chunk ends mid-sequence, returns the end (drop it).
fn csi_end(data: &[u8], start: usize) -> usize {
    let mut j = start.saturating_add(2); // skip ESC and '['
    while matches!(data.get(j), Some(0x20..=0x3f)) {
        j = j.saturating_add(1);
    }
    // j is at the final byte (or past the chunk); consume through it.
    j.saturating_add(1)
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
// MAX_DIM caps a single terminal's buffers at ~2*500*500 cells.
fn dim(v: u32) -> u16 {
    const MAX_DIM: u16 = 500;
    // Values above u16::MAX saturate, then clamp bounds them into [1, MAX_DIM].
    u16::try_from(v).unwrap_or(u16::MAX).clamp(1, MAX_DIM)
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

// Max reading-column width; the column is centered when the terminal is wider.
const CONTENT_WIDTH: u16 = 80;

// Max footer height; past this the footer clips rather than squeeze the body.
const MAX_FOOTER_LINES: u16 = 3;

fn ui(
    frame: &mut Frame,
    app: &mut App,
    content: &Content,
    screens: &[(&'static str, ScreenFn)],
    route_text: &Text<'static>,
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
        Screen::Route(_) => (
            route_text.clone(),
            "[r] refresh  [h] home  [space] scroll  [q] quit".to_owned(),
        ),
        Screen::Listing(idx) => content
            .listings
            .get(idx)
            .map(|l| {
                (
                    Text::from(listing_text(l, app.list_page, content)),
                    listing_footer(l, app.list_page),
                )
            })
            .unwrap_or_default(),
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
    let [main, foot] =
        Layout::vertical([Constraint::Min(1), Constraint::Length(foot_h)]).areas(frame.area());
    // Only the body is held to a centered max-width reading column.
    let [body] = Layout::horizontal([Constraint::Max(CONTENT_WIDTH)])
        .flex(Flex::Center)
        .areas(main);

    let paragraph = Paragraph::new(text).wrap(Wrap { trim: false });
    let lines = u16::try_from(paragraph.line_count(body.width)).unwrap_or(u16::MAX);

    // Record layout for the next key event and clamp scroll to the content.
    app.content_h = body.height;
    app.content_lines = lines;
    app.scroll = app.scroll.min(lines.saturating_sub(body.height));

    // Body left-aligned (centered prose reads badly); footer centered.
    frame.render_widget(paragraph.scroll((app.scroll, 0)), body);
    frame.render_widget(footer, foot);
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
fn screen_index(screens: &[(&'static str, ScreenFn)], path: &str) -> Option<usize> {
    screens.iter().position(|(p, _)| *p == path)
}

// Nav keys, aligned with the content's nav entries. A registered route gets a
// key only if it has a terminal screen (`Site::screen`); otherwise it stays
// out of the footer.
fn nav_keys(nav: &[NavLink], screens: &[(&'static str, ScreenFn)]) -> Vec<Option<char>> {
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
fn nav_footer(nav: &[NavLink], screens: &[(&'static str, ScreenFn)]) -> String {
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
fn doc_footer(doc: &Doc, content: &Content, screens: &[(&'static str, ScreenFn)]) -> String {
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
// entries, with a page counter when there's more than one page. The listing's
// layout may add detail lines under each entry (see layouts/).
fn listing_text(listing: &Listing, list_page: usize, content: &Content) -> String {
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
    if total_pages > 1 {
        let _ = writeln!(out, "Page {}/{total_pages}\n", list_page.saturating_add(1));
    }
    let start = list_page.saturating_mul(PAGE_SIZE);
    for (i, entry) in listing
        .entries
        .iter()
        .skip(start)
        .take(PAGE_SIZE)
        .enumerate()
    {
        // Slot labels are 1-9 then 0 for the tenth, matching digit_offset.
        let slot = if i == 9 { 0 } else { i.saturating_add(1) };
        let _ = write!(out, "  {slot}. {}", entry.title);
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
    use super::{
        App, CLEAR, Conn, Content, Doc, Listing, NavLink, Screen, Screens, Target, Text, csi_end,
        digit_offset, dim, listing_footer, listing_text, nav_footer, nav_keys, ui,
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
        }
    }

    #[test]
    fn dim_clamps_hostile_sizes() {
        // A client-controlled huge dimension must be bounded, or ratatui's
        // eager width*height buffer allocation OOMs the process.
        assert_eq!(dim(0), 1, "zero floored to 1 cell");
        assert_eq!(dim(80), 80, "normal size passes through");
        assert_eq!(dim(u32::MAX), 500, "hostile size capped at MAX_DIM");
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
    fn book_screens(fail: bool) -> Screens {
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
    fn conn(screens: Screens) -> Conn {
        let mut c = content();
        c.nav.push(NavLink {
            label: "Book".to_owned(),
            path: "/book".to_owned(),
            target: None,
        });
        Conn {
            content: Arc::new(c),
            screens,
            identity: None,
            user: None,
            route_text: Text::default(),
            loaded_at: None,
            size: (80, 24),
            term: None,
            app: App::new(0),
        }
    }

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    // A fresh public key.
    fn public_key() -> Result<russh::keys::PublicKey, russh::keys::ssh_key::Error> {
        russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519)
            .map(|k| k.public_key().clone())
    }

    #[tokio::test]
    async fn ssh_identity_signs_in_a_linked_key_and_lets_others_in_anonymously() -> TestResult {
        use russh::server::{Auth, Handler};
        let ada = public_key()?;
        let linked = crate::identity::SshKey::from_public(&ada)?
            .openssh()
            .to_owned();
        // The screen shows who it was opened by.
        let screens: Screens = Arc::new(vec![(
            "/book",
            screen::boxed(|ctx: screen::ScreenContext| async move {
                Ok::<_, String>(Text::from(ctx.user.unwrap_or_else(|| "anonymous".into())))
            }),
        )]);
        let mut c = conn(screens);
        c.identity = Some(crate::identity::boxed(move |key: crate::SshKey| {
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

    // A real server on a free local port, run through russh with `config`,
    // whose identity lookup knows only `linked`.
    async fn serve_identified(
        linked: &russh::keys::PublicKey,
    ) -> Result<std::net::SocketAddr, Box<dyn std::error::Error>> {
        use russh::server::Server;
        let linked = crate::identity::SshKey::from_public(linked)?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let mut server = super::AppServer {
            content: Arc::new(content()),
            screens: Arc::new(Vec::new()),
            identity: Some(crate::identity::boxed(move |key: crate::SshKey| {
                let known = key == linked;
                async move { Ok::<_, String>(known.then(|| "ada".to_owned())) }
            })),
        };
        let host_key =
            russh::keys::PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519)?;
        let config = Arc::new(super::config(host_key, true));
        tokio::spawn(async move { server.run_on_socket(config, &listener).await });
        Ok(addr)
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

    #[test]
    fn a_route_with_a_screen_gets_a_nav_key() {
        let c = conn(book_screens(false));
        // Home, About, Blog take h, a, b; Book falls through to o.
        assert_eq!(
            nav_keys(&c.content.nav, c.screens.as_slice()),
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

    #[tokio::test]
    async fn a_route_screen_draws_its_text_and_footer() {
        let mut c = conn(book_screens(false));
        c.handle_key(b'o');
        c.load_route().await;
        let mut term = Terminal::new(TestBackend::new(60, 8)).unwrap_or_else(|e| match e {});
        let (content, screens, text) = (c.content.as_ref(), c.screens.as_slice(), &c.route_text);
        term.draw(|f| ui(f, &mut c.app, content, screens, text))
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
    fn csi_end_consumes_whole_sequences() {
        // Right arrow ESC[C: final byte at index 2, consumed through it.
        assert_eq!(csi_end(b"\x1b[C", 0), 3);
        // Delete ESC[3~: one param then '~' final.
        assert_eq!(csi_end(b"\x1b[3~", 0), 4);
        // Modified ESC[5;2~: params '5' ';' '2' then '~'.
        assert_eq!(csi_end(b"\x1b[5;2~", 0), 6);
        // Truncated (no final byte in the chunk) consumes to the end.
        assert_eq!(csi_end(b"\x1b[3", 0), 4);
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
        app.scroll = 4;
        app.list_page = 3;
        app.open(Target::Listing(1));
        assert!(matches!(app.screen, Screen::Listing(1)));
        assert_eq!((app.scroll, app.list_page), (0, 0), "listing entered fresh");

        app.list_page = 1;
        app.scroll = 2;
        app.open(Target::Doc(3));
        assert!(matches!(app.screen, Screen::Doc(3)));
        assert_eq!(app.scroll, 0);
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
        app.scroll = 5;
        app.next_list_page(12);
        assert_eq!((app.list_page, app.scroll), (1, 0));
        app.scroll = 5;
        app.prev_list_page();
        assert_eq!((app.list_page, app.scroll), (0, 0));
    }

    #[test]
    fn listing_empty_state() {
        let empty = listing(0, None);
        let body = listing_text(&empty, 0, &content());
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
        let page0 = listing_text(&l, 0, &content());
        assert!(page0.starts_with("Blog"), "titled when there's no intro");
        assert!(page0.contains("Page 1/2"), "header shows position");
        assert!(
            page0.contains("1. Post 0  (2025-01-01)"),
            "first slot is 1, dated"
        );
        assert!(page0.contains("0. Post 9"), "tenth slot is 0");
        assert!(!page0.contains("Post 10"), "page 1 stops at ten entries");

        let page1 = listing_text(&l, 1, &content());
        assert!(page1.contains("Page 2/2"));
        assert!(
            page1.contains("1. Post 10"),
            "second page continues numbering at 1"
        );
    }

    #[test]
    fn scroll_clamps_to_content() {
        let mut app = App::new(0);
        app.content_h = 10;
        app.content_lines = 15; // max scroll = 5
        app.scroll_down(10);
        assert_eq!(app.scroll, 5, "clamped to content, not past the end");
        app.scroll_up(2);
        assert_eq!(app.scroll, 3);
        app.scroll_up(99);
        assert_eq!(app.scroll, 0, "clamped at the top");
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
                term.draw(|f| ui(f, &mut app, &c, &[], &Text::default()))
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
        };
        let mut app = App::new(0);
        let mut term = Terminal::new(TestBackend::new(40, 10)).unwrap_or_else(|e| match e {});
        term.draw(|f| ui(f, &mut app, &c, &[], &Text::default()))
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
        term.draw(|f| ui(f, &mut app, &c, &[], &Text::default()))?;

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
}
