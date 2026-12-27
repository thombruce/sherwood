# Roadmap: from content site to web-app framework

Sherwood serves a Markdown content tree as HTML and as a terminal UI over SSH,
and exports it as static files. It cannot yet back a web app: there is no way
to give routes shared state, no database, no sessions or auth, and dynamic
routes exist over HTTP only. This document records the plan for closing that
gap, the decisions behind it, and what is deliberately deferred.

Tracked alongside thombruce/thombruce.com#28 (the road to crates.io; 0.10.0
published 2026-12-27).

## Current limits

- **`Factory` is a function pointer.** `pub type Factory = fn(Arc<Content>) ->
  MethodRouter` (`src/routes.rs`). A route cannot capture anything built in the
  site's `main` (a DB pool, config, a client); it receives only `Content`.
  thombruce.com's `/count` works around this by building state inside the
  factory.
- **Single routes only.** A site registers `(path, Factory)` pairs. It cannot
  merge a nested `axum::Router` or add a tower `Layer`, so session, auth,
  tracing and compression middleware can't be attached.
- **SSH ignores registered routes.** `ssh.rs` shows docs and listings only;
  every dynamic page is HTTP-only.
- **Errors are `String`.** `Site::load` returns `Result<_, String>`.
- **Config is scattered env reads** (`$PORT`, `$SSH_PORT`, `$SSH_HOST_KEY`);
  thombruce/thombruce.com#10.
- **No logging or tracing.**

## Principles

1. **Expose axum, don't wrap it.** Sherwood is axum and tower underneath. The
   ecosystem already has good crates for databases, sessions and auth; the
   engine's job is to let sites use them, not to re-implement them behind its
   own API.
2. **Sherwood owns only what its two frontends need.** Opinions belong in the
   engine where HTML and SSH must agree: identity across both, and dynamic
   pages rendered on both.
3. **Sites drive the API.** Nothing lands in the engine until a site needs it.
   The second site is built as an app to force the questions.
4. **One binary stays the goal.** Prefer dependencies that embed (migrations,
   assets) over ones that need extra deployables.

## Plan

### 1. Extension points: state and middleware ✅

The prerequisite for everything else; with it, a site can add a database and
auth with no further engine change.

- `Site::route` takes closures (`Fn(Arc<Content>) -> MethodRouter`), so a
  route captures state built in the site's `main`. Function items still work,
  so existing sites need no change.
- `Site::layer(L)` applies a tower layer to the whole HTTP app, content pages
  and 404 included. `www_redirect` stays outermost.
- Registered paths still take precedence over content, and still clash-check.

Decided while implementing:

- **Closures over generic state** (later reversed). Generic `Site<S>` with
  `State<S>` extractors is more idiomatic axum but changes `Site`'s type and
  every handler signature. Closures were the smaller change, to revisit if
  sites ended up cloning the same values into every route. The guestbook did
  (nine closures), so it became `Site::with_state` (alpha.10; finding 2).
- **No `Site::merge(Router)` yet.** axum's `Router` doesn't expose its paths,
  so a merged router can't be checked against content, and axum *panics* on
  overlapping routes: a content file could stop the server booting. It also
  panics merging a router that has its own fallback, and Sherwood always sets
  one. Closure
  routes cover what merge would. If a site needs to mount a ready-made router,
  add `Site::nest(prefix, Router)` instead, reserving the whole prefix so
  content under it is skipped like a registered route.

### 2. Config, errors, observability ✅

