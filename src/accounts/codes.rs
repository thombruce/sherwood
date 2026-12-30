// One-time codes for linking an SSH key (`Site::ssh_keys`): the keys page
// shows one to its account, and a visitor connected over SSH with the key
// enters it, proving they hold the key and that the account wants it.
// ponytail: in memory, so the web request and the SSH connection must reach
// the same process (one machine); keep them in the site's database if an
// app runs on several.
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rand::TryRng as _;

// How long a code lasts.
pub const LIFETIME: Duration = Duration::from_mins(10);

// Crockford's base32: no I, L, O or U, so a code reads back unambiguously.
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
// 12 characters, 60 bits: guessing them over SSH, at the thousands a second
// a connection limit allows, is out of reach even with every account's code
// live at once (wrong ones are logged).
const LENGTH: usize = 12;

// Codes by their normalised text: the account, and when it expires. One
// per account (a new one replaces it), so this holds at most one per
// account that asked in the last few minutes.
#[derive(Clone, Default)]
pub struct Codes(Arc<Mutex<HashMap<String, (i64, Instant)>>>);

impl Codes {
    // A new code for `account` (shown as `ABCD-EFGH-JKMN`), replacing its
    // last; None if the system's randomness fails (no panic: fails closed).
    pub fn issue(&self, account: i64, now: Instant) -> Option<String> {
        let mut bytes = [0_u8; LENGTH];
        rand::rngs::SysRng.try_fill_bytes(&mut bytes).ok()?;
        // 256 is a multiple of 32, so the low five bits pick evenly.
        let code: String = bytes
            .iter()
            .filter_map(|b| ALPHABET.get(usize::from(b & 31)))
            .map(|&b| char::from(b))
            .collect();
        let mut codes = self.0.lock().ok()?;
        codes.retain(|_, (owner, expires)| *owner != account && *expires > now);
        codes.insert(code.clone(), (account, now.checked_add(LIFETIME)?));
        drop(codes);
        let groups: Vec<&str> = code
            .as_bytes()
            .chunks(4)
            .filter_map(|g| std::str::from_utf8(g).ok())
            .collect();
        Some(groups.join("-"))
    }

    // The account a code is for, if it's live; it's used up either way.
    pub fn take(&self, typed: &str, now: Instant) -> Option<i64> {
        let mut codes = self.0.lock().ok()?;
        codes.retain(|_, (_, expires)| *expires > now);
        codes.remove(&normalise(typed)).map(|(account, _)| account)
    }
}

// A code as typed: any case, the dash and spaces optional, and the letters
// Crockford's base32 reads as digits (O as 0, I and L as 1).
fn normalise(typed: &str) -> String {
    typed
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| match c.to_ascii_uppercase() {
            'O' => '0',
            'I' | 'L' => '1',
            c => c,
        })
        .collect()
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_one_use_one_per_account_and_expire() -> Result<(), String> {
        let codes = Codes::default();
        let now = Instant::now();
        let first = codes.issue(1, now).ok_or("no code")?;
        assert_eq!(first.len(), 14, "ABCD-EFGH-JKMN: {first}");
        assert!(first.split('-').all(|group| group.len() == 4), "{first}");
        let code = codes.issue(1, now).ok_or("no code")?;
        assert_eq!(
            codes.take(&first, now),
            None,
            "a new code replaces the last"
        );
        // Typed loosely: lower case, no dash, spaces.
        let typed = code.to_lowercase().replace('-', " ");
        assert_eq!(codes.take(&typed, now), Some(1));
        assert_eq!(codes.take(&code, now), None, "used up");
        let other = codes.issue(2, now).ok_or("no code")?;
        let later = now.checked_add(LIFETIME).ok_or("overflow")?;
        assert_eq!(codes.take(&other, later), None, "expired");
        assert_eq!(normalise("o1-IL"), "0111");
        Ok(())
    }
}
