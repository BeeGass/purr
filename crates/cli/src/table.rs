//! The column layouts that squeue and sinfo take: `-o "%.18i %R"` and `-O "JobID:10,Name"`.

use std::iter;

use crate::Stop;

/// `-l` chooses the columns itself, so neither kind of format goes with it.
///
/// # Errors
///
/// Returns `Stop::Fail` if `long` is set together with either `format` or `long_format`.
pub fn long_alone(cmd: &str, long: bool, format: bool, long_format: bool) -> Result<(), Stop> {
    if !long || !(format || long_format) {
        return Ok(());
    }
    let other = if format {
        "-o(--format)"
    } else {
        "-O(--Format)"
    };
    Err(Stop::Fail(format!(
        "{cmd}: fatal: Options {other} and -l(--long) are mutually exclusive. \
         Please remove one and retry.\n"
    )))
}

/// Whether a list written as words holds this one.
#[must_use]
pub fn among(words: &str, word: &str) -> bool {
    words.split_whitespace().any(|w| w == word)
}

/// A column a listing can show: its `-o` letter (a space if it has none), its `-O` name and
/// its header.
#[derive(Clone, Copy, Debug)]
pub struct Heading {
    /// Letter of `-o`.
    pub letter: char,
    /// Name of `-O`.
    pub name: &'static str,
    /// What the header line says.
    pub header: &'static str,
}

/// The columns of a table, which is written as words `letter:name:header`, `-` for a column
/// without a letter.
pub fn headings(table: &'static str) -> impl Iterator<Item = Heading> {
    table.split_whitespace().filter_map(|word| {
        let mut parts = word.splitn(3, ':');
        let letter = parts.next()?.chars().next()?;
        Some(Heading {
            letter: if letter == '-' { ' ' } else { letter },
            name: parts.next()?,
            header: parts.next()?,
        })
    })
}

/// The heading a letter of `-o` stands for.
#[must_use]
pub fn by_letter(table: &'static str, letter: char) -> Option<Heading> {
    headings(table).find(|h| h.letter == letter && letter != ' ')
}

/// The heading a name of `-O` stands for, in any case.
#[must_use]
pub fn by_name(table: &'static str, name: &str) -> Option<Heading> {
    headings(table).find(|h| h.name.eq_ignore_ascii_case(name))
}

/// A line for each column, for `--helpformat`.
#[must_use]
pub fn help(table: &'static str) -> String {
    let line = |h: Heading| {
        let percent = if h.letter == ' ' { ' ' } else { '%' };
        format!("  {percent}{}  {:<18} {}\n", h.letter, h.name, h.header)
    };
    headings(table).map(line).collect()
}

/// One column of a listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Column<K> {
    /// What it shows; `None` for a specification that was not understood and shows as text.
    pub key: Option<K>,
    /// Characters it takes; zero for as many as the value has.
    pub width: usize,
    /// Right justified.
    pub right: bool,
    /// Text after the value.
    pub suffix: String,
}

/// A whole format.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout<K> {
    /// Text before the first column.
    pub prefix: String,
    /// The columns from left to right.
    pub columns: Vec<Column<K>>,
}

/// Splits `[.]digits` from the front of a column specification.
fn size(spec: &str) -> (bool, Option<usize>, &str) {
    let right = spec.starts_with('.');
    let spec = spec.strip_prefix('.').unwrap_or(spec);
    let digits = spec.bytes().take_while(u8::is_ascii_digit).count();
    (right, spec[..digits].parse().ok(), &spec[digits..])
}