- A private `Config` read once at startup holds every env var the engine
  reads (`PORT`, `SSH_PORT`, `SSH_HOST_KEY`); the SSH frontend no longer reads
  the environment (thombruce/thombruce.com#10).
- `sherwood::Error` (`Content`, `Unexportable`, `Io`) replaces `String` and
  `Box<dyn Error>` in the public API.
- `tracing`: `serve`/`export` install a default stderr subscriber
  (`$RUST_LOG`, default `info`, colour only on a terminal) via `try_init`, so
  a site's own subscriber wins. `TraceLayer` logs every HTTP request at info,
  outermost so redirects are logged too.

Decided while implementing:

- **`Config` stays private.** It holds only the engine's own knobs. A site's
  settings (`DATABASE_URL`, secrets) are the site's: read in `main`, captured
  in route closures (step 1). Make it public, with a `Site::config` override,
  when a site needs to set ports in code (e.g. tests binding port 0).
- **Hand-written `Error`, no `thiserror`.** Three variants are a short
  `Display` impl; a proc-macro dependency isn't worth it. Content errors stay
  a message string: callers report them, they don't match on them.
- **Request logging on by default, compression not.** Logs are the engine's
  concern (it owns the subscriber); `RUST_LOG=info,tower_http=warn` silences them.
  Compression is one `Site::layer(CompressionLayer::new())` for a site that
  wants it.

### 3. Database

**The engine bakes in no database**, relational or otherwise. A site picks its
own and captures the pool or client in route closures (step 1); Sherwood never
needs to know which. Baking one in would add a heavy dependency and a choice
sites can't undo.

For sites, the recommended default:

- **`sqlx`**: async, compile-time-checked SQL, `sqlx::migrate!` embeds
  migrations in the binary. Supports Postgres, MySQL/MariaDB and SQLite (SQL
  Server was dropped in 0.7). SeaORM and Diesel cover the same three.
- **SQLite** for a single-machine site (Fly volume; LiteFS or Turso if
  replication is ever needed). Turso/libSQL has its own `libsql` crate.
- Other stores work the same way through step 1: MongoDB (the official
  `mongodb` driver), Redis (`redis`, `fred`), or anything with a Rust client.

Where the engine itself needs persistence (SSH key → user, step 4), it asks
the site through a small hook rather than owning storage. Sessions don't
force a choice either: `tower-sessions` has stores for sqlx (all three),
MongoDB and Redis. An optional engine feature (e.g. a ready-made SQLite
implementation of the hook) only if sites end up repeating the same code.

### 4. Sessions, auth, forms

- Sessions: `tower-sessions` + `tower-sessions-sqlx-store`.
- Auth: `axum-login`; passwords with `password-auth` (argon2); `oauth2` for
  third-party sign-in if wanted.
- Forms: axum's `Form` + `serde`; field checks by hand until a site's forms
  outgrow that (`validator` then).
- CSRF: the browser's `Sec-Fetch-Site`/`Origin` headers plus a `SameSite=Lax`
  session cookie, not a token (guestbook stages 2–3, see Findings).

The guestbook built sessions, auth and forms on these crates through
`Site::layer` with no engine change (stage 3). What remains engine work is
below and in Findings.
- **SSH keys as identity** ✅. `Site::ssh_identity(f)`: the site maps a
  *verified* public key (`sherwood::SshKey`, normalised without its comment)
  to the name it knows the visitor by; the engine stores nothing. Screens get
  it as `ScreenContext::user`. With a hook set, "none" is rejected so clients
  offer keys; every *offered* key is accepted (rejecting unknown ones there
  would let anyone with a published public key probe whether it's linked);
  after verification an unlinked key is rejected so the client tries its
  next, and a visitor with none linked ends at keyboard-interactive, accepted
  silently as anonymous. Passwords are never offered. The SSH login name is
  client-chosen and ignored. Without a hook, SSH is anonymous as before.
  With one, the auth-attempt cap is 32 per connection (russh disconnects at
  it; "none" and each unlinked key count), and clients without
  keyboard-interactive (`BatchMode=yes`) need a linked key.

### 5. Dynamic pages over SSH

✅ Read-only, decided against the guestbook (stage 4).

`Site::screen(path, f)` registers a terminal version beside a route: an async
function from a `ScreenContext` (non-exhaustive; `content` for now, room for
the signed-in user in stage 5) to ratatui `Text`, capturing site state like a
route factory. The route's nav entry gets an SSH key; the screen loads when
opened, `r` reloads, `h` goes home. An error or a 10s timeout is logged and
shown as a message. The TUI finds a route's screen by path, so `NavLink` and
`Target` didn't change.

Chosen over a neutral view model (a route returning Markdown for both
frontends): pages like `/book` carry forms, which Markdown can't express, so
the model would only have served read-only pages. A separate screen mirrors
layouts (HTML and terminal versions side by side, as ratatui `Text`), and
keeps forms on the web.

Known limit: russh runs a session's handlers one at a time and only sends
their output once a handler returns, so a slow screen holds that session
(not others) until it loads or times out, with no "Loading…" in between.
Reloads requested within a second of a load are dropped, so impatient
presses don't queue more loads. The fix, if screens get slow in practice:
load in a spawned task and redraw through a russh `Handle`.

Still open: input in the terminal (signing the book over SSH, stage 5).

### 6. Rate limiting

An engine feature, not a site recipe: a site can't do it properly alone.
`serve()` owns the HTTP server, so only the engine can record each
connection's address, and only the engine can limit the SSH frontend. Needed
before the guestbook (or any site with accounts) is deployed.

1. **Client IP** ✅ (#19). `sherwood::ClientIp`: the connection's peer, or
   the last value of the header `$TRUSTED_PROXY_HEADER` names (one proxy hop;
   `Fly-Client-IP` on Fly). None is trusted by default, since on a server not
   behind that proxy anyone could forge it. Request logs carry the client.
2. **Default HTTP limit** ✅ (#20). `$RATE_LIMIT` requests a minute per
   client, sustained, after a burst of as many (default 600; `off` disables),
   keyed by IPv4 address or IPv6 /64, refused with 429 and `Retry-After`,
   built on `governor` directly (one dependency for HTTP and, later, SSH;
   `tower_governor` added little). Only public addresses are limited:
   whatever the platform, a proxy or load balancer connects from a private,
   loopback or CGNAT address, so without a trusted header nothing is limited
   (and the server warns once) rather than every visitor sharing one bucket.
   A missed setting costs protection, not availability.
3. **SSH limits.** Partly done: a total cap (32 connections), a 30s sign-in
   deadline (the socket closed, so a stalled handshake can't outlast it),
   and terminals bounded at 300×100 (so the cap bounds memory, at
   under 3 MB a connection), in the engine's own accept loop. Still to do: a
   cap on connections per IP, and on failed auth attempts across connections
   (each connection's `max_auth_attempts` resets). Behind a proxy, SSH sees
   the proxy's address, so per-IP limits need the PROXY protocol (Fly:
   `handlers = ["proxy_proto"]`; HAProxy and AWS NLB speak it too), parsed
   in the accept loop before the SSH handshake.
4. **Stricter limits on chosen routes** ✅. `Site::rate_limit(path,
   per_minute)`, beside `Site::nav`: the engine can't know `/login` is
   sensitive, so the site marks it. It limits the route's unsafe methods
   (attempts), not reads, with the same keying, public-only rule and 429 as
   the site-wide limit, independent of `$RATE_LIMIT`. Takes a plain `u32` so
   sites don't need `NonZeroU32::new(..).unwrap()` (denied by their lints);
   0, an unregistered path or a duplicate fails `load`. The guestbook's
   `/login` and `/signup` are the first users.

### 7. Interactive SSH ✅

Sites will want more from the terminal than read-only pages: forms, richer
ratatui drawing, and interactions of their own. The motivating example is
thombruce.com's virtual terminal, a novelty for developers where `ssh
thombruce.com` could land at a prompt taking carefully chosen commands (`cd
blog`, `pwd` printing `/blog`, `ls` listing the pages under the current one).
That's specific to one site, so the engine's job is to let sites build such
things, not to ship them. Three layers, each built on the one below:

1. **Read-only screens** ✅ (`Site::screen`, step 5). The site returns
   ratatui `Text`; the engine owns keys, layout and footer.
2. **Engine-owned input.** The engine edits text and hands the site the
   result. One-line actions are done (`Site::action`, `Action`, `Outcome`:
   a footer key opens a prompt; `.signed_in()` hides it from anonymous
   visitors). Multi-field forms (Tab between fields, multi-line text) would
   follow on the same pieces, when a site needs them.
3. **Site-owned SSH layouts** ✅ (0.10.2, #40). `Site::ssh_layout`,
   `sherwood::tui` (`Key`, `LineInput`, `PageView`, `SshLayout`, `Step`)
   and `Content::terminal_text`; designed below ("SSH layouts"). Live on
   thombruce.com as its virtual terminal (thombruce/thombruce.com#44).

Multi-field forms (layer 2) and making more of the default layout public
remain, each waiting for a site that needs it.

The shared groundwork is in place for all three: `input.rs` decodes bytes to
keys (UTF-8 and escape sequences carried across packets, control characters
dropped) and `LineInput` edits a line. Both are internal for now and would
become public with layer 3. Known limit for every layer: russh only sends a
handler's output when it returns, so an action or load can't show progress
(step 5).

#### SSH layouts

The same split as on the web: **Sherwood provides the engine and common
components; a site provides the layout, and its own components if it wants
them.** Today the engine owns the whole terminal UI (reading column,
footer, nav keys assigned from labels, scrolling, prompts) and sites only
fill it with text (layouts' terminal versions, `Site::screen`,
`Site::action`).

- **The engine** keeps SSH, sign-in, sizing, decoding bytes to keys, output,
  the loaded content (nav, docs, listings) and each page's terminal
  rendering. It offers **common components** a layout can use: a scrollable
  page view, the nav footer, the line editor and prompt (`LineInput`), the
  route-screen loader and the action prompt.
- **The default layout** is today's nav-and-footer UI, rebuilt from those
  same public components. Sites that don't opt in see no change, and the
  rebuild proves the components are enough.
- **A site may replace the layout for the whole session**, roughly:

  ```rust
  Site::new(&CONTENT).ssh_layout(|session: SshSession| VirtualTerminal::new(session))

  pub trait SshLayout: Send {
      fn draw(&mut self, frame: &mut Frame);       // the whole screen
      async fn key(&mut self, key: Key) -> Step;    // every key; Ctrl-C/D still quit
  }
  pub enum Step { Stay, Quit }
  // SshSession: content (nav, docs, listings), user, state, a page's terminal text by path
  ```

  The names are a sketch; the shape is the decision.
- **Custom components live with the site.** thombruce.com's terminal is
  thombruce.com's; it moves into Sherwood only if a second site wants one.

**thombruce.com's virtual terminal**, the first consumer: `ssh
thombruce.com` lands in what looks like a shell session. The home page is
shown above a `$ ` prompt with the cursor at the prompt, replacing the nav
footer. Commands: `ls` (the pages and listings under the current path, from
the nav and listings), `cd <path>` (shows that page above the prompt),
`pwd`, `exit` (as `[q] quit`), and `help`. **Up and down scroll the page;
there's no command history**, since many keyboards (laptops) have no
PgUp/PgDn, and arrows are the keys everyone has. In the alternate screen
many terminals send the mouse wheel as arrows, so the wheel may scroll for
free (to confirm in real clients). Left and right move within the typed
command. PgUp/PgDn and Home/End can still work where they exist. A hint line
(`type help, or ls`) helps visitors who aren't developers; tab-completion
of `cd` paths is a cheap extra, since every path is known.

**How it landed** (0.10.2, then thombruce/thombruce.com#44):
- **Public:** only what the terminal uses: `Key` (`#[non_exhaustive]`, with
  Tab, Home, End and Delete decoded), `LineInput` (with a cursor),
  `PageView`, `SshLayout`, `Step`, and `Content::terminal_text`. The
  factory gets the existing `ScreenContext` rather than a new session type.
- **Narrower than planned:** the default layout shares `PageView` (its page
  body), but its nav footer, listing pagination, screen loader and action
  prompt stay internal until a site's layout wants them, rather than
  committing to API nobody uses yet. The guestbook keeps the default.
- **`key` is synchronous:** the terminal's commands read loaded content;
  an async step (a database lookup from a key) waits for a layout that
  needs it.
- **The terminal** treats listings as directories and pages as files; on
  a page, a name not found under it is tried beside it, so `cd contact`
  works from About while `cd ..` still goes up. Tab completes commands
  and paths.
- **Released additively** (0.10.2); no break was needed.

## Decisions

| Decision | Choice | Rejected | Why |
|---|---|---|---|
| Ecosystem stance | Expose axum/tower | Sherwood-specific wrappers | Existing crates are mature; wrappers add API to maintain and block access |
| Database in the engine | None; sites bring their own | Built-in `sqlx`, relational-only support | Step 1 makes any store usable; a built-in DB is a heavy dependency and a choice sites can't undo |
| Recommended for sites | `sqlx` | Diesel, SeaORM | Async-native, compile-time checks, embedded migrations, Postgres/MySQL/SQLite. Diesel is sync. SeaORM sits on sqlx and can be added later |
| ORM | None | Any | Raw SQL is enough until it isn't; an ORM is an easy later addition, a hard removal |
| Default database for sites | SQLite | Postgres-first | Fits one binary on one machine; no extra service |
| Engine-owned data (SSH identity) | A hook the site implements | Engine-managed tables | Keeps the engine storage-agnostic |
| Auth | `axum-login` + `tower-sessions` | Home-grown | Security code should be the widely reviewed kind |
| Engine-owned features | SSH identity, SSH parity for dynamic pages | DB, auth, forms in core | Only the two-frontend concerns are unique to Sherwood |
| Driver | Second site built as an app | Designing the API up front | Matches "API grows from what sites need" |
| SSH presentation | Site-replaceable layout over engine components (default layout built from the same ones) | An interactive screen inside the engine's fixed UI; a site-owned whole SSH session | Mirrors the web: the engine owns machinery, the site owns layout. A fixed UI couldn't drop the nav footer for a terminal; owning the session would make every site re-implement SSH plumbing |
| Virtual terminal scrolling | Up/down scroll the page; no command history | PgUp/PgDn; history on arrows | Laptops often lack PgUp/PgDn; a novelty shell needs scrolling more than history |

## Future considerations

Not planned; recorded so they're picked up when a site needs them.

| Need | Likely answer |
|---|---|
| Interactivity | htmx over server-rendered maud, not a JS framework |
| Live updates | axum's built-in SSE / WebSocket |
| Email | `lettre` |
| Background jobs | `tokio::spawn`, then `apalis` |
| Uploads, static files | `tower-http` `ServeDir`, or `include_dir` |
| Rate limiting | `tower_governor` |
| An ORM | SeaORM, if raw SQL becomes a burden |
| Drizzle as an optional feature | Deferred (thombruce/thombruce.com#28) |

Deliberately skipped: a plugin system, config files beyond environment
variables, a bespoke auth system.

## The second site: a guestbook with accounts

Built as an app to drive steps 3–5. When it is built without workarounds,
Sherwood's API is ready for crates.io (thombruce/thombruce.com#28; see
"crates.io readiness" below). A sibling directory in the workspace
(`guestbook/`), local only; a Fly volume would hold its SQLite file if it's
ever deployed.

**All five stages are done** (sherwood alpha.9).

The data model is three tables (users, SSH keys, entries), and it exercises
every feature the roadmap aims at:

| Feature | In the guestbook |
|---|---|
| Content tree | About and help pages, as on any Sherwood site |
| Database | Entries and users in SQLite via `sqlx`, migrations embedded |
| Forms | "Sign the book", with validation and CSRF protection |
| Sessions and auth | Signing needs an account; you can delete your own entries |
| Dynamic page on both frontends | The entry list on the web and over SSH |
| SSH key as identity | Add a public key on the web; `ssh` then greets you by name and lets you sign from the terminal |

### Stages

Each stage raises one engine question at a time.

1. **Read-only entries** on an HTTP page, seeded by a migration. The site
   wires `sqlx` itself and captures the pool in a route closure. Tests step 1
   in real use.
2. **Anonymous signing** through a web form: forms, validation, CSRF.
3. **Accounts**: `tower-sessions` and `axum-login`; signing requires login.
4. **Entries over SSH.** Forces step 5, dynamic pages in the TUI.
5. **SSH keys as identity**, then signing from the TUI. Forces the engine's
   SSH auth hook. TUI text input is the hardest part; a read-only greeting by
   name can come first. Done: keys are linked on the web at `/keys`,
   `Site::ssh_identity` recognises them, and the Book screen's `s` action
   (`Site::action`) signs from the terminal.

Stages 1–3 should need no engine change; if they do, steps 1 and 2 missed
something. Stages 4–5 are where the engine grows.

Stages 1–3 needed one engine change, `Site::nav` (alpha.4), and one Drizzle
fix, `:user-invalid`/`aria-invalid` form errors (drizzle-css 0.1.8). The
stylesheet fingerprint (alpha.5) came from verifying that fix. Rate limiting
(step 6, alpha.6) came from stage 3's login form. Stages 4–5 grew the engine
as planned: `Site::screen` (alpha.7), `Site::ssh_identity` (alpha.8) and
`Site::action` (alpha.9).

### Findings

Open:

1. ~~The page frame can't vary per request.~~ Resolved: `Site::frame(f)`,
   an async hook given a `FrameRequest` (the site's state, the path, request
   extensions such as axum-login's `AuthSession`) that returns extra nav
   markup. Content pages stay rendered at startup, with a marker the
   request's frame is spliced into; handlers' `page()` takes `&SiteContent`,
   which runs the hook when extracted; the 404 too. Over SSH the engine
   shows the signed-in name in the footer. The guestbook's nav reads "Signed
   in as ada · SSH keys · Log out", and `/book` no longer carries them.
   Chosen over client-side fetching (JavaScript, a flash, nothing for SSH)
   and an explicit frame argument to every `page()` call (boilerplate).
2. ~~Route state is repetitive.~~ Resolved: `Site::with_state(&CONTENT,
   state)` makes `Site<S>`, and the site's state is the router's state, so
   routes are plain axum handlers taking `State<S>` (and `FromRef` parts of
   it); the content comes through a `SiteContent` extractor. Screens and
   actions get `ctx.state`; the SSH lookup gets the state as its first
   argument. The guestbook's nine clones are one (for its auth layer,
   outside the site's state). A first version put state and content in a
   Sherwood `Ctx<S>` router state; review caught that the orphan rule then
   bars sites from `FromRef` (no substates, no extractors needing it), so the
   state stays the site's own type. Request extensions alone (`Extension<T>`)
   were rejected as checked only at runtime.
3. **Cross-origin protection could be an engine default.** Every site with
   forms needs the same `Sec-Fetch-Site`/`Origin` check the guestbook carries
   (`src/cross_origin.rs`). A default layer in the engine, opt-out for APIs,
   would make sites safe without thinking about it. Wait for a second site
   with forms before moving it.
4. **Sites can't build a `ScreenContext`** (it's `#[non_exhaustive]`), so a
   site tests its screen and action functions by calling their inner logic
   directly, as the guestbook does. Fine so far; a `ScreenContext::new` if
   sites need more.
5. **Never deployed.** The guestbook has only run locally, so a Fly volume
   for SQLite, `TRUSTED_PROXY_HEADER` with real traffic, and SSH behind Fly's
   proxy (step 6 part 3) are untested against an app. Deploying it, even
   briefly, would close that.

Resolved: registered routes couldn't join the nav (`Site::nav`, alpha.4);
Drizzle flagged untouched required fields and lost server-side errors
(drizzle-css 0.1.8); the stylesheet could be served stale after a deploy
(alpha.5); login attempts weren't rate-limited (`Site::rate_limit`, alpha.6;
the guestbook limits `/login` and `/signup` to 5 a minute).

### crates.io readiness

**Done: 0.10.0 is published** (2026-12-27, #35), and both sites depend on
`sherwood = "0.10"`. Releases from here: tag, then `cargo publish`.

The test was "a second site built without workarounds". The guestbook needed
none it couldn't remove: every engine gap it hit became an engine change.
What bore on publishing:

- **No open finding would change public API.** Route state (finding 2,
  `Site<S>`) and the per-request frame (finding 1, `Site::frame`, `page()`
  taking `&SiteContent`) did, and are settled. Everything else on the
  roadmap (forms, interactive screens, SSH limits, Drizzle as an optional
  feature) can land as additions.
- **Pre-1.0 allows breaking minors** (0.11 after 0.10), so publishing doesn't
  lock the API. But each break costs every site a migration, and today there
  are only two, both ours: changes are cheapest now.
- **Docs.** sherwood.thombruce.com is current (the stale 0.9 docs are
  replaced). The guide covers every `Site` builder method, `serve`/
  `export`, and testing a site (`load`, `router`, `SiteContent::new`,
  `MockConnectInfo` for rate limits).
