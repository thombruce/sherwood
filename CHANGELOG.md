# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Responses are gzipped for a client that accepts it (`Accept-Encoding`),
  every response but a tiny one, an image or a stream, the site's own
  routes and layers included: a long page's repeated markup shrinks about
  tenfold. What changes at runtime: such a response also varies by
  `accept-encoding`, goes out chunked without a `Content-Length`, and a
  client refusing every encoding it could have (`identity;q=0`, or
  `br, *;q=0`) gets 406 Not Acceptable (tower-http's rule; no browser sends
  either). A response with a `Content-Encoding` of its own (`identity`
  included) is left alone: a site streaming one can opt out that way.

## [0.13.0] - 2027-01-01

### Added

- Commands: `Site::command(name, usage, summary, f)`. The site's binary
  run with one (`mysite migrate`) does it and stops, rather than serving;
  `help` lists them. `f` gets a `CommandContext` (the state, the words
  after the name, and `secret`, a password read without echo from a
  terminal or from standard input when piped). A failure is returned from
  `serve` as `Error::Command`, which prints as its message.
- With accounts, `add-user NAME` and `set-password NAME` are registered
  commands, over the site's `Store`; a site no longer wires
  `accounts::cli::run` from its `main` (it stays public).
- `testing::command(&site, name, args, stdin)`.
- `Site::migrations(sqlx::migrate!(), pool)`, behind a new `sqlx` feature
  (sqlx 0.9, no driver: the site's own sqlx turns on its database): the
  site's migrations run before it serves (after its content loads, before
  its ports open) and before its registered commands (not `help`, nor an
  unknown name), and as the `migrate` command. A failure is
  `Error::Migration`. A site running `migrate!().run` itself can drop it.
  Without the feature, Sherwood compiles no sqlx.

### Changed

- **Breaking:** `serve()` reads its arguments: run with any, it runs that
  command (or refuses an unknown one) instead of serving. A site reading
  its own arguments should do so before `serve`.

## [0.12.0] - 2026-12-31

### Added

- `Site::nav_at(path, label, order)`: a nav entry placed by order among
  content's (what `nav` did).
- `sherwood::form`, accessible form errors: a `Refusal` (field and
  message), `error`/`error_id` (the message as an alert with an id), and a
  field's `Marks` (`focus`, `aria-invalid`, `aria-describedby`, set only if
  the refusal is about it; `Marks::when` for an id built at runtime). The
  login form uses them.
- `Accounts::sign_up()`: open sign-up at `/signup`, Sherwood's form (the
  refused field marked with `sherwood::form`), made, signed in and sent
  home, limited to 5 a minute per client as logins are, with "Sign up"
  beside "Log in" in the nav. A site with rules of its own keeps writing
  its own route over `SignUp`.
- `accounts::Field::id()`: a sign-up field's input id (`"username"`,
  `"password"`), for a `form::Refusal`.
- `sherwood::message(content, status, heading, text, back)`: a page that
  says one thing (a heading, the text as an alert, a link back), for
  "gone" and "can't be reached". The accounts' "Unavailable" page uses it.

### Changed

- **Breaking:** `Site::nav(path, label)` takes no order: a site's entries
  follow content's `nav`/`order` entries, in the order it calls `nav`, so
  adding one needs no renumbering; `nav_at` places one by order among
  content's.

## [0.11.5] - 2026-12-31

### Added

- `sherwood::testing::screen(&site, path, ctx)` and `act(&site, path, key,
  ctx, input)`, with accounts: a site's registered SSH screen and actions
  run by path and key, as a visitor would (the same timeout, a failure as
  its message or a "try again" refusal, a `signed_in()` action not offered
  to an anonymous visitor), after `load`'s checks on them, so a test checks
  which function each key runs and fails on a site that wouldn't start.

## [0.11.4] - 2026-12-31

### Added

- `sherwood::testing::screen_context(state, content, account)`, with
  accounts: a `ScreenContext` as an SSH visitor's screens and actions get
  it (`account` and its name as `user`, or no one), so a site can test its
  screen and action functions as SSH calls them.

## [0.11.3] - 2026-12-30

### Added

- `sherwood::accounts`, behind the `accounts` feature: signing in by name and
  password, over the site's own tables. The site implements `Account` on its
  model and `Store` (four queries) on its database. `Site::accounts(Accounts::new(store,
  session_store))` then gives:
  - `/login` and `/logout`;
  - sessions in a `__Host-id` cookie, kept for 30 days of inactivity, a new
    session id at every login, and saved only while they exist, so a logout
    holds against requests in flight;
  - argon2 checks capped at 4 at once, taking as long for an unknown name;
  - a digest of the hash in sessions, never the hash itself;
  - a login limit of 5 a minute;
  - the nav's account line, an outage page, and an hourly sweep of expired
    sessions.

  Routes take `signed_in(…)` (a guard, like `Action::signed_in`), and
  handlers take `SignedIn<User>` or `Option<SignedIn<User>>`, which a
  site's own `frame` reads too. `SignUp` is for a site's own sign-up route
  (a refusal names its `Field`; `accounts::Error::Busy` means "try again"),
  and `accounts::cli` runs `add-user` and `set-password`. The outage page
  replaces only the session layer's own empty 500, never a site's.
  `sherwood::testing::sign_in` and `accounts_contract` (a
  store checked against what Sherwood relies on) are there for tests. The
  guide's Accounts page has the details.
