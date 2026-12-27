//! Keyboard input for the SSH frontend: SSH delivers raw bytes, in whatever
//! chunks the network makes; screens want keys. Shared by everything that
//! reads the keyboard (navigation, prompts, and later forms and site-owned
//! screens), so UTF-8, escape sequences and control characters are handled in
//! one place.

/// A key, decoded from the bytes a terminal sends.
///
/// Other control keys and unrecognised sequences are dropped before they get
/// here. More keys may be added, so a `match` needs a wildcard arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Key {
    /// A printable character (never a control character).
    Char(char),
    /// Return or Enter (CR or LF).
    Enter,
    /// Backspace (DEL or BS).
    Backspace,
    /// Delete: the character at the cursor.
    Delete,
    /// Tab.
    Tab,
    /// A lone Escape, not the start of an arrow or other sequence.
    Esc,
    /// Alt (Meta) with a printable ASCII key: Escape then the key, as
    /// terminals send it (readline habits like Alt-b). The default layout
    /// ignores it, so it can't be read as Escape plus a command.
    Alt(char),
    /// The arrow keys.
    Up,
    Down,
    Left,
    Right,
    /// Home and End.
    Home,
    End,
    /// Page Up and Page Down (absent on many laptop keyboards).
    PageUp,
    PageDown,
    /// Ctrl-C and Ctrl-D: always quit, so they never reach a site's layout.
    CtrlC,
    CtrlD,
    /// Ctrl-U: clears a `LineInput`.
    CtrlU,
}

const ESC: u8 = 0x1b;

// Longest escape sequence the decoder will wait for. Real keys are a handful
// of bytes; a client sending endless parameter bytes would otherwise make the
// carried-over sequence (and each read's rescan of it) grow without bound.
const MAX_SEQUENCE: usize = 32;

/// Turns byte chunks into keys, carrying an incomplete UTF-8 character or
/// escape sequence over to the next chunk.
#[derive(Default)]
pub struct Decoder {
    pending: Vec<u8>,
}

impl Decoder {
    /// The keys in `chunk`, after anything carried from the last one.
    pub fn decode(&mut self, chunk: &[u8]) -> Vec<Key> {
        let mut bytes = std::mem::take(&mut self.pending);
        bytes.extend_from_slice(chunk);
        let mut keys = Vec::new();
        let mut i = 0;
        while let Some(&b) = bytes.get(i) {
            let rest = bytes.get(i..).unwrap_or_default();
            let (key, used) = match b {
                ESC => {
                    // Incomplete: wait for the rest.
                    let Some(decoded) = escape(rest) else {
                        self.pending = rest.to_vec();
                        break;
                    };
                    decoded
                }
                b'\r' | b'\n' => (Some(Key::Enter), 1),
                0x7f | 0x08 => (Some(Key::Backspace), 1),
                b'\t' => (Some(Key::Tab), 1),
                0x03 => (Some(Key::CtrlC), 1),
                0x04 => (Some(Key::CtrlD), 1),
                0x15 => (Some(Key::CtrlU), 1),
                0x00..=0x1f => (None, 1),
                _ => match text(rest) {
                    Text::Char(c, used) => (Some(Key::Char(c)), used),
                    Text::Invalid(used) => (None, used),
                    Text::Incomplete => {
                        self.pending = rest.to_vec();
                        break;
                    }
                },
            };
            keys.extend(key);
            i = i.saturating_add(used.max(1));
        }
        keys
    }
}

