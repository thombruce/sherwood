// HTML pages: the shared shell, content pages (their bodies come from
// layouts/), and the 404.
use maud::{DOCTYPE, Markup, html};

use crate::assets;
use crate::content::{Content, Doc, Listing};
use crate::layouts;

// A full HTML document: doctype, head (stylesheet, title with the site name),
// generated nav, and `body` as the main content. Public so a site's dynamic
// routes render inside the same frame. The nav is derived from content (`nav`
// frontmatter), so it stays in sync.
#[must_use]
pub fn page(title: &str, body: &Markup, content: &Content) -> String {
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                link rel="stylesheet" href=(assets::stylesheet_href());
                title {
                    (title)
                    @if let Some(site) = content.site_name() { " · " (site) }
                }
            }
            body {
                nav {
                    @for (i, link) in content.nav.iter().enumerate() {
                        @if i > 0 { " · " }
                        a href=(link.path) { (link.label) }
                    }
                }
                main {
                    (body)
                }
            }
        }
    }
    .into_string()
}

// A doc as a full HTML document: its layout's body in the shell.
pub fn doc_page(doc: &Doc, content: &Content) -> String {
    page(&doc.title, &layouts::doc_html(doc, content), content)
}

// A directory listing as a full HTML document: its layout's body in the shell.
pub fn listing_page(listing: &Listing, content: &Content) -> String {
    page(
        &listing.title,
        &layouts::listing_html(listing, content),
        content,
    )
}

// The 404 document, sharing the same shell and nav.
pub fn not_found(content: &Content) -> String {
    page(
        "Not Found",
        &html! {
            h1 { "404" }
            p { "That page doesn’t exist." }
            p { a href="/" { "Go home" } }
        },
        content,
    )
}
