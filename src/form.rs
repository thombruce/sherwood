//! Accessible form errors, for a site's forms.
//!
//! A refused field's message is an alert with an id, and the field is
//! marked invalid, described by the message and focused, so a screen reader
//! hears the message with the field. Drizzle styles `aria-invalid`.
//!
//! A field that takes the cursor when nothing's refused adds that itself
//! (`m.focus || problem.is_none()`); an id built at runtime takes
//! [`Marks::when`].
//!
//! ```
//! use maud::{Markup, html};
//! use sherwood::form::{Marks, Refusal};
//!
//! fn fields(title: &str, problem: Option<Refusal>) -> Markup {
//!     let marks = Marks::of(problem, "title");
//!     html! {
//!         @if let Some(problem) = problem { (problem.error()) }
//!         label for="title" { "Title" }
//!         input id="title" name="title" value=(title)
//!             autofocus[marks.focus] aria-invalid=[marks.invalid]
//!             aria-describedby=[marks.described];
//!     }
//! }
//!
//! let refused = Refusal { field: "title", message: "Add a title." };
//! let page = fields("", Some(refused)).into_string();
//! assert!(page.contains(r#"aria-describedby="title-error""#));
//! ```
use maud::{Markup, html};

/// A refused form: which field (its input's id), and why (a sentence for
/// the form).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub field: &'static str,
    pub message: &'static str,
}

impl Refusal {
    /// The message, as [`error`] shows it.
    #[must_use]
    pub fn error(self) -> Markup {
        error(self.field, self.message)
    }
}

/// The id of `field`'s message: `"title"` gives `"title-error"`.
#[must_use]
pub fn error_id(field: &str) -> String {
    format!("{field}-error")
}

/// A message about `field`: an alert, with the id the field names in its
/// `aria-describedby` ([`Marks`]).
#[must_use]
pub fn error(field: &str, message: &str) -> Markup {
    html! { div id=(error_id(field)) role="alert" { (message) } }
}

/// One field's attributes, refused or not: `autofocus[marks.focus]
/// aria-invalid=[marks.invalid] aria-describedby=[marks.described]`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Marks {
    /// The field takes the cursor.
    pub focus: bool,
    /// `"true"` when refused.
    pub invalid: Option<&'static str>,
    /// The message's id when refused.
    pub described: Option<String>,
}

impl Marks {
    /// `field`'s marks: set if `problem` is about it, else none.
    #[must_use]
    pub fn of(problem: Option<Refusal>, field: &str) -> Self {
        Self::when(problem.is_some_and(|problem| problem.field == field), field)
    }

    /// `field`'s marks, set if `refused`: for a field whose id is built at
    /// runtime (`subtask-17`), with its message from [`error`].
    #[must_use]
    pub fn when(refused: bool, field: &str) -> Self {
        if !refused {
            return Self::default();
        }
        Self {
            focus: true,
            invalid: Some("true"),
            described: Some(error_id(field)),
        }
    }
}

// Tests are allowed to panic (asserts); the panic-restriction lints target the
// long-running server, not the test harness.
#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use super::{Marks, Refusal};

    // The refused field is marked, focused and described by its message's
    // id; another field isn't; nothing refused marks nothing.
    #[test]
    fn a_refused_field_is_marked_and_described() {
        let problem = Some(Refusal {
            field: "title",
            message: "Add a title.",
        });
        let title = Marks::of(problem, "title");
        assert!(title.focus);
        assert_eq!(title.invalid, Some("true"));
        assert_eq!(title.described.as_deref(), Some("title-error"));
        assert_eq!(Marks::of(problem, "due"), Marks::default());
        assert_eq!(Marks::of(None, "title"), Marks::default());
        let built = Marks::when(true, "subtask-17");
        assert_eq!(built.described.as_deref(), Some("subtask-17-error"));
        assert_eq!(Marks::when(false, "subtask-17"), Marks::default());
        let alert = problem.map(Refusal::error).map(maud::Markup::into_string);
        assert_eq!(
            alert.as_deref(),
            Some(r#"<div id="title-error" role="alert">Add a title.</div>"#)
        );
    }
}
