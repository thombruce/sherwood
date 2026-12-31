// HTML pages: the shared shell, content pages (their bodies come from
// layouts/), and the 404.
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};
use maud::{DOCTYPE, Markup, PreEscaped, html};

use crate::assets;
use crate::content::{Content, Doc, Listing};
use crate::htmx;
use crate::layouts;
use crate::routes::SiteContent;

// The per-request part of the nav (`Site::frame`): what a page shows after
// the content's nav links.
#[derive(Clone, Copy)]
pub enum Frame<'a> {
    // Nothing: no frame hook, or a static export.
    None,
    // A marker to splice the request's frame into later (`splice`): content
    // pages are rendered once, at startup.
    Marker,
    Markup(&'a Markup),
}

// Where a pre-rendered page's frame goes. An HTML comment, so a page served
// without splicing (it never is) would still be valid.
const FRAME_MARKER: &str = "<!--sherwood:frame-->";

// A full HTML document: doctype, head (Drizzle, then any site stylesheet; title with the site name),
// generated nav, and `body` as the main content. Public so a site's dynamic
// routes render inside the same frame: pass the handler's `SiteContent`, which
// also carries this request's part of the nav (`Site::frame`). The nav is
// derived from content (`nav` frontmatter), so it stays in sync.
#[must_use]
pub fn page(title: &str, body: &Markup, content: &SiteContent) -> String {
    let frame = content.frame().map_or(Frame::None, Frame::Markup);
    render(title, body, content, frame)
}

/// A page that says one thing, for "that's gone" or "can't be reached".
///
/// In order: `heading` (also the title), then `text` as an alert, then a
/// link back, `(href, label)`, with `status`. The `href` is the site's own
/// (trusted: not checked for `javascript:`).
///
/// ```
/// use axum::http::StatusCode;
/// use axum::response::Response;
/// use sherwood::{SiteContent, message};
///
/// async fn gone(content: SiteContent) -> Response {
///     message(&content, StatusCode::NOT_FOUND, "Events", "That event is gone.", ("/events", "Back to events"))
/// }
/// ```
#[must_use]
pub fn message(
    content: &SiteContent,
    status: StatusCode,
    heading: &str,
    text: &str,
    back: (&str, &str),
) -> Response {
    let (href, label) = back;
    let body = html! {
        h1 { (heading) }
        p role="alert" { (text) }
        p { a href=(href) { (label) } }
    };
    (status, Html(page(heading, &body, content))).into_response()
}

// The document itself, for `page` and the engine's own pages.
pub fn render(title: &str, body: &Markup, content: &Content, frame: Frame) -> String {
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                link rel="stylesheet" href=(assets::stylesheet_href());
                @if let Some(href) = content.assets.stylesheet_href() {
                    link rel="stylesheet" href=(href);
                }
                @if content.htmx {
                    meta name="htmx-config" content=(htmx::CONFIG);
                    script src=(htmx::script_href()) defer {}
                }
                title {
                    (title)
                    @if let Some(site) = content.site_name() { " · " (site) }
                }
            }
            body hx-boost=[content.htmx.then_some("true")] {
                nav {
                    @for (i, link) in content.nav.iter().enumerate() {
                        @if i > 0 { " · " }
                        a href=(link.path) { (link.label) }
                    }
                    @match frame {
                        Frame::None => {},
                        Frame::Marker => (PreEscaped(FRAME_MARKER)),
                        Frame::Markup(markup) => (separated(markup, content)),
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

// A frame after the nav links, set off like another nav item (if there are
// any links to follow).
fn separated(frame: &Markup, content: &Content) -> Markup {
    html! {
        @if !content.nav.is_empty() { " · " }
        (frame)
    }
}

// A pre-rendered page with this request's frame (or none) in place of its
// marker. The nav comes before `main`, so the first marker is the nav's, even
// if a doc's own HTML happens to contain the same comment.
pub fn splice(page: &str, content: &SiteContent) -> String {
    let fill = content
        .frame()
        .map(|markup| separated(markup, content).into_string())
        .unwrap_or_default();
    page.replacen(FRAME_MARKER, &fill, 1)
}

// A doc as a full HTML document: its layout's body in the shell.
pub fn doc_page(doc: &Doc, content: &Content, frame: Frame) -> String {
    render(&doc.title, &layouts::doc_html(doc, content), content, frame)
}

// A directory listing as a full HTML document: its layout's body in the shell.
pub fn listing_page(listing: &Listing, content: &Content, frame: Frame) -> String {
    render(
        &listing.title,
        &layouts::listing_html(listing, content),
        content,
        frame,
    )
}

// The 404 document, sharing the same shell and nav.
pub fn not_found(content: &Content, frame: Frame) -> String {
    render(
        "Not Found",
        &html! {
            h1 { "404" }
            p { "That page doesn’t exist." }
            p { a href="/" { "Go home" } }
        },
        content,
        frame,
    )
}
