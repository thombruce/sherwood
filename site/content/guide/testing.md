---
title: Testing
order: 5
---
# Testing

A site is tested without a port: build its router and send it requests with `tower`'s `oneshot`. Everything the router does at runtime runs: content pages, your routes and their state, layers (sessions, auth), the frame, the 404.

```toml
[dev-dependencies]
tower = { version = "0.5", features = ["util"] }
```

Build the `Site` in a function, so `main` and the tests share it:

```rust
fn site() -> Site {
    Site::new(&CONTENT).route("/hello", get(hello))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt; // for `oneshot`

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn content_loads() -> TestResult {
        site().load()?;
        Ok(())
    }

    #[tokio::test]
    async fn hello_is_served() -> TestResult {
        let site = site();
        let app = site.router(&site.load()?);
        let res = app
            .oneshot(Request::builder().uri("/hello").body(Body::empty())?)
            .await?;
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), usize::MAX).await?;
        assert!(String::from_utf8(body.to_vec())?.contains("<h1>Hello</h1>"));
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

There's no browser to keep cookies: read `Set-Cookie` from one response and send it as `Cookie` on the next. Unsafe requests through a cross-origin check need the header a browser would send (`Sec-Fetch-Site: same-origin`).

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
