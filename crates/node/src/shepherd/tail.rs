//! The end of what a batch script wrote, which goes into the job's record.
//!
//! The file is the owner's and so is its name, so it is read through a descriptor that the
//! script's own process opened, with the owner's rights.

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt as _;
use std::sync::mpsc;
use std::time::Duration;

use purr_core::job::Tail;

/// Most that is kept of any job.
const MOST: u32 = 64 * 1024;
/// How long a slow filesystem may hold up the report.
const PATIENCE: Duration = Duration::from_secs(10);

/// The last `want` bytes of `file`. It is read on a thread of its own: a filesystem that
/// hangs must not keep the report from being written.
pub(super) fn read(file: File, want: u32) -> io::Result<Tail> {
    let (done, result) = mpsc::sync_channel(1);
    std::thread::Builder::new().spawn(move || {
        // Nobody listens any more if it took too long.
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort channel send; caller may have timed out
        let _ = done.send(end_of(&file, want.min(MOST)));
    })?;
    result
        .recv_timeout(PATIENCE)
        .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()))
}

fn end_of(file: &File, want: u32) -> io::Result<Tail> {
    // Nothing past this is read, so a file without a size, as of `/proc`, is not read at all.
    let bytes = file.metadata()?.len();
    let window = bytes.min(u64::from(want));
    // One byte more shows whether a line begins where the window does.
    let start = (bytes - window).saturating_sub(1);
    let mut text = vec![0; (bytes - start) as usize];
    let mut at = 0;
    while at < text.len() {
        match file.read_at(&mut text[at..], start + at as u64) {
            Ok(0) => break,
            Ok(n) => at += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    text.truncate(at);
    if bytes > window {
        to_a_line(&mut text, window as usize);
    }
    Ok(Tail { text, bytes })
}

/// `text` is a window of `window` bytes and the byte before it. Drops that byte, and with it
/// the rest of a broken line if the next one begins within the first half of the window.
fn to_a_line(text: &mut Vec<u8>, window: usize) {
    let reach = (window / 2 + 1).min(text.len());
    let newline = text[..reach].iter().position(|&b| b == b'\n');
    let drop = newline.map_or(1, |at| at + 1).min(text.len());
    text.drain(..drop);
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;

    fn tail(content: &[u8], want: u32) -> (Vec<u8>, u64) {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(content).unwrap();
        let read = read(file, want).unwrap();
        (read.text, read.bytes)
    }

    #[test]
    fn the_end_of_a_file_begins_with_a_line_where_one_is_near() {
        let text = b"first\nsecond\nthird\n";
        assert_eq!(tail(text, 100), (text.to_vec(), 19), "all of a short file");
        assert_eq!(tail(text, 19), (text.to_vec(), 19));
        // The window is exactly the last line, or the last two.
        assert_eq!(tail(text, 6), (b"third\n".to_vec(), 19));
        assert_eq!(tail(text, 13), (b"second\nthird\n".to_vec(), 19));
        // A line that began before the window is dropped if the next begins soon enough.
        assert_eq!(tail(text, 12), (b"third\n".to_vec(), 19));
        assert_eq!(tail(text, 9), (b"third\n".to_vec(), 19));
        // It does not: more would be lost than kept.
        assert_eq!(tail(b"a\nbbbbbbbbbbbb\nc", 8), (b"bbbbbb\nc".to_vec(), 16));
        assert_eq!(tail(b"no newline at all", 4), (b" all".to_vec(), 17));
        assert_eq!(tail(b"", 4), (Vec::new(), 0));
    }

    #[test]
    fn the_first_half_counts_from_the_start_of_the_window() {
        // Window "xxxx\nyyy" of 8: the next line begins at 5, past the half at 4.
        assert_eq!(tail(b"zzxxxx\nyyy", 8), (b"xxxx\nyyy".to_vec(), 10));
        // Window "xxx\nyyyy": it begins at 4, the last place that counts.
        assert_eq!(tail(b"zzxxx\nyyyy", 8), (b"yyyy".to_vec(), 10));
    }

    #[test]
    fn no_more_than_64_kib_are_kept() {
        let long = vec![b'x'; 200_000];
        let (text, bytes) = tail(&long, u32::MAX);
        assert_eq!((text.len(), bytes), (65536, 200_000));
    }
}
