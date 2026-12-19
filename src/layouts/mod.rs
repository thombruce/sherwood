//! Layouts: named templates that render a page's body, selected by the
//! `layout` / `default_layout` / `default_index_layout` frontmatter keys.
//!
//! One file per layout, holding **both** versions side by side: HTML (maud),
//! which `view.rs` wraps in the page shell, and terminal text (ratatui), which
//! `ssh.rs` puts on screen. A layout without a terminal version falls back to
//! the built-in one over SSH, so it can never break the SSH frontend.
//!
//! The engine ships `post`. A site adds its own with `Site::layout` /
//! `Site::index_layout` (same name replaces a built-in), building them from
//! the helpers here and `crate::markdown`. Content may only select names in
//! the site's `Layouts` (checked at startup).

mod default;
mod post;

use maud::{Markup, PreEscaped, html};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Text};

use crate::content::{Content, Doc, Entry, Listing};
use crate::markdown;

// A layout for docs.
#[derive(Clone, Copy)]
pub struct DocLayout {
    pub name: &'static str,
    pub html: fn(&Doc) -> Markup,
    // Terminal version; None uses the built-in one over SSH.
    pub text: Option<fn(&Doc) -> Text<'static>>,
}

// A layout for listings. Over SSH a listing keeps its numbered entries (the
// digit keys select them), so its terminal version can't replace the screen:
// it adds detail lines under each entry instead.
#[derive(Clone, Copy)]
pub struct IndexLayout {
    pub name: &'static str,
    pub html: fn(&Listing, &Content) -> Markup,
    pub detail: Option<fn(&Entry, &Content) -> Vec<String>>,
}

// The layouts content may select: the built-ins plus the site's own.
#[derive(Clone)]
pub struct Layouts {
    doc: Vec<DocLayout>,
    index: Vec<IndexLayout>,
}

impl Default for Layouts {
    fn default() -> Self {
        Self {
            doc: vec![post::LAYOUT],
            index: Vec::new(),
        }
    }
}

impl Layouts {
    // Add a doc layout, replacing any of the same name.
    pub(crate) fn add_doc(&mut self, layout: DocLayout) {
        self.doc.retain(|l| l.name != layout.name);
        self.doc.push(layout);
    }

    // Add a listing layout, replacing any of the same name.
    pub(crate) fn add_index(&mut self, layout: IndexLayout) {
        self.index.retain(|l| l.name != layout.name);
        self.index.push(layout);
    }

    // Names content may select, for validating it at load time.
    pub(crate) fn doc_names(&self) -> Vec<&'static str> {
        self.doc.iter().map(|l| l.name).collect()
    }

    pub(crate) fn index_names(&self) -> Vec<&'static str> {
        self.index.iter().map(|l| l.name).collect()
    }

    fn doc_layout(&self, doc: &Doc) -> Option<&DocLayout> {
        self.doc
            .iter()
            .find(|l| Some(l.name) == doc.layout.as_deref())
    }

    fn index_layout(&self, listing: &Listing) -> Option<&IndexLayout> {
        self.index
            .iter()
            .find(|l| Some(l.name) == listing.layout.as_deref())
    }
}

// A doc's body as HTML, by its layout or the built-in.
pub(crate) fn doc_html(doc: &Doc, content: &Content) -> Markup {
    content
        .layouts
        .doc_layout(doc)
        .map_or_else(|| default::doc_html(doc), |l| (l.html)(doc))
}

// A doc's body as terminal text, by its layout's terminal version or the
// built-in.
pub(crate) fn doc_text(doc: &Doc, content: &Content) -> Text<'static> {
    content
        .layouts
        .doc_layout(doc)
        .and_then(|l| l.text)
        .map_or_else(|| default::doc_text(doc), |text| text(doc))
}

// A listing's body as HTML, by its layout or the built-in.
pub(crate) fn listing_html(listing: &Listing, content: &Content) -> Markup {
    content.layouts.index_layout(listing).map_or_else(
        || default::listing_html(listing, content),
        |l| (l.html)(listing, content),
    )
}

// Extra lines under a listing entry over SSH, from the listing's layout.
pub(crate) fn entry_detail(listing: &Listing, entry: &Entry, content: &Content) -> Vec<String> {
    content
        .layouts
        .index_layout(listing)
        .and_then(|l| l.detail)
        .map(|detail| detail(entry, content))
        .unwrap_or_default()
}

// Helpers for writing layouts, the engine's and a site's.

// A listing's intro, or its title as a heading if it has none.
#[must_use]
pub fn listing_intro(listing: &Listing) -> Markup {
    html! {
        @if listing.intro.trim().is_empty() {
            h1 { (listing.title) }
        } @else {
            (PreEscaped(markdown::html(&listing.intro)))
        }
    }
}

// A terminal title line: bold.
#[must_use]
pub fn title_line(title: &str) -> Line<'static> {
    Line::styled(
        title.to_owned(),
        Style::default().add_modifier(Modifier::BOLD),
    )
}

// A secondary terminal line (date, details): dimmed.
#[must_use]
pub fn dim_line(text: String) -> Line<'static> {
    Line::styled(text, Style::default().add_modifier(Modifier::DIM))
}

// Markdown as terminal text lines, to follow a layout's header lines.
#[must_use]
pub fn body_lines(markdown: &str) -> Vec<Line<'static>> {
    Text::from(markdown::text(markdown)).lines
}