// An escape sequence at the start of `bytes` (which begins with ESC) and its
// length, or None if it's cut off by the end of the chunk; its key is None if
// it's one to ignore. A lone ESC at the very end is a key in its own right:
// terminals send a sequence in one write, so a trailing ESC is the Escape key.
fn escape(bytes: &[u8]) -> Option<(Option<Key>, usize)> {
    match bytes.get(1) {
        // CSI: ESC [ params/intermediates (0x20..=0x3f) final (0x40..=0x7e).
        Some(b'[') => {
            let mut end = 2;
            while matches!(bytes.get(end), Some(0x20..=0x3f)) {
                end = end.saturating_add(1);
                // Too long to be a key: drop what's been read.
                if end >= MAX_SEQUENCE {
                    return Some((None, end));
                }
            }
            let params = bytes.get(2..end).unwrap_or_default();
            let key = match (params, *bytes.get(end)?) {
                (b"", b'A') => Some(Key::Up),
                (b"", b'B') => Some(Key::Down),
                (b"", b'C') => Some(Key::Right),
                (b"", b'D') => Some(Key::Left),
                // Terminals disagree on Home and End; these are the common ones.
                (b"" | b"1", b'H') | (b"1" | b"7", b'~') => Some(Key::Home),
                (b"" | b"1", b'F') | (b"4" | b"8", b'~') => Some(Key::End),
                (b"3", b'~') => Some(Key::Delete),
                (b"5", b'~') => Some(Key::PageUp),
                (b"6", b'~') => Some(Key::PageDown),
                (_, 0x40..=0x7e) => None,
                // Not a final byte (a control key, say): the sequence ends
                // here, and that byte is read as a key of its own.
                _ => return Some((None, end)),
            };
            Some((key, end.saturating_add(1)))
        }
        // SS3: ESC O x (arrows in some terminals' application mode).
        Some(b'O') => {
            let key = match *bytes.get(2)? {
                b'A' => Some(Key::Up),
                b'B' => Some(Key::Down),
                b'C' => Some(Key::Right),
                b'D' => Some(Key::Left),
                b'H' => Some(Key::Home),
                b'F' => Some(Key::End),
                _ => None,
            };
            Some((key, 3))
        }
        // Alt with a printable key, or Alt-Backspace: one key, not two.
        Some(&b @ 0x20..=0x7e) => Some((Some(Key::Alt(char::from(b))), 2)),
        Some(0x7f) => Some((None, 2)),
        // ESC alone, or then another control byte: the Escape key (then that).
        _ => Some((Some(Key::Esc), 1)),
    }
}

enum Text {
    Char(char, usize),
    Invalid(usize),
    Incomplete,
}

// The UTF-8 character at the start of `bytes`.
fn text(bytes: &[u8]) -> Text {
    let len = bytes.len().min(4);
    let head = bytes.get(..len).unwrap_or_default();
    let valid = match std::str::from_utf8(head) {
        Ok(s) => s,
        Err(err) if err.valid_up_to() > 0 => {
            std::str::from_utf8(head.get(..err.valid_up_to()).unwrap_or_default())
                .unwrap_or_default()
        }
        // Cut off by the end of the chunk: wait for the rest.
        Err(err) if err.error_len().is_none() => return Text::Incomplete,
        Err(err) => return Text::Invalid(err.error_len().unwrap_or(1)),
    };
    valid
        .chars()
        .next()
        .map_or(Text::Invalid(1), |c| Text::Char(c, c.len_utf8()))
}

/// A one-line text field, with a cursor that Left and Right move.
///
/// What's typed is capped and never contains control characters, so nothing
/// typed or pasted can carry an escape sequence on to the site.
#[derive(Debug)]
pub struct LineInput {
    text: String,
    max_chars: usize,
    // The cursor, in characters from the start.
    cursor: usize,
}

impl LineInput {
    /// An empty line holding at most `max_chars` characters.
    #[must_use]
    pub const fn new(max_chars: usize) -> Self {
        Self {
            text: String::new(),
            max_chars,
            cursor: 0,
        }
    }

    /// What's been typed.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// What's before the cursor: measure it to place the terminal's cursor.
    #[must_use]
    pub fn before_cursor(&self) -> &str {
        self.text.get(..self.byte(self.cursor)).unwrap_or_default()
    }

    /// Take what's been typed, leaving the line empty (after Enter, say).
    pub fn take(&mut self) -> String {
        self.cursor = 0;
        std::mem::take(&mut self.text)
    }

