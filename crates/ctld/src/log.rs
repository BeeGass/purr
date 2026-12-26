//! One line for each thing an administrator should know.

use std::fmt::Display;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use purr_net::sparing::Sparing;

/// Where the lines go: `SlurmctldLogFile`, or standard error without one.
#[derive(Default)]
pub(crate) struct Log {
    path: Option<PathBuf>,
    file: Option<File>,
    /// For what a user can make happen as often as they like.
    sparing: Sparing,
}

impl Log {
    /// Switches to another file. The old one stays in use if it is the same.
    pub(crate) fn set_path(&mut self, path: Option<PathBuf>) {
        if self.path != path {
            self.path = path;
            self.reopen();
        }
    }

    /// Opens the file again, because `logrotate` has moved it away.
    pub(crate) fn reopen(&mut self) {
        let Some(path) = &self.path else {
            self.file = None;
            return;
        };
        match OpenOptions::new().create(true).append(true).open(path) {
            Ok(file) => self.file = Some(file),
            Err(e) => {
                let text = format!("cannot open {}, logging here instead: {e}", path.display());
                self.file = None;
                self.line(text);
            }
        }
    }

    /// [`Self::line`] for what a user of the machine can make happen as often as they like.
    pub(crate) fn sparingly(&mut self, text: impl Display) {
        if let Some(unsaid) = self.sparing.more(Instant::now()) {
            if unsaid > 0 {
                self.line(format_args!(
                    "{unsaid} lines like the next one were left out"
                ));
            }
            self.line(text);
        }
    }

    pub(crate) fn line(&mut self, text: impl Display) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let t = purr_sys::localtime::local(now.as_secs() as i64);
        let line = format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03} ctld: {text}\n",
            t.year,
            t.month,
            t.day,
            t.hour,
            t.minute,
            t.second,
            now.subsec_millis()
        );
        // Nowhere to complain to if logging fails.
        let _ = match &mut self.file {
            Some(file) => file.write_all(line.as_bytes()),
            None => std::io::stderr().write_all(line.as_bytes()),
        };
    }
}
