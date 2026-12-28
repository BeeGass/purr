//! The end of a job's output, as lines fit for a screen: each as a terminal would leave it
//! after carriage returns, without escape sequences, with tabs spread out.

use std::fs::OpenOptions;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::OpenOptionsExt as _;

use rustix::fs::OFlags;

/// How much of the end of the file is read.
const MOST: u64 = 64 << 10;

/// The last lines of the file, or why it cannot be read.
pub(super) fn tail(path: &str) -> Result<Vec<String>, String> {
    read(path).map_err(|e| format!("cannot be read here: {e}"))
}

fn read(path: &str) -> io::Result<Vec<String>> {
    // A job may have made its output a pipe, which must not hold up the screen.
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(OFlags::NONBLOCK.bits() as i32)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other("not a file"));
    }
    let start = meta.len().saturating_sub(MOST);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(MOST).read_to_end(&mut bytes)?;
    let mut bytes = &bytes[..];
    // What was cut in the middle of a line is no line.
    if start > 0 {
        let whole = bytes.iter().position(|&b| b == b'\n');
        bytes = whole.map_or(&[][..], |at| &bytes[at + 1..]);
    }
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let lines = bytes.split(|&b| b == b'\n');
    Ok(lines.map(|l| shown(&String::from_utf8_lossy(l))).collect())
}

/// One line as it stands after the terminal has had it.
pub(super) fn shown(line: &str) -> String {
    let line = line.strip_suffix('\r').unwrap_or(line);
    // A progress bar writes over itself.
    let line = line.rsplit('\r').next().unwrap_or_default();
    let mut out = String::new();
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => skip_escape(&mut chars),
            '\t' => {
                let to = 8 - out.chars().count() % 8;
                out.extend(std::iter::repeat_n(' ', to));
            }
            c => out.push(c),
        }
    }
    out
}

/// Passes over what follows an ESC: a control sequence up to its last letter, a title up to
/// its end, or one character.
fn skip_escape(chars: &mut std::str::Chars<'_>) {
    match chars.next() {
        Some('[') => {
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        }
        Some(']') => {
            for c in chars.by_ref() {
                if c == '\x07' || c == '\\' {
                    break;
                }
            }
        }
        _ => {}
    }
}
