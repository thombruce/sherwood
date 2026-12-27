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

## Assets

A site's own files (scripts, a stylesheet, images, fonts) go in a directory beside `content/`, embedded like it, and are served under `/assets/`:

```rust
static ASSETS: Dir = include_dir!("$CARGO_MANIFEST_DIR/assets");

Site::new(&CONTENT)
    .assets(&ASSETS)
    .stylesheet("app.css") // linked on every page, after Drizzle's
```

Link a file with `content.asset_href("js/app.js")`, from a route's `SiteContent` or a listing layout's `&Content`. The URL carries a fingerprint of the file (`/assets/js/app.js?v=…`), so it's cached for good and changes when the file does. A path that isn't an asset gets no fingerprint, and 404s. There's no bundler: write plain ES modules (`script type="module"`, deferred wherever it sits) and vendor any library as a file. Content and registered routes can't also live under `/assets/`; `load` fails if they do, as it does for a stylesheet that isn't an asset.

## SSH layouts

The layouts above fill the body of each page; over SSH the engine draws everything around it (the reading column, the footer, the nav keys). A site that wants a different terminal UI altogether replaces that with `Site::ssh_layout`: it draws the whole screen and gets every key, while the engine keeps SSH, sign-in, sizing and output. Ctrl-C and Ctrl-D always quit.

```rust
use sherwood::ratatui::{Frame, layout::{Constraint, Layout}, text::Line};
use sherwood::tui::{Key, LineInput, PageView, SshLayout, Step};
use sherwood::{Content, ScreenContext};

struct Shell {
    content: std::sync::Arc<Content>,
    path: String,
    page: PageView,
    line: LineInput,
}

impl SshLayout for Shell {
    fn draw(&mut self, frame: &mut Frame) {
        let [body, prompt] =
            Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(frame.area());
        let text = self.content.terminal_text(&self.path).unwrap_or_default();
        self.page.render(frame, body, text);
        frame.render_widget(Line::from(format!("$ {}", self.line.text())), prompt);
        let cursor = Line::from(format!("$ {}", self.line.before_cursor())).width();
        let cursor = u16::try_from(cursor).unwrap_or(u16::MAX);
        frame.set_cursor_position((prompt.x.saturating_add(cursor), prompt.y));
    }

    fn key(&mut self, key: Key) -> Step {
        if self.page.key(key) {
            return Step::Stay; // Up/Down scroll the page
        }
        if key == Key::Enter {
            match self.line.take().trim() {
                "exit" => return Step::Quit,
                // …other commands; `cd` sets `self.path` and calls `self.page.to_top()`
                _ => {}
            }
        }
        self.line.edit(key);
        Step::Stay
    }
}

Site::new(&CONTENT).ssh_layout(|ctx: ScreenContext| Shell {
    content: ctx.content,
    path: "/".to_owned(),
    page: PageView::new(),
    line: LineInput::new(200),
})
```

The building blocks, in `sherwood::tui`:

- **`Key`**: a decoded key, including Tab (for completion, say), Home, End and Delete. Ctrl-C and Ctrl-D never arrive: they always quit. More keys may be added, so `match` with a wildcard arm.
- **`LineInput`**: a one-line editor (typing, Backspace, Delete, Left/Right, Home/End, Ctrl-U clears) that refuses control characters. `before_cursor()` places the terminal cursor; `take()` empties it after Enter.
- **`PageView`**: a page of text drawn wrapped into an area, with its scroll kept within the text. `key()` handles Up/Down (a line) and PageUp/PageDown (a screen).
- **`Content::terminal_text(path)`**: a page's terminal rendering: a doc through its layout, a listing as its intro and every entry.

The factory gets a `ScreenContext` (the site's state, the content, and who's visiting) when a session's shell opens. `Site::screen` and `Site::action` belong to the default layout, so a site's own doesn't show them.
