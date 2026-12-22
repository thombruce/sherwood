# Roadmap: from content site to web-app framework

Sherwood serves a Markdown content tree as HTML and as a terminal UI over SSH,
and exports it as static files. It cannot yet back a web app: there is no way
to give routes shared state, no database, no sessions or auth, and dynamic
routes exist over HTTP only. This document records the plan for closing that
gap, the decisions behind it, and what is deliberately deferred.

Tracked alongside thombruce/thombruce.com#28 (the road to crates.io).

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

- **Closures over generic state.** Generic `Site<S>` with `State<S>` extractors
  is more idiomatic axum but changes `Site`'s type and every handler
  signature. Closures are the smaller change and keep `Site` non-generic.
  Revisit if sites end up cloning the same handful of values into every route.
- **No `Site::merge(Router)` yet.** axum's `Router` doesn't expose its paths,
  so a merged router can't be checked against content, and axum *panics* on
  overlapping routes: a content file could stop the server booting. It also
  panics merging a router that has its own fallback, and Sherwood always sets
  one. Closure
  routes cover what merge would. If a site needs to mount a ready-made router,
  add `Site::nest(prefix, Router)` instead, reserving the whole prefix so
  content under it is skipped like a registered route.

### 2. Config, errors, observability

- A `Config` struct gathering ports, SSH host key and anything a site adds
  (`DATABASE_URL`, secrets), read from the environment
  (thombruce/thombruce.com#10).
- A real error type (`thiserror`) replacing `String`.
- `tracing` + `tracing-subscriber`; `tower-http`'s `TraceLayer` and
  `CompressionLayer`.

### 3. Database

- **`sqlx`**: async, compile-time-checked SQL, SQLite and Postgres,
  `sqlx::migrate!` embeds migrations in the binary.
- **SQLite by default** (Fly volume; LiteFS or Turso if replication is ever
  needed). Postgres remains available through the same crate.
- In the engine, at most an optional `db` feature: a pool in state and
  migrations run at startup. Until a second site needs it, sites wire sqlx
  themselves through step 1.

### 4. Sessions, auth, forms

- Sessions: `tower-sessions` + `tower-sessions-sqlx-store`.
- Auth: `axum-login`; passwords with `password-auth` (argon2); `oauth2` for
  third-party sign-in if wanted.
- Forms: axum's `Form` + `serde`, `validator` for field checks, CSRF protection
  (`axum_csrf` or a same-site cookie token).
- **SSH keys as identity.** russh already authenticates by public key. Linking
  a key to an account lets one user be signed in on both frontends. This is
  Sherwood-specific and belongs in the engine.

### 5. Dynamic pages over SSH

The hardest design problem; to be solved against a real app, not in advance.
Candidates:

- Routes return a neutral view model (Markdown, or a small node tree) that both
  the HTML and TUI renderers consume.
- Routes optionally register a ratatui screen alongside their HTTP handler.

## Decisions

| Decision | Choice | Rejected | Why |
|---|---|---|---|
| Ecosystem stance | Expose axum/tower | Sherwood-specific wrappers | Existing crates are mature; wrappers add API to maintain and block access |
| Database access | `sqlx` | Diesel, SeaORM | Async-native, compile-time checks, embedded migrations. Diesel is sync. SeaORM sits on sqlx and can be added later |
| ORM | None | Any | Raw SQL is enough until it isn't; an ORM is an easy later addition, a hard removal |
| Default database | SQLite | Postgres-first | Fits one binary on one machine; no extra service |
| Auth | `axum-login` + `tower-sessions` | Home-grown | Security code should be the widely reviewed kind |
| Engine-owned features | SSH identity, SSH parity for dynamic pages | DB, auth, forms in core | Only the two-frontend concerns are unique to Sherwood |
| Driver | Second site built as an app | Designing the API up front | Matches "API grows from what sites need" |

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

## The second site

Build it as an app, e.g. a guestbook or link board: database writes, forms,
login (including by SSH key), and a dynamic page shown on both frontends. When
it is built without workarounds, Sherwood's API is ready for crates.io
(thombruce/thombruce.com#28).
