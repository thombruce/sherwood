---
title: Testing
order: 5
---
# Testing

A site is tested without a port: build its router and send it requests with `tower`'s `oneshot`. Everything the router does at runtime runs: content pages, your routes and their state, layers (sessions, auth), the frame, the 404.

```toml
[dev-dependencies]
sherwood = { version = "0.11.5", features = ["testing"] }
tower = { version = "0.5", features = ["util"] }
```

`sherwood::testing` builds requests as a browser sends them, and reads a response's body: `get(uri)`; `post(uri, form)`, a form post from the same site, so it passes the cross-origin check (`get_builder` and `post_builder` to add a `Cookie`); `htmx(request)`, as htmx sends it for part of a page; and `body_string(response)`.

Build the `Site` in a function, so `main` and the tests share it:

```rust
fn site() -> Site {
    Site::new(&CONTENT).route("/hello", get(hello))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use sherwood::testing::{BoxError, body_string, get};
    use tower::ServiceExt; // for `oneshot`

    type TestResult = Result<(), BoxError>;

    #[test]
    fn content_loads() -> TestResult {
        site().load()?;
        Ok(())
    }

    #[tokio::test]
    async fn hello_is_served() -> TestResult {
        let site = site();
        let app = site.router(&site.load()?);
        let res = app.oneshot(get("/hello")?).await?;
        assert_eq!(res.status(), StatusCode::OK);
        assert!(body_string(res).await?.contains("<h1>Hello</h1>"));
        Ok(())
    }
}
```

- **`load()`** runs the checks `serve` runs at startup (frontmatter, names, route clashes, layout names) and returns the `Content`: `docs`, `listings` and `nav`. A `content_loads` test catches broken content in CI rather than at deploy. Loop over `docs` and `listings` to check every page is served.
- **`router(&content)`** is the HTTP app `serve` runs, without a port. `oneshot` takes it by value, so `app.clone().oneshot(…)` for several requests.

## State

A site built with `Site::with_state` takes its state as an argument, so a test passes its own: an in-memory database, say.

```rust
fn site(pool: SqlitePool) -> Site<SqlitePool> {
    Site::with_state(&CONTENT, pool).route("/guests", get(guests))
}

// In a test:
let pool = SqlitePool::connect("sqlite::memory:").await?;
let site = site(pool);
let app = site.router(&site.load()?);
```

## Sessions

There's no browser to keep cookies: read `Set-Cookie` from one response and send it as `Cookie` on the next (`get_builder(uri)` or `post_builder(uri)`, then `.header(COOKIE, …)`). A post made otherwise needs the header a browser sends to pass the cross-origin check (`Sec-Fetch-Site: same-origin`), which `post` adds.

## Rate limits

Limits key on the client's address, which `serve` gets from the connection. A test has none, so nothing is limited. To test `Site::rate_limit`, give the router one with axum's `MockConnectInfo`, and make it public, since private addresses are never limited:

```rust
use axum::extract::connect_info::MockConnectInfo;
use std::net::SocketAddr;

let app = site
    .router(&site.load()?)
    .layer(MockConnectInfo(SocketAddr::from(([203, 0, 113, 7], 4000))));
```

The site-wide limit (`$RATE_LIMIT`) is added by `serve`, not `router`, so it never applies in tests.

## Calling a handler directly

`SiteContent::new(content)` builds the extractor outside a request, with no frame:

```rust
let content = site().load()?;
let html = hello(SiteContent::new(content)).await;
```

## Screens and hooks

`ScreenContext` and `FrameRequest` can't be built outside the engine. Keep the logic of a screen, action or frame in a plain function of your state and test that; the registered closure just calls it. A frame also shows in every page's nav, so a router test can check it there.

## SSH screens and actions

With accounts, `sherwood::testing::screen_context` builds what an SSH visitor's screens and actions get, and `screen` and `act` run what your site registered by path and key, as that visitor would. See [Accounts](/guide/accounts/) for an example.
