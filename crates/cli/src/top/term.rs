//! The terminal while `purr top` has it: raw, on its other screen, without a cursor. It is put
//! back on the way out, also after a panic. Signals that would end the program are caught by
//! the loop, which ends itself.
//!
//! Only the lines that have changed are written, so that a slow connection carries little.

use std::fmt::Write as _;
use std::io;
use std::os::fd::AsFd;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use rustix::event::{PollFd, PollFlags, poll};
use rustix::io::Errno;
use rustix::process::Signal;
use rustix::termios::{self, OptionalActions, Termios};

use super::draw::Line;

/// How the terminal was before, for the panic hook too.
static SAVED: OnceLock<Termios> = OnceLock::new();
/// The terminal is ours.
static ACTIVE: AtomicBool = AtomicBool::new(false);

/// The other screen, no cursor, no wrapping of long lines, cleared.
const ENTER: &str = "\x1b[?1049h\x1b[?25l\x1b[?7l\x1b[H\x1b[2J";
const LEAVE: &str = "\x1b[0m\x1b[?7h\x1b[?25h\x1b[?1049l";
/// A frame between these is shown at once by terminals that know them, and as it comes by
/// others.
const BEGIN: &str = "\x1b[?2026h";
const END: &str = "\x1b[?2026l";

/// Writes to standard output without a buffer that a panic could leave behind.
fn write(text: &str) -> io::Result<()> {
    let out = rustix::stdio::stdout();
    let mut rest = text.as_bytes();
    while !rest.is_empty() {
        match rustix::io::write(out, rest) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => rest = &rest[n..],
            Err(Errno::INTR) => {}
            // Somebody else made the terminal not wait, as a program before us may have.
            Err(Errno::AGAIN) => {
                let mut fds = [PollFd::new(&out, PollFlags::OUT)];
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort wait for stdout writability; write loop retries
                let _ = poll(&mut fds, None);
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// Puts the terminal back, once.
fn restore() {
    if ACTIVE.swap(false, Ordering::SeqCst) {
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort terminal leave sequence during restore or panic hook
        let _ = write(LEAVE);
        if let Some(saved) = SAVED.get() {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort termios restore during restore or panic hook
            let _ = termios::tcsetattr(rustix::stdio::stdin(), OptionalActions::Flush, saved);
        }
    }
}

fn take() -> io::Result<()> {
    let Some(saved) = SAVED.get() else {
        return Ok(());
    };
    let mut raw = saved.clone();
    raw.make_raw();
    ACTIVE.store(true, Ordering::SeqCst);
    termios::tcsetattr(rustix::stdio::stdin().as_fd(), OptionalActions::Drain, &raw)?;
    write(ENTER)
}

/// Columns and lines of the terminal; 80 by 24 where it does not say.
pub(super) fn size() -> (usize, usize) {
    let size = termios::tcgetwinsize(rustix::stdio::stdout()).ok();
    let size = size.filter(|s| s.ws_col > 0 && s.ws_row > 0);
    size.map_or((80, 24), |s| (s.ws_col.into(), s.ws_row.into()))
}

/// The terminal of `purr top`, which is given back when this is dropped.
pub(super) struct Terminal {
    shown: Vec<String>,
    size: (usize, usize),
    color: bool,
}

impl Terminal {
    pub(super) fn enter(color: bool) -> io::Result<Self> {
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=OnceLock keeps original pre-raw termios on re-entry
        let _ = SAVED.set(termios::tcgetattr(rustix::stdio::stdin())?);
        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            // Before the message, or it would be written onto the screen that goes away. A
            // release build ends right after, so nothing else would give the terminal back.
            restore();
            hook(info);
        }));
        let terminal = Self {
            shown: Vec::new(),
            size: (0, 0),
            color,
        };
        take()?;
        Ok(terminal)
    }

    /// Shows a screen of this size, which `size` has told before it was drawn.
    pub(super) fn show(&mut self, size: (usize, usize), lines: &[Line]) -> io::Result<()> {
        let mut out = String::new();
        if size != self.size {
            (self.size, self.shown) = (size, Vec::new());
            out.push_str("\x1b[0m\x1b[2J");
        }
        for (row, line) in lines.iter().enumerate().take(size.1) {
            let text = line.render(self.color);
            if self.shown.get(row) == Some(&text) {
                continue;
            }
            let _ = write!(out, "\x1b[{};1H{text}\x1b[0m\x1b[K", row + 1);
            if row < self.shown.len() {
                self.shown[row] = text;
            } else {
                self.shown.resize(row, String::new());
                self.shown.push(text);
            }
        }
        if out.is_empty() {
            return Ok(());
        }
        write(&format!("{BEGIN}{out}{END}"))
    }

    /// Draws everything anew the next time, as after somebody else has written.
    pub(super) fn forget(&mut self) {
        self.size = (0, 0);
    }

    /// Gives the terminal back and stops the program, as Ctrl-Z does, until it is continued.
    pub(super) fn stop(&mut self) -> io::Result<()> {
        restore();
        rustix::process::kill_process(rustix::process::getpid(), Signal::TSTP)?;
        self.forget();
        take()
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        restore();
    }
}
