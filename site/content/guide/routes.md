---
title: Dynamic routes
order: 2
---
# Dynamic routes

A route registered in code serves anything content can't: forms, counters, API endpoints. It takes precedence over content at the same path (that content is skipped with a warning).

A route is a function from the loaded content to an Axum `MethodRouter`:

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

A site with registered routes needs a server; it can't be [exported](/guide/deploying) as static files.