impl<K: Copy> Layout<K> {
    /// Reads a `-o` format. Letters `key` does not know stay in the output as text and are
    /// returned. A final `%all` stands for every letter there is, separated by `|`.
    #[must_use]
    pub fn percent(format: &str, key: impl Fn(char) -> Option<K>) -> (Self, Vec<char>) {
        let mut parts = format.split('%').peekable();
        let prefix = parts.next().unwrap_or_default().to_owned();
        let (mut columns, mut bad) = (Vec::new(), Vec::new());
        while let Some(part) = parts.next() {
            // `%%` is not an escape: an empty specification is dropped.
            if part.is_empty() {
                continue;
            }
            if part == "all" && parts.peek().is_none() {
                let letters = ('a'..='z').chain('A'..='Z').filter_map(&key);
                columns.extend(letters.map(|k| Column {
                    key: Some(k),
                    width: 0,
                    right: false,
                    suffix: "|".to_owned(),
                }));
                if let Some(last) = columns.last_mut() {
                    last.suffix.clear();
                }
                continue;
            }
            let (right, width, rest) = size(part);
            let mut rest = rest.chars();
            let letter = rest.next();
            let column = if let Some(k) = letter.and_then(&key) {
                Column {
                    key: Some(k),
                    width: width.unwrap_or(0),
                    right,
                    suffix: rest.as_str().to_owned(),
                }
            } else {
                bad.extend(letter);
                Column {
                    key: None,
                    width: 0,
                    right: false,
                    suffix: format!("%{part}"),
                }
            };
            columns.push(column);
        }
        (Self { prefix, columns }, bad)
    }

    /// Reads a `-O` format: `name[:[.]width][suffix]`, separated by commas, 20 wide unless
    /// said otherwise. Names `key` does not know are left out and returned.
    #[must_use]
    pub fn named(list: &str, key: impl Fn(&str) -> Option<K>) -> (Self, Vec<String>) {
        let (mut columns, mut bad) = (Vec::new(), Vec::new());
        for entry in list.split(',').filter(|e| !e.is_empty()) {
            let (name, spec) = match entry.split_once(':') {
                Some((name, spec)) => (name, Some(spec)),
                None => (entry, None),
            };
            let Some(k) = key(name) else {
                bad.push(name.to_owned());
                continue;
            };
            let (right, width, suffix) = match spec.map(size) {
                Some((right, width, rest)) => (right, width.unwrap_or(0), rest),
                None => (false, 20, ""),
            };
            columns.push(Column {
                key: Some(k),
                width,
                right,
                suffix: suffix.to_owned(),
            });
        }
        let prefix = String::new();
        (Self { prefix, columns }, bad)
    }

    /// The keys that appear, from left to right.
    pub fn keys(&self) -> impl Iterator<Item = K> + '_ {
        self.columns.iter().filter_map(|c| c.key)
    }

    /// Appends one line. `value` writes what a column shows into the buffer and says whether
    /// it keeps its whole text even if that is wider than a right-justified column.
    // GUARDRAIL-ALLOW(API-PUB-MUST-USE): owner=API-DESIGN reason=returns unit; -> bool is inside the FnMut parameter signature
    pub fn line(&self, out: &mut String, value: impl FnMut(K, &mut String) -> bool) {
        let mut buffer = String::new();
        self.line_with(out, &mut buffer, value);
    }

    /// Like [`Self::line`], reusing caller-owned `buffer` across rows to avoid per-line
    /// heap allocations on deep queues.
    // GUARDRAIL-ALLOW(API-PUB-MUST-USE): owner=API-DESIGN reason=returns unit; -> bool is inside the FnMut parameter signature
    pub fn line_with(
        &self,
        out: &mut String,
        buffer: &mut String,
        mut value: impl FnMut(K, &mut String) -> bool,
    ) {
        out.push_str(&self.prefix);
        for column in &self.columns {
            if let Some(key) = column.key {
                buffer.clear();
                let keep = value(key, buffer);
                let cut = !(keep && column.right);
                // A job name or comment is other people's text, and every user sees every job.
                let shown = crate::text::safe(buffer);
                pad(out, &shown, column.width, column.right, cut);
            }
            out.push_str(&column.suffix);
        }
        out.push('\n');
    }
}

/// Rows of cells, the first of them the headings, each column as wide as its widest cell and
/// those in `right` flush right.
#[must_use]
pub fn fitted(rows: &[impl AsRef<[String]>], right: &[usize]) -> String {
    let refs: Vec<&[String]> = rows.iter().map(AsRef::as_ref).collect();
    fitted_inner(&refs, right)
}