    /// Apply an editing key: a character, Backspace, Delete, Ctrl-U (clear),
    /// Left, Right, Home or End. Returns whether the line or its cursor
    /// changed.
    pub fn edit(&mut self, key: Key) -> bool {
        match key {
            Key::Char(c) if accepted(c) && self.text.chars().count() < self.max_chars => {
                self.text.insert(self.byte(self.cursor), c);
                self.cursor = self.cursor.saturating_add(1);
                true
            }
            Key::Backspace if self.cursor > 0 => {
                self.cursor = self.cursor.saturating_sub(1);
                self.text.remove(self.byte(self.cursor));
                true
            }
            Key::CtrlU => {
                let had = !self.text.is_empty();
                self.take();
                had
            }
            Key::Left if self.cursor > 0 => {
                self.cursor = self.cursor.saturating_sub(1);
                true
            }
            Key::Right if self.cursor < self.text.chars().count() => {
                self.cursor = self.cursor.saturating_add(1);
                true
            }
            Key::Delete if self.cursor < self.text.chars().count() => {
                self.text.remove(self.byte(self.cursor));
                true
            }
            Key::Home if self.cursor > 0 => {
                self.cursor = 0;
                true
            }
            Key::End if self.cursor < self.text.chars().count() => {
                self.cursor = self.text.chars().count();
                true
            }
            _ => false,
        }
    }

    // The byte offset of the `chars`th character (the end if past it).
    fn byte(&self, chars: usize) -> usize {
        self.text
            .char_indices()
            .nth(chars)
            .map_or(self.text.len(), |(i, _)| i)
    }
}

// Whether `c` may be typed into a line: not a control character, nor one that
// changes how surrounding text is laid out (bidi overrides and marks, line
// and paragraph separators), which could make text read differently from
// what was typed, on the web or in other visitors' terminals.
const fn accepted(c: char) -> bool {
    !c.is_control()
        && !matches!(
            c,
            '\u{061c}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
        )
}

