// The rules a name and a password keep, and where a login may go after.
use std::ops::RangeInclusive;

const NAME: RangeInclusive<usize> = 3..=30;
const PASSWORD: RangeInclusive<usize> = 8..=1024;

/// A name for a new account, or why not: 3 to 30 ASCII letters, digits, `-`
/// or `_` (so it's safe in a URL, a log and a terminal as it is).
///
/// # Errors
/// What's wrong, as a sentence for the form.
pub fn check_name(name: &str) -> Result<(), &'static str> {
    if !NAME.contains(&name.chars().count()) {
        Err("Use 3 to 30 characters for the name.")
    } else if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        Err("Use letters, digits, - or _ in the name.")
    } else {
        Ok(())
    }
}

/// A new password, or why not: 8 to 1024 characters (a huge one would tie
/// up the hasher), none of them control characters.
///
/// # Errors
/// What's wrong, as a sentence for the form.
pub fn check_password(password: &str) -> Result<(), &'static str> {
    if !PASSWORD.contains(&password.chars().count()) {
        Err("Use 8 to 1024 characters for the password.")
    } else if password.chars().any(char::is_control) {
        // Not typeable in a browser's password field.
        Err("Leave control characters (tabs, newlines) out of the password.")
    } else {
        Ok(())
    }
}

// Where to go after logging in: `next` if it's a path on this site, else
// `home`. Visible ASCII only, and no backslash: browsers drop tabs and
// newlines from a URL and read `\` as `/`, so `/<tab>/host` and `/\host`
// would both be `//host`, another site.
pub fn after_login<'a>(next: &'a str, home: &'a str) -> &'a str {
    let local = next.starts_with('/')
        && !next.starts_with("//")
        && next.bytes().all(|b| b.is_ascii_graphic() && b != b'\\');
    if local { next } else { home }
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use super::*;

    #[test]
    fn names_and_passwords_keep_the_rules() {
        assert_eq!(check_name("ada_l-1"), Ok(()));
        assert!(check_name("ad").is_err());
        assert!(check_name(&"a".repeat(31)).is_err());
        assert!(check_name("ada lovelace").is_err());
        assert!(check_name("adá").is_err());
        assert_eq!(check_password("correct horse"), Ok(()));
        assert!(check_password("short").is_err());
        assert!(check_password(&"p".repeat(1025)).is_err());
        assert!(check_password("correct\thorse").is_err());
    }

    #[test]
    fn a_login_goes_only_to_a_path_here() {
        for next in ["/todos", "/todos/3/edit?x=1", "/"] {
            assert_eq!(after_login(next, "/home"), next);
        }
        for next in [
            "",
            "todos",
            "//evil.example",
            "/\\evil.example",
            "/\t/evil.example",
            "/\n/evil.example",
            "https://evil.example/",
            "/café",
        ] {
            assert_eq!(after_login(next, "/home"), "/home", "{next:?}");
        }
    }
}