#[inline(never)]
fn fitted_inner(rows: &[&[String]], right: &[usize]) -> String {
    let safe: Vec<Vec<_>> = rows
        .iter()
        .map(|row| row.iter().map(|cell| crate::text::safe(cell)))
        .map(Iterator::collect)
        .collect();
    let columns = safe.iter().map(Vec::len).max().unwrap_or(0);
    let widths: Vec<usize> = (0..columns)
        .map(|at| {
            let cells = safe.iter().filter_map(|row| row.get(at));
            cells.map(|cell| cell.chars().count()).max().unwrap_or(0)
        })
        .collect();
    let mut out = String::new();
    for row in &safe {
        let mut line = String::new();
        for (at, (cell, width)) in row.iter().zip(&widths).enumerate() {
            if at > 0 {
                line.push_str("  ");
            }
            pad(&mut line, cell, *width, right.contains(&at), false);
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

fn push_spaces(out: &mut String, mut count: usize) {
    const SPACES: &str = "                                ";
    while count >= SPACES.len() {
        out.push_str(SPACES);
        count -= SPACES.len();
    }
    if count > 0 {
        out.push_str(&SPACES[..count]);
    }
}

/// Appends `text`, which must be fit to be shown (see [`crate::text::safe`]), in a column
/// `width` characters wide, or as it is if `width` is zero.
pub fn pad(out: &mut String, text: &str, width: usize, right: bool, cut: bool) {
    if width == 0 {
        out.push_str(text);
        return;
    }
    if text.is_ascii() {
        let length = text.len();
        if length >= width {
            out.push_str(if cut { &text[..width] } else { text });
        } else if right {
            push_spaces(out, width - length);
            out.push_str(text);
        } else {
            out.push_str(text);
            push_spaces(out, width - length);
        }
        return;
    }
    let length = text.chars().count();
    if length >= width {
        if cut {
            out.extend(text.chars().take(width));
        } else {
            out.push_str(text);
        }
    } else if right {
        out.extend(iter::repeat_n(' ', width - length));
        out.push_str(text);
    } else {
        out.push_str(text);
        out.extend(iter::repeat_n(' ', width - length));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn letter(c: char) -> Option<char> {
        "abij".contains(c).then_some(c)
    }

    fn show(layout: &Layout<char>, keep: bool) -> String {
        let mut out = String::new();
        layout.line(&mut out, |k, b| {
            b.push_str(match k {
                'i' => "79941",
                'j' => "name",
                _ => "x",
            });
            keep
        });
        out
    }

    #[test]
    fn percent_formats_pad_and_cut_like_squeue() {
        let format = |f| Layout::percent(f, letter).0;
        assert_eq!(
            show(&format("x=%.3i;%.7i;%7i;%3j|"), false),
            "x=799;  79941;79941  ;nam|\n"
        );
        assert_eq!(
            show(&format("%.3i|%3i|%.0i|%.i|"), true),
            "79941|799|79941|79941|\n"
        );
        assert_eq!(show(&format("a%%b"), false), "ax\n");
        assert_eq!(show(&format("plain"), false), "plain\n");
        assert_eq!(show(&format("%i%"), false), "79941\n");
        assert_eq!(show(&format("%all"), false), "x|x|79941|name\n");
        assert_eq!(show(&format("x %all"), false), "x x|x|79941|name\n");
    }

    #[test]
    fn a_control_character_in_a_column_does_not_reach_the_terminal() {
        let mut out = String::new();
        let (layout, _) = Layout::percent("%i %.4j", letter);
        layout.line(&mut out, |k, b| {
            b.push_str(if k == 'i' { "a\x1b[31mb" } else { "\nc" });
            false
        });
        assert_eq!(out, "a?[31mb   ?c\n");
    }

    #[test]
    fn unknown_letters_stay_as_text_and_are_reported() {
        let (layout, bad) = Layout::percent("%i %!j|%-3i|%10.i|%5", letter);
        assert_eq!(bad, ['!', '-', '.']);
        assert_eq!(show(&layout, false), "79941 %!j|%-3i|%10.i|%5\n");
    }

    #[test]
    fn named_formats_default_to_twenty_wide() {
        let key = |n: &str| letter(n.to_ascii_lowercase().chars().next()?);
        let (layout, bad) = Layout::named("i:.7 ,J:0,i:,j,nosuch:3,|", key);
        assert_eq!(bad, ["nosuch", "|"]);
        let widths: Vec<_> = layout.columns.iter().map(|c| (c.width, c.right)).collect();
        assert_eq!(widths, [(7, true), (0, false), (0, false), (20, false)]);
        assert_eq!(layout.columns[0].suffix, " ");
        let out = show(&layout, false);
        assert_eq!(out, format!("  79941 name79941{:<20}\n", "name"));
    }
}
