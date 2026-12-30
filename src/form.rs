// Form fields' error messages, marked up so a screen reader hears them with
// the field and Drizzle shows the field as invalid.

use maud::{Markup, html};

/// The id of `field`'s error message: `"title"` gives `"title-error"`. Put
/// it in the input's `aria-describedby` while the message shows, with
/// `aria-invalid="true"`.
#[must_use]
pub fn error_id(field: &str) -> String {
    format!("{field}-error")
}

/// `field`'s error message: an alert, with the id [`error_id`] gives, for
/// the input to name.
///
/// ```ignore
/// @if let Some(message) = problem {
///     (sherwood::form::error("title", message))
/// }
/// input id="title" name="title" aria-invalid=[problem.map(|_| "true")]
///     aria-describedby=[problem.map(|_| sherwood::form::error_id("title"))];
/// ```
#[must_use]
pub fn error(field: &str, message: &str) -> Markup {
    html! { div id=(error_id(field)) role="alert" { (message) } }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_error_is_an_alert_its_field_can_name() {
        assert_eq!(error_id("title"), "title-error");
        assert_eq!(
            error("title", "Add a <title>.").into_string(),
            r#"<div id="title-error" role="alert">Add a &lt;title&gt;.</div>"#
        );
    }
}
