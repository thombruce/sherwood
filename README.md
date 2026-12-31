# Sherwood

Websites from a Markdown content tree plus server-side routes, served from one binary two ways:

- **HTTP**: HTML rendered with [Axum](https://github.com/tokio-rs/axum) and [maud](https://maud.lambda.xyz), styled with the classless-first [drizzle-css](https://crates.io/crates/drizzle-css).
- **SSH**: the same content as a terminal UI, built with [russh](https://github.com/Eugeny/russh) and [ratatui](https://ratatui.rs).

The directory structure *is* the site: every Markdown file is a page and every directory a listing, so there are no routes to wire up and no nav to maintain. It powers [thombruce.com](https://github.com/thombruce/thombruce.com) (`ssh thombruce.com`).

> **0.10 is a clean break.** Sherwood 0.9 and earlier was a Sailfish-based static site generator; it lives on at the [`v0.9.0`](https://github.com/thombruce/sherwood/tree/v0.9.0) tag.

## Usage

```toml
[dependencies]
sherwood = "0.11"
include_dir = "0.7"
tokio = { version = "1", features = ["full"] }
```

```rust
use include_dir::{Dir, include_dir};
use sherwood::Site;

static CONTENT: Dir = include_dir!("$CARGO_MANIFEST_DIR/content");

#[tokio::main]
async fn main() -> Result<(), sherwood::Error> {
    Site::new(&CONTENT).serve().await
}
```

HTTP listens on `$PORT` (default 3000), SSH on `$SSH_PORT` (default 2222). Set `$SSH_HOST_KEY` to an OpenSSH-format private key in production so the host fingerprint stays stable; without it, an ephemeral key is generated on each start. Logs go to stderr, filtered by `$RUST_LOG` (default `info`): startup, one line per HTTP request, and warnings. `RUST_LOG=info,tower_http=warn` drops the request lines. Install your own `tracing` subscriber before calling `serve` or `export` to replace the default. `$TRUSTED_PROXY_HEADER` names the header a proxy puts the client's address in (`Fly-Client-IP` on Fly.io); unset, none is trusted. `$RATE_LIMIT` caps HTTP requests a minute per public client (default 600; `off` disables); behind a proxy it needs `$TRUSTED_PROXY_HEADER`.

## Content

```
content/index.md        → /              (the home page)
content/about.md        → /about
content/blog/           → /blog          (a listing of everything inside)
content/blog/index.md   → optional: the listing's title, nav entry, and intro
content/blog/hello.md   → /blog/hello
```

- Names are lowercase letters, digits, and hyphens. `_`- and `.`-prefixed entries and non-Markdown files are ignored.
- Frontmatter is optional flat `key: value`. Built-ins: `title` (else the first `# heading`, else the filename), `nav` + `order` (adds a nav entry), `date`, `layout`.
- A directory's `index.md` may set rules for the pages beneath it, each inherited until overridden: `required` (comma-separated keys), `sort` (`key` or `-key`), `strict` (reject unknown keys), `default_layout`, `default_index_layout`. Rules in the root `index.md` apply site-wide.
- The root `index.md`'s `site` key names the site, shown after every page title.
- Malformed frontmatter, bad names, and two files claiming one route stop the server at startup with an error naming the file.

## Dynamic routes

A route registered in code takes precedence over content at the same path.

```rust
use axum::{response::Html, routing::get};
use sherwood::{SiteContent, page};

async fn hello(content: SiteContent) -> Html<String> {
    Html(page("Hello", &maud::html! { h1 { "Hello" } }, &content))
}

Site::new(&CONTENT).route("/hello", get(hello))
```

`page` wraps a body in the same frame as every other page: head, stylesheet, and nav. `Site::with_state(&CONTENT, state)` makes the site's own state (a DB pool, config) the router's state, taken with Axum's `State` (and `FromRef` parts of it), and hands it to screens, actions and the SSH lookup too; `Site::nav(path, label)` lists a route in the nav (after content's entries, in call order; `Site::nav_at(path, label, order)` to place one among them), `Site::screen(path, f)` gives it a terminal version so it opens over SSH, `Site::action(path, Action, f)` lets visitors act from it, `Site::ssh_identity(f)` recognises SSH visitors by their key, `Site::frame(f)` adds a per-visitor part to every page's nav, `Site::ssh_layout(f)` replaces the SSH frontend's layout with the site's own (from `sherwood::tui`'s components), `Site::rate_limit(path, per_minute)` gives a route's form posts a tighter limit, and `Site::layer` applies a tower layer (sessions, auth, compression) to every HTTP route.

## Layouts

A layout renders a page's body, with an HTML version (maud) and an optional terminal version (ratatui) side by side. Sherwood ships `post` (title, date byline, body). Register your own with `Site::layout` (pages) or `Site::index_layout` (listings); one named like a built-in replaces it. Build them from `sherwood::layouts` helpers and `sherwood::markdown`, and use the re-exported `sherwood::ratatui` so versions match. See [thombruce.com's `src/layouts/`](https://github.com/thombruce/thombruce.com/tree/main/src/layouts) for examples.

## License

MIT