// Tests are allowed to panic (asserts); the panic-restriction lints target the
// long-running server, not the test harness.
#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use super::{Decoder, Key, LineInput};

    fn decode(chunks: &[&[u8]]) -> Vec<Key> {
        let mut decoder = Decoder::default();
        chunks.iter().flat_map(|c| decoder.decode(c)).collect()
    }

    #[test]
    fn bytes_decode_to_keys() {
        assert_eq!(
            decode(&[b"hi\r\x7f\x03\x04\x15"]),
            [
                Key::Char('h'),
                Key::Char('i'),
                Key::Enter,
                Key::Backspace,
                Key::CtrlC,
                Key::CtrlD,
                Key::CtrlU
            ]
        );
        assert_eq!(
            decode(&[b"\x1b[A\x1b[B\x1b[C\x1b[D\x1b[5~\x1b[6~\x1bOA"]),
            [
                Key::Up,
                Key::Down,
                Key::Right,
                Key::Left,
                Key::PageUp,
                Key::PageDown,
                Key::Up
            ]
        );
        // Home and End as different terminals send them; Delete; Tab.
        assert_eq!(
            decode(&[b"\x1b[H\x1b[1~\x1b[7~\x1bOH\x1b[F\x1b[4~\x1b[8~\x1bOF\x1b[3~\t"]),
            [
                Key::Home,
                Key::Home,
                Key::Home,
                Key::Home,
                Key::End,
                Key::End,
                Key::End,
                Key::End,
                Key::Delete,
                Key::Tab
            ]
        );
        // Unknown sequences are consumed whole, never leaking letters.
        assert_eq!(decode(&[b"\x1b[1;5Cx"]), [Key::Char('x')]);
        // A lone Escape; Escape then a key is Alt with it, one key.
        assert_eq!(decode(&[b"\x1b"]), [Key::Esc]);
        assert_eq!(decode(&[b"\x1bq"]), [Key::Alt('q')]);
        assert_eq!(decode(&[b"\x1b\x7fx"]), [Key::Char('x')], "Alt-Backspace");
        assert_eq!(decode(&[b"\x1b\x1b"]), [Key::Esc, Key::Esc]);
        // Other control bytes are dropped.
        assert_eq!(decode(&[b"a\x07\x1fb"]), [Key::Char('a'), Key::Char('b')]);
    }

    #[test]
    fn a_sequence_can_neither_grow_without_bound_nor_swallow_a_key() {
        // Endless parameter bytes: the sequence is dropped at the cap (what
        // follows is plain text), so nothing is carried over beyond it.
        let mut decoder = Decoder::default();
        assert_eq!(decoder.decode(b"\x1b["), []);
        for _ in 0..1000 {
            decoder.decode(&[b'0'; 4096]);
            assert!(decoder.pending.len() < 32, "carry stays bounded");
        }
        assert_eq!(decoder.decode(b"x"), [Key::Char('x')], "still decoding");
        // Cut off just under the cap, it's carried (bounded) and completes.
        decoder.decode(&[&b"\x1b["[..], &[b'1'; 20]].concat());
        assert!(decoder.pending.len() < 32);
        assert_eq!(decoder.decode(b"~x"), [Key::Char('x')], "the ~ ends it");
        // A control key after a cut-off sequence is a key, not its end.
        assert_eq!(decode(&[b"\x1b[", b"\x03"]), [Key::CtrlC]);
        assert_eq!(decode(&[b"\x1b[1;\x04"]), [Key::CtrlD]);
    }

    #[test]
    fn sequences_and_characters_survive_being_split() {
        // An arrow split across reads, and a 3-byte character split mid-way.
        assert_eq!(decode(&[b"\x1b[", b"A"]), [Key::Up]);
        assert_eq!(decode(&[b"\x1b[5", b"~"]), [Key::PageUp]);
        let euro = "€".as_bytes();
        assert_eq!(
            decode(&<[&[u8]; 2]>::from(euro.split_at(1))),
            [Key::Char('€')]
        );
        // Invalid UTF-8 is skipped.
        assert_eq!(decode(&[b"\xffok"]), [Key::Char('o'), Key::Char('k')]);
    }

    #[test]
    fn a_line_edits_and_caps_and_refuses_control_characters() {
        let mut line = LineInput::new(5);
        for c in "héllo!".chars() {
            line.edit(Key::Char(c));
        }
        assert_eq!(line.text(), "héllo", "capped at 5 characters");
        assert!(line.edit(Key::Backspace));
        assert_eq!(line.text(), "héll", "removes a whole character");
        assert!(!line.edit(Key::Char('\u{1b}')), "no control characters");
        assert!(!line.edit(Key::Char('\u{9b}')), "nor C1 ones");
        for layout in ['\u{202e}', '\u{2066}', '\u{200f}', '\u{2028}', '\u{061c}'] {
            assert!(
                !line.edit(Key::Char(layout)),
                "nor bidi or separators: {layout:?}"
            );
        }
        assert!(!line.edit(Key::Alt('b')), "Alt keys aren't text");
        assert!(line.edit(Key::CtrlU));
        assert_eq!(line.text(), "");
        assert!(!line.edit(Key::Backspace));
    }

    #[test]
    fn the_cursor_moves_and_edits_mid_line() {
        let mut line = LineInput::new(20);
        for c in "cd blg".chars() {
            line.edit(Key::Char(c));
        }
        assert!(line.edit(Key::Left));
        assert!(line.edit(Key::Left));
        assert_eq!(line.before_cursor(), "cd b");
        line.edit(Key::Char('é'));
        assert_eq!(line.text(), "cd bélg", "typed at the cursor");
        assert!(line.edit(Key::Backspace));
        line.edit(Key::Char('l'));
        line.edit(Key::Backspace);
        line.edit(Key::Char('o'));
        line.edit(Key::Right);
        assert_eq!(line.text(), "cd bolg");
        assert_eq!(line.before_cursor(), "cd bol");
        assert!(line.edit(Key::Right));
        assert!(!line.edit(Key::Right), "stops at the end");
        assert!(line.edit(Key::Home));
        assert!(line.edit(Key::Delete));
        assert_eq!((line.text(), line.before_cursor()), ("d bolg", ""));
        assert!(line.edit(Key::End));
        assert!(!line.edit(Key::Delete), "nothing after the cursor");
        line.edit(Key::Home);
        line.edit(Key::Char('c'));
        line.edit(Key::End);
        assert_eq!(line.take(), "cd bolg");
        assert_eq!((line.text(), line.before_cursor()), ("", ""));
        assert!(!line.edit(Key::Left), "stops at the start");
    }
}
