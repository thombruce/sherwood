---
title: Home
site: Sherwood
nav: Home
order: 0
---
# Sherwood

Websites from a Markdown content tree plus server-side routes, served from one Rust binary two ways:

- **HTTP**: HTML rendered with [Axum](https://github.com/tokio-rs/axum) and [maud](https://maud.lambda.xyz), styled with the classless [drizzle-css](https://crates.io/crates/drizzle-css).
- **SSH**: the same content as a terminal UI, built with [russh](https://github.com/Eugeny/russh) and [ratatui](https://ratatui.rs).

The directory structure *is* the site: every Markdown file is a page and every directory a listing, so there are no routes to wire up and no nav to maintain. A site with no routes of its own can also be exported as static files, which is how these docs are published.

Sherwood powers [thombruce.com](https://thombruce.com) (`ssh thombruce.com`).

- [Getting started](/getting-started)
- [Guide](/guide)
- [Source on GitHub](https://github.com/thombruce/sherwood)

> **0.10 is a clean break.** Sherwood 0.9 and earlier was a Sailfish-based static site generator; it lives on at the [`v0.9.0`](https://github.com/thombruce/sherwood/tree/v0.9.0) tag.
