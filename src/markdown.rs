//! Markdown rendering, shared by the layouts, the HTML views, and the SSH
//! frontend: the same source rendered to HTML or to plain terminal text.

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd, html::push_html};

// CommonMark plus task lists (`- [ ] item`, `- [x] done`), which render as a
// disabled checkbox first in the item: the shape Drizzle styles as a
// checklist.
pub(crate) fn parser(markdown: &str) -> Parser<'_> {
    Parser::new_ext(markdown, Options::ENABLE_TASKLISTS)
}

// Markdown -> HTML string.
#[must_use]
pub fn html(markdown: &str) -> String {
    let mut out = String::new();
    push_html(&mut out, parser(markdown));
    out
}

// Markdown -> plain text. Drops syntax markers; blocks separated by blank
// lines, list items prefixed with a bullet, task list items with a box.
// ponytail: ordered lists render as bullets too; number them if it matters.
#[must_use]
pub fn text(markdown: &str) -> String {
    let mut out = String::new();
    for event in parser(markdown) {
        match event {
            Event::Text(t) | Event::Code(t) => out.push_str(&t),
            Event::Start(Tag::Item) => out.push_str("- "),
            Event::TaskListMarker(done) => out.push_str(if done { "☑ " } else { "☐ " }),
            Event::SoftBreak | Event::HardBreak | Event::End(TagEnd::Item | TagEnd::List(_)) => {
                out.push('\n');
            }
            Event::End(TagEnd::Paragraph | TagEnd::Heading(_)) => out.push_str("\n\n"),
            _ => {}
        }
    }
    out.trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::{html, text};

    #[test]
    fn text_strips_syntax_and_bullets_lists() {
        let out = text("# Title\n\nHello\n\n1. one\n2. two");
        assert!(out.contains("Title"), "heading text kept");
        assert!(!out.contains('#'), "heading marker dropped");
        assert!(out.contains("Hello"));
        assert!(
            out.contains("- one") && out.contains("- two"),
            "items bulleted"
        );
    }

    #[test]
    fn task_lists_render_as_checkboxes_and_boxes() {
        let markdown = "- [ ] Write tests\n- [x] Build bundler\n- plain";
        let out = html(markdown);
        // A disabled checkbox first in each task item: Drizzle's checklist.
        assert!(
            out.contains(r#"<li><input disabled="" type="checkbox"/>"#),
            "{out}"
        );
        assert!(
            out.contains(r#"<input disabled="" type="checkbox" checked=""/>"#),
            "{out}"
        );
        assert!(!out.contains("[ ]"), "{out}");
        let out = text(markdown);
        assert_eq!(out, "- ☐ Write tests\n- ☑ Build bundler\n- plain");
        // A loose list (blank lines between items) wraps each item in a
        // paragraph, checkbox included; still a checkbox, never "[ ]".
        let loose = html("- [ ] Write tests\n\n- [x] Build bundler");
        assert!(
            loose.contains("<li>\n<p><input disabled=\"\" type=\"checkbox\"/>"),
            "{loose}"
        );
        assert!(!loose.contains("[ ]"), "{loose}");
    }
}
