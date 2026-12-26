---
title: Dynamic routes
order: 2
---
# Dynamic routes

A route registered in code serves anything content can't: forms, counters, API endpoints. It takes precedence over content at the same path (that content is skipped with a warning). Registering a path twice, or `/style.css` (the engine's), fails at load.

A route is a function (or closure) from the loaded content to an Axum `MethodRouter`:

```rust
use std::sync::Arc;
use axum::routing::{MethodRouter, get};
use sherwood::{Content, page};

fn hello(content: Arc<Content>) -> MethodRouter {
    get(move || {
        let html = page("Hello", &maud::html! { h1 { "Hello" } }, &content);
        async move { axum::response::Html(html) }
    })
}

Site::new(&CONTENT).route("/hello", hello)
```

`page` wraps a body in the same frame as every other page: head, stylesheet, and nav. Add `axum` and `maud` to your dependencies to write routes.

To list a route in the nav, give it a label and an `order`; it sorts among content's `nav`/`order` entries:

```rust
Site::new(&CONTENT).route("/hello", hello).nav("/hello", "Hello", 2)
```

The path must be a registered route with no other nav entry, or the site fails to load. Routes don't render over SSH yet, so their nav entries appear on the web only.

A route can be a closure, so it can use state built in your `main`: a database pool, a client, config. Clone it into each handler:

```rust
let pool = connect().await?;
Site::new(&CONTENT).route("/guests", move |content| {
    let pool = pool.clone();
    get(move || guests(pool.clone(), Arc::clone(&content)))
})
```

A site with registered routes needs a server; it can't be [exported](/guide/deploying) as static files.

## Middleware

`Site::layer` applies a tower layer (sessions, auth, compression) to every HTTP route, content pages and the 404 included. Later calls wrap earlier ones. It's HTTP only: the SSH frontend and `export` don't pass through it. Layers run after routing, so one that rewrites the URI (like `NormalizePath`) won't change which route matches.

Requests are already logged. A handler or layer can read the client's address with the `sherwood::ClientIp` extractor (see [deploying](/guide/deploying) for proxies). Compression, for example:

```rust
Site::new(&CONTENT).layer(tower_http::compression::CompressionLayer::new())
```
