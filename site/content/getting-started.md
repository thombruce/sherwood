---
title: Getting started
nav: Getting started
order: 1
---
# Getting started

Sherwood is pre-release and consumed from GitHub by tag; it isn't on crates.io yet.

```toml
[dependencies]
sherwood = { git = "https://github.com/thombruce/sherwood", tag = "v0.10.0-alpha.2" }
include_dir = "0.7"
tokio = { version = "1", features = ["full"] }
```

Embed your `content/` directory and hand it to a `Site`:

```rust
use include_dir::{Dir, include_dir};
use sherwood::Site;

static CONTENT: Dir = include_dir!("$CARGO_MANIFEST_DIR/content");

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    Site::new(&CONTENT).serve().await
}
```

Add a home page at `content/index.md`, naming the site with the `site` key:

```markdown
---
site: My Site
---
# Hello
```

`cargo run`, then open <http://localhost:3000>, or `ssh -p 2222 localhost` for the terminal version.

Next: how [content](/guide/content) becomes pages.
