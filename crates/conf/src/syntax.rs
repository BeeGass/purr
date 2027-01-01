//! The syntax the configuration files share: `Key=Value` pairs, comments, continued lines,
//! quoted values and `Include`.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::ConfError;

/// Files are read whole; nothing sensible is larger, and `/dev/zero` must not be swallowed.
pub(crate) const MAX_FILE: u64 = 16 << 20;

/// Includes of includes; a file that includes itself ends here.
const MAX_DEPTH: usize = 8;

/// Where something was written.
#[derive(Clone, Debug)]
pub(crate) struct Place {
    pub(crate) file: Arc<PathBuf>,
    pub(crate) line: usize,
}

impl Place {
    pub(crate) fn error(&self, text: impl Into<String>) -> ConfError {
        ConfError {
            file: self.file.as_ref().clone(),
            line: self.line,
            text: text.into(),
        }
    }
}

impl std::fmt::Display for Place {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.file.display(), self.line)
    }
}

/// One logical line with at least one pair. Keys keep their spelling.
#[derive(Debug)]
pub(crate) struct Line {
    pub(crate) place: Place,
    pub(crate) pairs: Vec<(String, String)>,
}

/// Reads files into lines, following `Include`.
pub(crate) struct Source {
    /// Relative includes are looked for here.
    dir: PathBuf,
    /// For `%c` in the name of an included file.
    cluster: String,
    pub(crate) lines: Vec<Line>,
    pub(crate) files: Vec<PathBuf>,
}

impl Source {
    pub(crate) fn new(dir: &Path) -> Self {
        Self {
            dir: dir.to_owned(),
            cluster: String::new(),
            lines: Vec::new(),
            files: Vec::new(),
        }
    }

    /// The lines read so far; the files are still remembered.
    pub(crate) fn take(&mut self) -> Vec<Line> {
        std::mem::take(&mut self.lines)
    }

    pub(crate) fn read(&mut self, path: &Path) -> Result<(), ConfError> {
        self.file(path, 0)
    }

    fn file(&mut self, path: &Path, depth: usize) -> Result<(), ConfError> {
        let name = Arc::new(path.to_owned());
        let whole = Place {
            file: Arc::clone(&name),
            line: 0,
        };
        let mut bytes = Vec::new();
        std::fs::File::open(path)
            .and_then(|f| f.take(MAX_FILE + 1).read_to_end(&mut bytes))
            .map_err(|e| whole.error(e.to_string()))?;
        if bytes.len() as u64 > MAX_FILE {
            return Err(whole.error("the file is too large"));
        }
        self.files.push(path.to_owned());
        // A comment in another encoding, or a byte-order mark, is no reason to refuse.
        let text = String::from_utf8_lossy(&bytes);
        let text = text.trim_start_matches('\u{feff}');

        let mut logical = String::new();
        let mut start = 0;
        for (i, raw) in text.lines().enumerate() {
            let line = without_comment(raw);
            let mut part = line.as_str();
            if logical.is_empty() {
                start = i + 1;
            } else if logical.trim_end().ends_with(',') {
                // A list may be broken after a comma and indented.
                logical.truncate(logical.trim_end().len());
                part = part.trim_start();
            }
            if let Some(more) = part.trim_end().strip_suffix('\\') {
                logical.push_str(more);
                continue;
            }
            logical.push_str(part);
            let place = Place {
                file: Arc::clone(&name),
                line: start,
            };
            self.line(&std::mem::take(&mut logical), place, depth)?;
        }
        // The file ended in the middle of a continued line.
        let place = Place {
            file: name,
            line: start,
        };
        self.line(&logical, place, depth)
    }

    fn line(&mut self, text: &str, place: Place, depth: usize) -> Result<(), ConfError> {
        let text = text.trim();
        if text.is_empty() {
            return Ok(());
        }
        let (word, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
        if word.eq_ignore_ascii_case("include") {
            let name = rest.trim().trim_matches('"').replace("%c", &self.cluster);
            if depth >= MAX_DEPTH || name.is_empty() {
                return Err(place.error("Include is empty or nested too deeply"));
            }
            let path = self.dir.join(name);
            return self.file(&path, depth + 1).map_err(|e| {
                // A missing file is the fault of the line that names it.
                if e.line == 0 {
                    place.error(format!("cannot include {e}"))
                } else {
                    e
                }
            });
        }
        let pairs = pairs(text).map_err(|e| place.error(e))?;
        for (key, value) in &pairs {
            if key.eq_ignore_ascii_case("ClusterName") {
                self.cluster = value.to_ascii_lowercase();
            }
        }
        self.lines.push(Line { place, pairs });
        Ok(())
    }
}

/// Cuts a line at the first `#` that is neither quoted nor escaped.
pub(crate) fn without_comment(line: &str) -> String {
    // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=line comes from Source::file bounded by MAX_FILE (16 MiB)
    let mut out = String::with_capacity(line.len());
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&'#') => out.extend(chars.next()),
            '#' if !quoted => break,
            _ => {
                quoted ^= c == '"';
                out.push(c);
            }
        }
    }
    out
}

/// Splits a line into its `Key=Value` pairs.
pub(crate) fn pairs(mut text: &str) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    while !text.is_empty() {
        let end = text.find(|c: char| c == '=' || c.is_whitespace());
        let (key, rest) = text.split_at(end.unwrap_or(text.len()));
        let value = rest.trim_start().strip_prefix('=');
        let Some(value) = value.filter(|_| !key.is_empty()) else {
            let found = text.split_whitespace().next().unwrap_or(text);
            return Err(format!("expected Key=Value, found \"{found}\""));
        };
        let value = value.trim_start();
        let (value, after) = match value.strip_prefix('"') {
            Some(quoted) => quoted.split_once('"').ok_or("unterminated quote")?,
            None => value.split_at(value.find(char::is_whitespace).unwrap_or(value.len())),
        };
        out.push((key.to_owned(), value.to_owned()));
        text = after.trim_start();
    }
    Ok(out)
}
