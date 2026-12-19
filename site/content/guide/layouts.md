---
title: Layouts
order: 3
---
# Layouts

A layout renders a page's body. It holds an HTML version (maud) and an optional terminal version (ratatui) side by side; without a terminal version, SSH falls back to the built-in rendering, so a layout can never break the terminal UI.

Sherwood ships `post`: title, date byline, body. Pages select a layout with the `layout` key, or inherit a directory's `default_layout`.

Register your own with `Site::layout` for pages or `Site::index_layout` for listings. One named like a built-in replaces it.

```rust
use sherwood::DocLayout;

const SHOUT: DocLayout = DocLayout {
    name: "shout",
    html: |_doc| maud::html! { "LOUD" },
    text: None,
};

Site::new(&CONTENT).layout(SHOUT)
```

Build layouts from the `sherwood::layouts` helpers and `sherwood::markdown`, and use the re-exported `sherwood::ratatui` so versions match. [thombruce.com's `src/layouts/`](https://github.com/thombruce/thombruce.com/tree/main/src/layouts) has real examples.
