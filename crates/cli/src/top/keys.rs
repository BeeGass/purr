//! What the terminal sends, as keys. Arrows and the like arrive as escape sequences, which a
//! slow connection may deliver in pieces.

/// A key, as far as `purr top` tells them apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Key {
    Char(char),
    /// Control with a letter, `c` for Ctrl-C.
    Ctrl(char),
    Up,
    Down,
    Left,
    PageUp,
    PageDown,
    Home,
    End,
    Enter,
    Esc,
    Backspace,
}

/// The escape sequences that are known, without their ESC.
const SEQUENCES: [(&[u8], Key); 16] = [
    (b"[A", Key::Up),
    (b"[B", Key::Down),
    (b"[D", Key::Left),
    (b"OA", Key::Up),
    (b"OB", Key::Down),
    (b"OD", Key::Left),
    (b"[5~", Key::PageUp),
    (b"[6~", Key::PageDown),
    (b"[H", Key::Home),
    (b"[F", Key::End),
    (b"OH", Key::Home),
    (b"OF", Key::End),
    (b"[1~", Key::Home),
    (b"[4~", Key::End),
    (b"[7~", Key::Home),
    (b"[8~", Key::End),
];

/// Reads the keys at the start of `bytes` and says how many bytes they took. A sequence that
/// may still be growing is left for the next call, unless `all` says that no more will come.
pub(super) fn read(bytes: &[u8], all: bool) -> (Vec<Key>, usize) {
    let mut keys = Vec::new();
    let mut at = 0;
    while let Some(&byte) = bytes.get(at) {
        let (key, length) = match byte {
            0x1b => match escaped(&bytes[at + 1..]) {
                Escape::Known(key, length) => (Some(key), 1 + length),
                Escape::Unknown(length) => (None, 1 + length),
                Escape::Partial if all => (Some(Key::Esc), bytes.len() - at),
                Escape::Partial => break,
                Escape::Alone => (Some(Key::Esc), 1),
            },
            b'\r' | b'\n' => (Some(Key::Enter), 1),
            0x7f | 0x08 => (Some(Key::Backspace), 1),
            1..=26 => (Some(Key::Ctrl(char::from(b'a' + byte - 1))), 1),
            0x20..=0x7e => (Some(Key::Char(char::from(byte))), 1),
            // The bytes of a character beyond ASCII, taken whole.
            0x80.. => {
                let length = match byte {
                    0xc0..=0xdf => 2,
                    0xe0..=0xef => 3,
                    0xf0..=0xf7 => 4,
                    _ => 1, // exhaustive-ok: matching u8 UTF-8 lead byte; invalid continuation advances 1 byte
                };
                match bytes.get(at..at + length) {
                    Some(whole) => {
                        let text = std::str::from_utf8(whole).ok();
                        (text.and_then(|t| t.chars().next()).map(Key::Char), length)
                    }
                    None if all => (None, bytes.len() - at),
                    None => break,
                }
            }
            _ => (None, 1), // exhaustive-ok: matching u8 byte; unused control bytes ignored
        };
        keys.extend(key);
        at += length;
    }
    (keys, at)
}

enum Escape {
    /// A key, and how many bytes after the ESC made it.
    Known(Key, usize),
    /// A sequence that means nothing here, which is skipped.
    Unknown(usize),
    /// The beginning of one.
    Partial,
    /// The ESC key by itself.
    Alone,
}

/// What follows an ESC.
fn escaped(rest: &[u8]) -> Escape {
    if let Some(&(sequence, key)) = SEQUENCES.iter().find(|(s, _)| rest.starts_with(s)) {
        return Escape::Known(key, sequence.len());
    }
    match rest.first() {
        // Nothing yet: the key itself, or the start of a sequence.
        None => Escape::Partial,
        Some(b'[' | b'O') => {
            // A sequence ends with a byte from `@` to `~`.
            match rest.iter().skip(1).position(|b| (0x40..=0x7e).contains(b)) {
                Some(end) => Escape::Unknown(end + 2),
                None => Escape::Partial,
            }
        }
        Some(_) => Escape::Alone,
    }
}