- `Site::ssh_keys(store)`, with accounts: a visitor proving they hold a key
  linked to an account is that account over SSH, with `ctx.user` as its
  name and `ScreenContext::account::<User>()` as the site's own model. The
  site keeps the keys in its own table (`KeyStore`: `by_fingerprint`,
  `link_key`, `keys` of `Key::new(id, fingerprint)` and an optional
  `.added(…)` date, `unlink_key`), checked by
  `sherwood::testing::keys_contract`. `load` refuses `ssh_keys` without
  `accounts` (or with another `Account` type), or with `ssh_identity`
  too. `/keys` lists an account's keys, with Remove, and the nav's account
  line links it.
- Linking a key by proving you hold it (#55). An account's `/keys` page
  gives a one-time code (`POST /keys/code`: 12 characters, 10 minutes, one
  per account). A visitor connected over SSH with an unlinked key sees
  `[l] link this key` (`[+]` where `l` is taken) on every screen. Their
  right code links that key to the code's account and signs the session
  in at once. The prompt names the key's fingerprint. Five wrong codes end
  the offer for the connection, logged with the connecting address (a
  proxy's, behind one). A key linked elsewhere is refused. The codes are kept in
  memory, so this needs one machine per app. Not for a live site yet:
  guessing over many connections is only logged (#59).

## [0.11.2] - 2026-12-30

### Added

- `Retarget`: swap a fragment answer somewhere other than the request's
  target (`HX-Retarget` and `HX-Reswap`, with `HX-Reselect: unset` so an
  inherited `hx-select` can't filter it away), say a failure into a status
  line: `(StatusCode::INTERNAL_SERVER_ERROR, Retarget::new("#status",
  "innerHTML"), Html(…))`.
- `sherwood::testing`, behind the `testing` feature: `get`, `post` (a
  form post from the same site, through the cross-origin check),
  `get_builder` and `post_builder` (to add a `Cookie`), `htmx` (as htmx sends a request for part of a page) and
  `body_string`, for sites' router tests.
- Guide: `Retarget` under htmx, and the testing helpers.

## [0.11.1] - 2026-12-28

### Added

- Markdown task lists: `- [ ] item` and `- [x] done` render as a disabled
  checkbox first in the item (which drizzle-css 0.1.11 styles as a
  checklist, without bullets, when the list is tight; a loose list's
  checkbox sits in a paragraph and keeps its bullet) and as `☐`/`☑` over
  SSH. Listing summaries drop the box too. Content that
  literally began a list item with `[ ]` or `[x]` now shows a checkbox.
- Guide: a Theming page (re-theming Drizzle from a site stylesheet, dark
  mode, the patterns it recognises by structure, icons), and task lists
  in the Content page.

### Changed

- Requires drizzle-css 0.1.11: checklists, icons sized to the text, and
  quiet icon-only buttons.

## [0.11.0] - 2026-12-27

Interactivity (ROADMAP step 8): a site's own files, htmx, and
cross-origin protection by default. Sites change their requirement to
`sherwood = "0.11"`.

### Changed

- Requires drizzle-css 0.1.10 (no focus ring on `<main>` focused by
  script, for htmx's boost).
- **May refuse posts that worked before.** Every registered route now
  refuses a browser's cross-origin form post
  (and other unsafe methods) with a 403: `Sec-Fetch-Site` other than
  `same-origin` or `none`, else an `Origin` that isn't the `Host`.
  Requests with neither header (not a browser) and reads pass. Checked
  before a route's rate limit, so forged posts don't spend a visitor's
  quota. Moved from the guestbook. A site whose routes take posts from
  other origins' pages (an API with CORS, a sign-in provider's
  `form_post` callback, a payment return page) opts them out with
  `Site::allow_cross_origin`. Hence 0.11 rather than 0.10.x.
- The `www` redirect and the cross-origin check read the host from the
  request's authority when there's no `Host` header (HTTP/2).

### Added

- `Site::allow_cross_origin(path)`: exempt a registered route from
  cross-origin protection (an API called from other origins, with CORS).

- `Site::assets(&DIR)`: serve a site's own embedded files (JS, CSS,
  images, fonts) under `/assets/`, fingerprinted like `/style.css`:
  `immutable` at the current fingerprint, `no-cache` otherwise, `nosniff`
  always. `Content::asset_href(path)` gives a file's fingerprinted URL.
  Content or a registered route under `/assets/` fails `load`. `Site::export` writes the files.
- `Site::stylesheet(path)`: link one of the site's assets as a stylesheet on
  every page, after Drizzle's. A path that isn't an asset fails `load`.
- `Site::htmx()`: load htmx (vendored 2.0.11, served fingerprinted at
  `/htmx.js`) on every page with boost on, so links and forms swap the
  page's body instead of reloading it. The site's pages and routes get
  `Vary: HX-Request, HX-Boosted`. Defaults: no history cache (Back
  reloads); error responses swapped like any other (htmx ignores 4xx and
  5xx otherwise); no injected indicator `<style>` (for a strict CSP);
  downloads, `/assets/`, other origins and other tabs (`target`, a
  button's `formaction`/`formtarget`) aren't boosted, and a boosted link
  whose response isn't HTML is loaded normally; focus
  moves to `<main>` after a boosted swap unless something (`autofocus`)
  has it. `Site::export` writes `htmx.js`.
- `Htmx`: an extractor over htmx's request headers. `fragment()` is true
  when htmx asked for part of a page (`HX-Request`, not boosted or a
  history restore), so a handler answers with what changed rather than a
  redirect; `target` is `HX-Target`. The engine's 404 answers a fragment
  request with `HX-Retarget: body` and `HX-Reswap: innerHTML
  show:window:top`, so it shows as the whole page (focused and scrolled to
  the top) rather than inside the target; its 429 with `HX-Reswap:
  innerHTML`, so the message replaces the target's contents and the
  element survives. Both send `HX-Reselect: unset`, so an inherited
  `hx-select` can't filter them to nothing.

### Changed

- The Drizzle stylesheet's fingerprint changes once (it's now hashed as
  bytes, shared with site assets), so visitors download it once more.

## [0.10.2] - 2026-12-27

### Added

- `Site::ssh_layout(f)`: replace the SSH frontend's layout. `f` gets a
  `ScreenContext` when a session's shell opens and returns a
  `tui::SshLayout`, which draws the whole screen (`draw`) and gets every
  key (`key`, returning `Step::Stay` or `Step::Quit`). The engine keeps SSH,
  sign-in, sizing and output; Ctrl-C and Ctrl-D still quit.
- `sherwood::tui`, building blocks for one: `Key` (now public, and
  `#[non_exhaustive]`; Tab, Home, End and Delete are now decoded),
  `LineInput` (now public, with a cursor: Left/Right/Home/End move it,
  Delete removes at it, `before_cursor()` places the terminal cursor,
  `take()` empties the line), and `PageView` (a page of text, wrapped and
  scrolled within its text; the default layout's page body is now one).
- `Site`'s builder methods have rustdoc (they had plain comments).
- `Content::terminal_text(path)`: a page's terminal rendering by path.

## [0.10.1] - 2026-12-27

### Changed

- SSH is bounded so it can't exhaust the process (which serves HTTP too):
  at most 32 connections at once, more refused on accept; a connection
  that hasn't signed in (anonymous counts) within 30 seconds has its socket
  closed, whatever stage of the handshake it's stalled at; a terminal is drawn at
  most 300×100 (was 500×500, up to ~24 MB a connection; now under 3 MB).
  An `accept` error (out of file descriptors, say) is logged and the server
  keeps going instead of stopping SSH.

## [0.10.0] - 2026-12-27

The first 0.10 release on crates.io, succeeding the Sailfish-based static
site generator of 0.9 (a clean break; see the alphas below for everything
since). Depend on it as `sherwood = "0.10"`.

### Added

- A Testing page in the guide: `load`, `router` and `oneshot`, test state,
  sessions, rate limits with `MockConnectInfo`, `SiteContent::new`, and
  testing screens and hooks through plain functions.

## [0.10.0-alpha.11] - 2026-12-26

### Added

- `Site::frame(f)`: a per-request part of every page's nav, after the
  content's links ("Signed in as ada · Log out"). `f` is an async function
  from a `FrameRequest` (the site's state, the path, and request extensions
  such as axum-login's `AuthSession`) to markup, or `None`. It shows on
  content pages (rendered at startup, the frame spliced in per request),
  handlers' `page()`, and the 404. It runs on each `SiteContent`
  extraction; one that panics or waits over 2s is logged and left out;
  static exports have none.
- `sherwood::FrameRequest`; `SiteContent::new(content)`, for calling a
  handler directly in a test.
- Over SSH, a visitor recognised by their key sees their name in the footer.

### Changed

- **Breaking:** `page(title, body, content)` takes `&SiteContent` (which
  carries the request's frame) instead of `&Content`. Calls passing a
  handler's `&content` compile unchanged; helpers typed `content: &Content`
  that call `page()` change to `&SiteContent`.
- **Breaking:** `SiteContent`'s field is private; build one with
  `SiteContent::new`.

## [0.10.0-alpha.10] - 2026-12-26

A site can have its own state (`Site::with_state`), and routes are plain axum
handlers. **Breaking:** see Changed for how to migrate routes and the SSH
lookup.

### Added

- `Site::with_state(&CONTENT, state)`: a site with its own state (a pool,
  config, clients), so `Site` is now `Site<S = ()>`. It's the router's
  state: handlers take `State<S>` (or a part of it, via axum's `FromRef`).
  Screens and actions get it as `ScreenContext::state`, and the SSH lookup
  as its first argument. `Site::new` is `Site<()>`.
- `sherwood::SiteContent`: an extractor for the site's content, for
  handlers that render with `page()`. It dereferences to `Content`.

### Changed

- **Breaking:** `Site::route(path, route)` takes an axum `MethodRouter`
  instead of a factory closure `Fn(Arc<Content>) -> MethodRouter`. To
  migrate:
  - `.route(p, factory)` becomes `.route(p, get(handler))` (or `.post`…),
    with handlers as plain `async fn`s.
  - Where a factory used its `content`, take `content: SiteContent` and
    pass `&content` to `page()`.
  - Where it captured shared state, make the site with
    `Site::with_state(&CONTENT, state)` and take `State<S>`; type the site
    as `Site<S>` wherever it's named (e.g. a `fn site() -> Site<S>`).
  - State that belongs to one route still works: a function can build its
    own `MethodRouter`, capturing it (`fn route() -> MethodRouter { let
    counter = …; get(move |…| …) }`).
- **Breaking:** `Site::ssh_identity`'s lookup takes the state first:
  `Fn(S, SshKey)`, so an `async fn owner(pool, key)` can be passed by name.
  `ScreenContext` gains `state` (it's `ScreenContext<S>`); screens and
  actions read `ctx.state` instead of a captured clone.

## [0.10.0-alpha.9] - 2026-12-26

Visitors can act from a terminal screen (`Site::action`), on a new key decoder
shared by future interactive SSH work (ROADMAP.md step 7).

### Added

- `Site::action(path, Action, f)`: let visitors act from a route's terminal
  screen. The action's key, shown in the footer, opens a one-line prompt;
  Enter sends the typed text to `f`, which returns `Outcome::Done` (the
  prompt closes and the screen reloads) or `Outcome::Rejected(message)`
  (shown, keeping the text). `Action::new(key, label, prompt)`;
  `.signed_in()` offers it only to visitors recognised by their SSH key.
  Input is one line of at most 1000 characters, without control characters
  or the bidi and separator characters that change how text lays out. A
  signed-in-only action on a site without `ssh_identity` fails `load`.
- `sherwood::Action`, `sherwood::Outcome`.

### Changed

- SSH input is decoded into keys before screens see it, carrying split
  UTF-8 characters and escape sequences across network reads (previously a
  sequence split across reads was dropped). A sequence is capped at 32 bytes
  and ends at its first non-final byte, so it can't grow without bound or
  swallow a following Ctrl-C. Escape then a key reads as Alt with it, so
  Alt-b no longer counts as "back".

## [0.10.0-alpha.8] - 2026-12-26

SSH visitors can be recognised by their key (`Site::ssh_identity`).

### Added

- `Site::ssh_identity(f)`: recognise SSH visitors by key. `f` maps the public
  key a visitor proved they hold to the name the site knows them by; screens
  get it as `ScreenContext::user`. Unlinked visitors still get in,
  anonymously; passwords are never offered; the login name is ignored. A
  lookup that fails or takes over 2s is logged and treated as anonymous; up
  to 31 keys are tried per connection. Without it, SSH is anonymous as
  before. With it, clients without keyboard-interactive (`ssh -o
  BatchMode=yes`) need a linked key.
- `sherwood::SshKey`: a public key normalised as sites should store it
  (`openssh()`, without its comment) with its `fingerprint()`, and `parse`
  for validating a pasted `.pub` line.
- `ScreenContext::user`.

### Changed

- SSH rejections are padded to 100ms (the first, to "none", isn't padded)
  instead of 1s, since there are no passwords to protect by timing.
- Requires russh 0.62.7, which enforces the per-connection auth-attempt cap.

## [0.10.0-alpha.7] - 2026-12-26

Registered routes can open over SSH (ROADMAP.md step 5), read-only.

### Added

- `Site::screen(path, f)`: a terminal version of a registered route, so it
  opens over SSH. `f` is an async function from a `ScreenContext` (the site's
  content) to ratatui `Text`, which may capture site state. The route's nav
  entry gets an SSH key; the screen loads when opened and `r` reloads it. An
  error or a 10-second timeout is logged and shown as a message. An
  unregistered path or a second screen for one route fails `load`; a screen
  without a nav entry (unreachable over SSH) logs a warning.
- `sherwood::ScreenContext`.

## [0.10.0-alpha.6] - 2026-12-26

Rate limiting (ROADMAP.md step 6, parts 1, 2 and 4): the client's address,
a default per-client HTTP limit, and tighter limits on chosen routes. Behind
a proxy, set `$TRUSTED_PROXY_HEADER`, or nothing is limited.

### Added

- `sherwood::ClientIp`: the client's address, as an extractor for handlers
  and a request extension for layers. It's the connection's peer address,
  unless `$TRUSTED_PROXY_HEADER` names a header to take it from (e.g.
  `Fly-Client-IP`). The header's last line and last entry are used, which is
  what one proxy adds; behind several proxies, or for `X-Forwarded-For` on
  Fly (which ends with the app's own address), name a single-value header
  instead. IPv4-mapped IPv6 is folded to IPv4. None is trusted by default.
  The first part of rate limiting (ROADMAP.md step 6).
- Request log lines carry `client=<address>`.
- `Site::rate_limit(path, per_minute)`: a tighter limit on a registered
  route's form posts (and other unsafe methods), e.g. 5 a minute on a login
  form. Reads stay under the site-wide limit; same public-only rule and 429
  with `Retry-After`; applies even with `$RATE_LIMIT` off. An unregistered
  path, a second limit for one route, or 0 fails `load`.
- `Error::Config`: `serve` refuses to start on an invalid
  `$TRUSTED_PROXY_HEADER` or `$RATE_LIMIT`.
- A default HTTP rate limit: `$RATE_LIMIT` requests a minute per client,
  sustained, after a burst of as many (default 600; `off` or `0` disables),
  keyed by IPv4 address or IPv6 /64. Clients over it get 429 with
  `Retry-After`. Only public addresses are limited: a private, loopback or
  CGNAT address is a proxy or local machine, so behind a proxy without
  `$TRUSTED_PROXY_HEADER` nothing is limited and `serve` warns once. **Set
  `$TRUSTED_PROXY_HEADER` when deploying behind a proxy.**

## [0.10.0-alpha.5] - 2026-12-22

The stylesheet can no longer be served stale after a deploy, ahead of the
drizzle-css 0.1.8 form fixes.

### Fixed

- The stylesheet could be served stale for up to an hour after a deploy that
  changed it (`/style.css` at a fixed URL with `max-age=3600`). Pages now link
  `/style.css?v=<fingerprint>`, a hash of the CSS, served `immutable` for a
  year; a bare or outdated URL is served `no-cache`.

## [0.10.0-alpha.4] - 2026-12-22

Registered routes can join the nav, found building the guestbook (ROADMAP.md,
"The second site").

### Added

- `Site::nav(path, label, order)` adds a registered route to the nav, sorted
  by `order` among content's `nav` entries. The path must be registered, and
  given at most one entry, or `load` fails. Web only: routes have no SSH
  screen yet, so the TUI gives them no nav key.

### Changed

- **Breaking:** `NavLink::target` is `Option<Target>`; `None` for a
  registered route.

## [0.10.0-alpha.3] - 2026-12-22

The extension points and plumbing a site needs before it can become an app:
route closures that capture state, tower layers, a public error type, and
logging. See ROADMAP.md (steps 1 and 2).

### Added

- `sherwood::Error`, returned by `Site::load`, `serve` and `export`: `Content`
  (malformed content), `Unexportable` (export with registered routes), `Io`.
- Logging via `tracing`: `serve` and `export` install a default stderr
  subscriber (`$RUST_LOG`, default `info`) unless the site set its own. Each
  HTTP request is logged at info; content shadowed by a route and a missing
  `$SSH_HOST_KEY` are warnings. russh's `log` records are routed in too.
- `Site::layer` applies a tower layer to every HTTP route, content pages and
  the 404 included. HTTP only: SSH and `export` don't pass through it.

### Changed

- `Site::route` takes any `Fn(Arc<Content>) -> MethodRouter + Send + Sync`, so
  a route can capture state built in the site's `main`. Function items still
  work unchanged.
- **Breaking:** `Site::load` returns `Result<_, sherwood::Error>` instead of
  `Result<_, String>`; `serve` and `export` return `sherwood::Error` instead of
  `Box<dyn Error>`. A `main` returning `Box<dyn Error>` needs `?; Ok(())`.
- Environment variables (`PORT`, `SSH_PORT`, `SSH_HOST_KEY`) are read once at
  startup, in one place.

### Removed

- The `Factory` type alias is no longer public; `Site::route` names its bound
  directly.

### Fixed

- Registering a path twice, or registering `/style.css` (the engine's), fails
  at load with an error instead of panicking in axum at startup.

## [0.10.0-alpha.2] - 2026-12-19

### Added

- `Site::export(dir)` writes a site as static files: each doc and listing as
  `<path>/index.html`, plus `style.css` and `404.html`. A site with registered
  routes is refused, since those need a server.
- The docs site, `site/`, built with Sherwood and exported to GitHub Pages at
  [sherwood.thombruce.com](https://sherwood.thombruce.com), replacing the 0.9 docs.

### Changed

- `drizzle-css` is required as `0.1.7` (any compatible 0.1.x) instead of exactly
  `=0.1.7`, so Drizzle patch releases flow through without a Sherwood release.

## [0.10.0-alpha.1] - 2026-12-19

A clean break. Sherwood is no longer a static site generator: it is now the
engine extracted from [thombruce.com](https://github.com/thombruce/thombruce.com),
which serves a Markdown content tree plus server-side routes from one binary,
as HTML over HTTP and as a terminal UI over SSH. Nothing from 0.9 carries over;
0.9 remains at the `v0.9.0` tag. Released as the next minor because Sherwood
is pre-1.0. This pre-release is consumed as a git dependency and is not
published to crates.io.

### Added

- `Site::new(&CONTENT)` builds a site from a content tree embedded with
  `include_dir!`. `.route(path, factory)` adds dynamic routes, `.layout()` /
  `.index_layout()` add layouts (a layout named like a built-in replaces it),
  `.serve()` runs HTTP on `$PORT` and SSH on `$SSH_PORT`.
- Document-driven content: files are pages, directories are listings, with
  optional flat frontmatter, per-directory schemas (`required`, `sort`,
  `strict`), and inherited layout defaults.
- Built-in `post` layout; `page()` frame for a site's dynamic pages;
  drizzle-css served at `/style.css`.

## [0.9.0] - 2026-07-12

Identical to 0.6.0 apart from the version number. This is the first release of
the rewritten Sherwood published to crates.io: versions 0.6.0–0.8.0 were
already used by the pre-rewrite crate under the same name, and crates.io
version numbers are permanently reserved (yanked or not), so the rewrite skips
to 0.9.0. The pre-rewrite releases (old 0.1.0–0.8.0) are yanked.

## [0.6.0] - 2026-07-12

### Added

- Pluggable content parsers. A `ContentParser` trait turns one file's raw source into a `Parsed { frontmatter, content_html, excerpt_html }` payload; a `ParserRegistry` maps file extensions to parsers (`default()` registers the built-in `MarkdownParser` for `.md`/`.markdown`; `empty()` starts bare; `register(Arc::new(MyParser))` adds one, last registration for an extension wins). New public exports: `ContentParser`, `Parsed`, `ParserError`, `ParserRegistry`, `MarkdownParser`, `markdown_to_html`, `split_frontmatter`, plus the layered error types `FrontmatterError` and `PageError`.
- Base-path support for subpath hosting (e.g. `https://host/sherwood/`). `SiteConfig.base_path` (via `with_base_path` or `--base-path` on `build`/`serve`, normalized to `""` or `"/prefix"`) prefixes generated URLs: `NavItem.href`, `Breadcrumb.href`, and prev/next hrefs come pre-resolved; `PageContext::{base_path, resolve}` cover hrefs templates build themselves. `page.url` and `pages_under` stay canonical (un-prefixed). Output paths are unaffected. The dev server mounts the site under the base path and redirects `/` to it, matching production.
- Static-asset passthrough: files in the content tree whose extension has no registered parser (images, downloads, extra CSS, …) are now copied verbatim to the mirrored output path (`content/blog/img.png` → `_site/blog/img.png`) instead of being silently dropped from the build.
- Duplicate-output detection: two sources that map to the same output file (e.g. `content/about.md` and `content/about/index.md`, both → `_site/about/index.html`; or a static `about/index.html` colliding with a rendered page) now fail the build with `BuildError::DuplicateOutput` naming both sources, instead of one silently overwriting the other.
- Dogfooding site: `site/` is a `publish = false` workspace member that builds the project's documentation site (<https://sherwood.thombruce.com>) through the library/`run_cli` path with its own template and stylesheet, deployed to GitHub Pages on push to `main`. Excluded from the published crate.
- CI now builds and tests the full feature matrix (default, no-default, `cli`-only, `default-template`-only) plus the site as a smoke test.
- `try_run_cli_from(args, registry, renderer, assets)` — like `try_run_cli` but parses the given arguments (clap `parse_from` convention, first item is the binary name) instead of `std::env::args`, so tests and embedding binaries can drive the CLI directly.

### Changed

- **Breaking:** `build_site` gains a `&ParserRegistry` second parameter: `build_site(&config, &registry, renderer, progress)`. Pass `&ParserRegistry::default()` for the previous markdown-only behaviour.
- **Breaking:** `run_cli` / `try_run_cli` gain a `ParserRegistry` first parameter so binary authors can register custom parsers: `run_cli(ParserRegistry::default(), renderer, assets)`.
- **Breaking:** the module tree is now private behind a facade — `lib.rs` re-exports the public API and internal paths (`sherwood::build::…`, `sherwood::page::…`, etc.) are no longer reachable. In particular the `serve` module (`router`, `router_with_reload`, `serve_with_watch`) is no longer public; the supported serving entry point is the CLI's `serve` subcommand.
- **Breaking:** `SiteConfig` is `#[non_exhaustive]`. Downstream crates construct via `SiteConfig::new()` / `default()` and the `with_content_dir` / `with_output_dir` / `with_base_path` builder methods instead of struct literals.
- **Breaking:** error types are restructured per module. `BuildError::FrontmatterParse { path, message }` is gone; parse failures now arrive as `BuildError::Page(PageError::Parse { path, source: ParserError })` with `FrontmatterError` at the bottom of the chain, and display transparently (path + line-numbered snippet, no stacked prefixes).
- **Breaking:** `parse_frontmatter(source, path) -> (FrontMatter, String, Option<String>)` is replaced by `split_frontmatter(source) -> Result<(FrontMatter, String), FrontmatterError>`. Excerpt extraction (`<!-- more -->`) moved into `MarkdownParser` — it's a markdown concern, not a frontmatter one. Third-party parsers using the `---`/`+++` convention call `split_frontmatter` and handle excerpts themselves.
- The build walks every file and dispatches by extension through the registry, instead of hardcoding `.md`; `.markdown` files are now recognized.
- **Breaking (behaviour):** prev/next links are now scoped to the page's section instead of walking the full site-wide build order. Pages chain among siblings sharing the same URL parent — a blog post's neighbours are other posts under `/blog/`, never an unrelated page that happened to sort adjacent. Section indexes (`/blog/`) and top-level pages chain together in the root sequence. Sites relying on the old continuous site-wide chain will see prev/next end at section boundaries.

### Fixed

- `sherwood serve` now watches `--asset` override source files: editing e.g. a custom stylesheet triggers a rebuild and live reload, like content edits. Override bytes are also re-read from disk on every rebuild — previously they were read once at startup, so rebuilds rewrote stale bytes.

### Removed

- The root demo `content/` directory. The bare `cargo run -- build` / `serve` now need a `content/` dir to exist; use `--content-dir` or the `site/` workspace member for a runnable example.

### Tests

- Test count: 79 → 118 (including 2 doctests).

## [0.5.0] - 2026-05-31

### Added

- `sherwood serve` now watches the content directory and reruns the build on file changes. Each served HTML response gets a tiny `<script>` injected before `</body>` that connects to `/_sherwood/reload`; the server pushes a `reload` message after a successful rebuild and the browser reloads. Pass `--no-watch` to fall back to plain static serving.
- `Serve` CLI subcommand gains `--content-dir` (defaults to `content`), `--asset name=path` (same override semantics as `build`, re-applied on every rebuild), and `--no-watch`.
- `serve::router_with_reload(output_dir, broadcast::Sender<()>)` and `serve::serve_with_watch(content_dir, output_dir, port, rebuild_fn, watch)` exposed for library users who want to wire their own watcher or websocket-driven reload behaviour.
- Frontmatter parse errors now include the offending frontmatter block with line numbers. Example:
  ```
  Frontmatter parse error in content/bad.md: missing required field `title`

      1 | ---
      2 | foo: bar
      3 | ---
  ```

### Changed

- **Breaking:** `run_cli` / `try_run_cli` now require the renderer closure to be `Send + 'static`. The watcher's rebuild closure runs on a `tokio::task::spawn_blocking` worker, which needs `Send`. Most renderers (struct-construction + `render_once`) already satisfy this; closures capturing non-`Send` state will fail to compile.
- `Cargo.toml`: `cli` feature now also pulls in `notify-debouncer-mini` and `axum`'s `ws` feature.
- File-watch loop snapshots content-file mtimes between rebuilds and ignores events that don't change them. Reading `.md` files during a rebuild updates `atime`, which fires `IN_ATTRIB` events on Linux; without the snapshot guard, every rebuild would self-trigger another.

### Tests

- Test count: 74 → 79.
- New: `router_with_reload` injects the reload script into `text/html` responses and leaves non-HTML responses untouched; frontmatter parse errors include the source snippet with line numbers (malformed YAML, missing-title, no-delimiter cases).

## [0.4.0] - 2026-05-31

### Added

- Pretty URLs. Every page other than an `index.md` file is now written to `<dir>/<stem>/index.html` so the dev server (and any static host that auto-serves `index.html`) resolves clean URLs without a `.html` suffix. URL examples: `content/about.md` → `/about/`, `content/blog/first.md` → `/blog/first/`. Section indexes (`<dir>/index.md`) and the root `index.md` stay flat at `<dir>/index.html` and serve as `/<dir>/` and `/`. `axum` `ServeDir` returns a 307 redirect from `/about` to `/about/`, so omitting the trailing slash still resolves.
- `Page.is_section_index: bool` — `true` when the source file is named `index.md`. Used internally to distinguish wrapped regular pages from section landing pages; exposed for downstream renderers that need the same distinction.

### Changed

- **Breaking:** `Page.output_path` now points at `<dir>/index.html` for non-index sources. Build pipelines or tests that assert on output paths must update accordingly (`_site/about.html` → `_site/about/index.html`, etc.).
- **Breaking:** `Page.url` (and `PageContext.nav` hrefs, prev/next hrefs, breadcrumb hrefs) now use directory-style paths with trailing slashes (`/about/` rather than `/about.html`). Templates that hardcoded `.html`-suffixed URLs in markdown links or template fragments must be updated.
- `breadcrumbs_for` now reads dir-href via `href_for` so dir crumbs use the new pretty-URL form (`/blog/` rather than `/blog/index.html`).
- `include_in_nav` now branches on `Page.is_section_index` instead of inspecting the output filename, since every page's output filename is now `index.html`.

### Tests

- Test count: 69 → 74.
- New: pretty URL derivation (`href_for` for flat, nested, root index, section index), section-index flag set in `load_page`, output_path wraps non-index files.
- Migrated: every nav test fixture switched to a `make_page("source-stem", title)` helper that mirrors `load_page` (computes source path, output path, URL, and `is_section_index` from a single input).

## [0.3.0] - 2026-05-31

### Added

- Default stylesheet bundled into the binary via `include_str!("../templates/style.css")`. Written once to `<output_dir>/style.css` after `build_site` — zero per-page cost.
- `<link rel="stylesheet" href="/style.css">` injected into the bundled `page.stpl` template.
- `sherwood::run_cli(renderer, assets) -> ExitCode` and `try_run_cli(renderer, assets) -> Result<(), CliError>` — high-level library entry points that parse the standard `build` / `serve` clap CLI, run `build_site`, and write static assets. Owns its own tokio runtime; library consumers no longer need `#[tokio::main]`.
- `sherwood::Asset { dest, bytes }` — destination-path + `Cow<'static, [u8]>` pair for shipping static files (CSS, images, etc.) alongside a build. Replaces ad-hoc `fs::write` boilerplate in downstream binaries.
- `sherwood build --asset name=path` flag — generic asset override. Replaces a bundled asset whose `dest` matches `name`, or appends a new one. May be repeated.
- Cargo features `cli` (clap + tokio + axum + tower-http + `run_cli`/`Asset`/`serve` module) and `default-template` (sailfish + bundled `render_page` + `DEFAULT_STYLE`). Both enabled by default. Required to build the `sherwood` binary; library consumers can disable either or both.
- `FrontMatter` now exposes arbitrary frontmatter fields beyond `title` via a `data: gray_matter::Pod` field. New helpers `FrontMatter::get(key) -> Option<&Pod>` and `FrontMatter::get_string(key) -> Option<String>` for typed lookups. `gray_matter::Pod` re-exported as `sherwood::Pod` so downstream templates can pattern-match without depending on `gray_matter` directly.
- `Page` gains a precomputed `url: String` field (cross-platform absolute URL, e.g. `/blog/first-post.html`) so templates can build links and filter pages by prefix without re-computing href strings or handling path separators themselves.
- `Page` gains `excerpt_html: Option<String>`. When a source file contains a `<!-- more -->` delimiter, everything before it is extracted, rendered to HTML, and stored here. `None` otherwise. Powers blog/section index pages that show post previews.
- `PageContext::pages_under(url_prefix) -> Vec<&Page>` for collection queries — drives section indexes (e.g. a `/blog/index.html` page can list every post under `/blog/`). Backed by a new `pages: &[Page]` field on `PageContext` that exposes the full corpus for arbitrary filtering, sorting, and grouping.
- Nav scoping: the top-level `PageContext.nav` now lists top-level pages and section indexes only, hiding deep leaf pages (e.g. blog posts under `/blog/`). Frontmatter `nav: true` force-includes a page that would otherwise be hidden; `nav: false` force-excludes one that would otherwise appear. Prev/next still walks the full build order — only the global nav is scoped.

### Changed

- **Breaking:** `--style <path>` flag removed in favour of generic `--asset style.css=<path>`.
- **Breaking:** `clap`, `tokio`, `axum`, `tower-http`, and `sailfish` are now optional dependencies behind the `cli` and `default-template` features. Headless library consumers should add `default-features = false` to drop them. Consumers who want `run_cli` but bring their own template should use `default-features = false, features = ["cli"]`.
- `src/main.rs` collapsed from ~70 lines to ~10 by delegating to `sherwood::run_cli` with the bundled `render_page` + `DEFAULT_STYLE`. Equivalent shrink available to all downstream library consumers.
- Promoted `serve` and the default template (`src/templates.rs` → `src/default_template.rs`) from binary-only modules into library modules, gated by the new features.
- **Breaking:** Bundled `PageTemplate` is now lifetime-parameterised (`PageTemplate<'a>`) with borrowed fields (`&'a str`, `&'a [NavItem]`, `Option<&'a NavItem>`). `render_page` no longer clones per page — the O(N²) nav-vector cloning across an N-page build is gone. Downstream custom templates that mirror the bundled shape need to switch to borrowed fields, and any Sailfish expression that projects a `String` through a reference (e.g. `<%= item.href %>`) must take an explicit borrow (`<%= &item.href %>`) so Sailfish does not try to move the field out of the `&T`.
- **Breaking:** `FrontMatter` gains a required `data: Pod` field. Constructors must populate it (use `Pod::Null` if no other fields are needed). The struct no longer derives `Deserialize`; arbitrary fields are accessed at runtime via `get` / `get_string` rather than typed deserialization. Removes the direct `serde` dependency from the library.
- **Breaking:** `Page` gains required `url: String` and `excerpt_html: Option<String>` fields. Test fixtures and downstream constructors must populate them.
- **Breaking:** `PageContext` is now `PageContext<'a>` (lifetime-parameterised) with a new required `pages: &'a [Page]` field. `compute_context` returns `PageContext<'a>` borrowing from the `all_pages` slice. Renderer closures `FnMut(&Page, &PageContext) -> Result<String, BuildError>` still elide the lifetime so no signature change is needed at call sites.
- **Breaking:** Default nav inclusion changed. Flat sites that previously listed every page in the global nav will now hide deep leaf pages (anything under a subdirectory that isn't `index.html`). Add `nav: true` frontmatter to pages that should remain visible.

### Fixed

- Breadcrumbs no longer duplicate the leaf segment for `<dir>/index.html` pages. Viewing `/blog/index.html` now renders `Home > Blog` (with the `Blog` crumb unlinked to mark current), rather than `Home > Blog > Blog`.

### Tests

- Test count: 45 → 69.
- New: `parse_asset_override` happy + error paths, `apply_overrides` replace/append/missing-file behaviour, YAML + TOML extra-field access via `get_string`, missing-key returns `None`, TOML datetime coerces to string, YAML array fields accessible as `Pod::Array`, `Page.url` set from output path, `Page.excerpt_html` populated when `<!-- more -->` present (and `None` when absent), `parse_frontmatter` returns excerpt slot for both delimiter present + absent cases, `PageContext::pages_under` filters by URL prefix + returns empty for unknown prefix, `pages` slice exposed on context, `<dir>/index.html` breadcrumbs no longer duplicate the leaf, nav-scoping rules (top-level included, section indexes included, deep leaves excluded, `nav: false` hides, `nav: true` force-includes).

## [0.2.0] - 2026-05-30

### Fixed

- Windows path-separator bug in nav and breadcrumb URLs: `Path::display()` was emitting `\` on Windows, producing invalid hrefs like `/blog\post.html`. Replaced with `nav::path_to_url`, which joins `Component::Normal` segments with `/`.

### Changed

- Root `index.html` now sorts first in nav and prev/next ordering, instead of falling after alphabetical siblings like `about.html`. Sort key is `(!is_root_index, output_path)`.
- `build_site` signature gains a `progress: FnMut(&Page)` callback invoked after each page is written. CLI logging moved from the library into `src/main.rs`. Renderer bound relaxed from `Fn` to `FnMut`. **Breaking change** for direct library consumers — pass `|_| {}` to silence.

### Refactored

- Extracted `frontmatter::finalize<E: Engine>` to deduplicate YAML and TOML parse branches.
- Extracted `nav::nav_item_for` (shared by nav, prev, next construction) and `nav::is_root_index` (shared by breadcrumb home detection and build sort).
- Replaced `for i in 0..num_dirs` indexed loop in `breadcrumbs_for` with `components.iter().take(num_dirs)`.

### Tests

- Test count: 35 → 45.
- New: malformed YAML/TOML frontmatter, renderer-error propagation, progress-callback invocation, root-index sort, `path_to_url` Windows-safety, `is_root_index` detection, breadcrumb dir-href assertion.
- New `serve.rs` tests via `tower::ServiceExt::oneshot` — existing file, nested file, 404. Extracted `serve::router(&Path) -> Router` for testability.

### Dev dependencies

- Added `tower` (`features = ["util"]`) and `http-body-util` for serve-route tests.

## [0.1.0] - 2026-05-30

### Added

- Static site generator: converts `content/**/*.md` to `_site/**/*.html`
- YAML frontmatter support (`---` delimiter) via `gray_matter`
- TOML frontmatter support (`+++` delimiter) via `gray_matter`
- Markdown-to-HTML conversion via `pulldown-cmark`
- Output structure mirrors source: `content/blog/post.md` → `_site/blog/post.html`
- Global navigation bar on every page with `aria-current="page"` on active link
- Breadcrumb navigation from directory structure (hidden on root page)
- Prev/Next sequential page links (alphabetical order by output path)
- `sherwood build` CLI command with `--content-dir` and `--output-dir` flags
- `sherwood serve` CLI command with `--port` flag (default 4000)
- Library crate API: `build_site`, `SiteConfig`, `Page`, `FrontMatter`, `PageContext`, `NavItem`, `Breadcrumb`, `BuildError`
- Two-pass build pipeline: collect all pages, sort alphabetically, then render each with full navigation context
- 35 unit and integration tests
