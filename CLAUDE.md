# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Overview

Sherwood: a library crate for websites built from a Markdown content tree plus server-side routes, served from one binary as HTML (Axum + maud, styled by drizzle-css) and as a terminal UI over SSH (russh + ratatui). Extracted from thombruce.com, which is its main consumer and where its earlier history and PRs live (`thombruce/thombruce.com#N` in commit messages). Version 0.10 is a clean break from the Sailfish-based SSG of 0.9 (still at the `v0.9.0` tag), released as minors while pre-1.0. Consumed as a git dependency by tag; not yet on crates.io.

`ROADMAP.md` holds the plan, decisions and deferred work for growing Sherwood into a web-app framework; check it before adding framework features, and update it when a decision changes.

Sibling repos evolve together: `../thombruce.com` (consumer) and `../drizzle` (`drizzle-css`, the stylesheet served at `/style.css`). An API change here usually needs a matching change there.

## Commands

- `cargo build` / `cargo test --workspace` / `cargo fmt --all` / `cargo clippy --workspace --all-targets`
- `cargo run -p sherwood-site` serves the docs site locally; `cargo run -p sherwood-site -- _site` exports it

Rust edition 2024. Strict clippy config in `Cargo.toml` `[lints.clippy]`: panic-prone patterns (`unwrap_used`, `expect_used`, `panic`, `indexing_slicing`, `arithmetic_side_effects`, `as_conversions`, etc.) are **denied** — a long-running server must not panic. `pedantic`/`nursery` warn. `cargo clippy` must be clean. Test modules carry `#[allow(clippy::panic_in_result_fn)]`.

Tests live in `#[cfg(test)]` modules beside the code. Content-walk tests build in-memory `include_dir::Dir` fixtures; router tests drive `Site::router()` with `tower`'s `oneshot` against `fixtures/` (a small content tree, incl. a doc shadowed by a test-registered route and a doc selecting a test-registered layout).

## Architecture

- `lib.rs` — the public API: `Site::new(&CONTENT)` (or `Site::with_state(&CONTENT, state)`: `Site<S>`)`.route(path, MethodRouter<S>).nav(..).screen(..).action(..).ssh_identity(..).rate_limit(..).layer(..).layout(..).index_layout(..)` (routes are axum handlers: the router's state is the site's `S`, taken as `State<S>` or `FromRef` parts; content via the `SiteContent` extractor, from an extension `routes::app` adds; screens, actions and the SSH lookup get the state too; layers wrap every HTTP route) then `.serve()` (HTTP on `$PORT`, SSH on `$SSH_PORT`, graceful shutdown on SIGTERM/SIGINT), `.export(dir)` (static files; refuses registered routes), or `.load()` + `.router()` for tests. Also `Error` (the public error type) and the private `Config` (every env var the engine reads, parsed once in `serve`). `serve`/`export` install a default `tracing` subscriber (`try_init`). Re-exports `Action`, `ClientIp`, `Outcome`, `ScreenContext`, `SiteContent`, `SshKey`, `Content`, `DocLayout`/`IndexLayout`, `page`, `ratatui`.
- `content.rs` — `load(&Dir, Registry)` walks the tree into `Content { docs, listings, nav, home, layouts }`: files are docs, directories listings; frontmatter, per-directory schema (`required`/`sort`/`strict`, inherited per key, root = site-wide), layout resolution (`layout`, else nearest `default_layout`/`default_index_layout`), validated against the `Registry` (registered route paths win over content; layout names; `Site::nav` entries for routes, merged into the nav with `target: None`). Fails loudly on malformed content.
- `routes.rs` — `app()` builds the router: a pre-rendered route per doc and listing, `/style.css`, the site's registered routes (each with any `Site::rate_limit` layer on its `MethodRouter`), 404 fallback, site layers, `www_redirect`, the site-wide rate limit, request logging (`TraceLayer`, with `client`), then client-IP resolution (outermost).
- `view.rs` — `page()` (the shared HTML frame, title suffixed by the root `site` key), `doc_page`/`listing_page`/`not_found`.
- `layouts/` — `Layouts` (runtime set: built-in `post` plus the site's), `DocLayout`/`IndexLayout`, the dispatchers with built-in fallbacks (`default.rs`), and public helpers for writing layouts.
- `markdown.rs` — Markdown → HTML / plain text (pulldown-cmark).
- `ssh.rs` — the SSH/TUI frontend: Doc, Listing and Route screens, nav keys (a route's entry gets one only if it has a `Site::screen`, matched by path), pagination, scrolling; renders via ratatui into a `Vec` drained down the channel. Input goes through `input::Decoder`; on a Route screen an action key opens a `Prompt` (every key is text until Enter/Esc; Ctrl-C/D still quit), submitted in the async `data` handler. A Route screen's text is loaded in the async `data` handler before the redraw (`App::needs_load`), and reloaded with `r`. Host key passed in from `Config` (`$SSH_HOST_KEY`), else ephemeral.
- `input.rs` — `Key`, the `Decoder` from SSH bytes to keys (UTF-8 and CSI/SS3 sequences carried across reads, a sequence capped at `MAX_SEQUENCE` bytes so the carry stays bounded; ESC + key → `Key::Alt`; control bytes dropped), and `LineInput` (a capped one-line editor refusing control, bidi and separator characters). Internal; the groundwork for ROADMAP step 7.
- `identity.rs` — `SshKey` (public: normalised OpenSSH form + SHA256 fingerprint, `parse`) and the boxed `Site::ssh_identity` lookup, run with a 2s timeout. With a lookup, `max_auth_attempts` is 32 (`MAX_AUTH_ATTEMPTS`): russh 0.62.7 disconnects at the cap, and "none" plus each unlinked key counts. `ssh.rs`'s auth handlers use it: with a lookup, reject `none`, accept every offered key, identify after signature verification (unlinked → reject so the client tries its next), keyboard-interactive accepted as anonymous; methods limited to publickey and keyboard-interactive.
- `screen.rs` — `ScreenContext` (public, non-exhaustive) and the boxed screen functions `Site::screen` registers; `load` applies a 10s timeout and turns errors into a logged message.
- `client_ip.rs` — `ClientIp` (public extractor) and the outermost layer that resolves it: the `$TRUSTED_PROXY_HEADER` value's last entry if configured and present, else the peer from `ConnectInfo` (`serve` uses `into_make_service_with_connect_info`). Tests add `MockConnectInfo`.
- `rate_limit.rs` — `Site::rate_limit`'s per-route limiters (`limit_unsafe`, unsafe methods only, layered onto that route's `MethodRouter`; built in the builder, swept from `serve`) and the default per-client HTTP limit (`governor` keyed limiter on `ClientIp`, IPv6 by /64; 429 + `Retry-After`), built in `serve` from `$RATE_LIMIT` and a sweep every minute (`retain_recent`) so idle clients are forgotten. Only public addresses are limited (`is_public`): private, loopback, link-local, CGNAT and IPv6 unique-local clients are proxies or local machines, passed with a one-time warning. Requests without `ClientIp` (tests) aren't limited either.
- `assets.rs` — serves drizzle-css's `CSS_MIN`, fingerprinted: pages link `/style.css?v=<hash>` (`stylesheet_href`), served `immutable`; any other query gets `no-cache`.
- `site/` — the docs site (`sherwood-site`, unpublished workspace member on `path = ".."`), exported and deployed to GitHub Pages at sherwood.thombruce.com by `.github/workflows/pages.yml` on push to `main`. Update its `content/` alongside API changes.
