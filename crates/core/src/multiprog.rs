//! The file of `srun --multi-prog`: which program each task runs, and with which arguments.
//! `srun` checks it before it asks for anything, and each node reads it again for its tasks.
//!
//! A line is `RANKS PROGRAM [ARGUMENT]...`, where `RANKS` is `*` or numbers and ranges
//! separated by commas. Words are split at blanks. `'...'` is taken as it stands, a backslash
//! takes the next character as it stands, `%t` is the number of the task and `%o` its place
//! among the numbers of its line. A line whose first character is `#` says nothing.

#[cfg(test)]
mod tests;

/// Longest file that is read.
pub const MOST: usize = 1 << 20;

/// A part of a word.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Piece {
    Text(String),
    /// `%t`
    Task,
    /// `%o`
    Offset,
}

#[derive(Clone, Debug)]
struct Line {
    /// First and last of each range, as written; none for `*`.
    ranks: Vec<(u32, u32)>,
    words: Vec<Vec<Piece>>,
}

/// What a file says.
#[derive(Clone, Debug)]
pub struct Programs {
    lines: Vec<Line>,
    /// The number of tasks that was given, or else what the file asks for.
    pub ntasks: u32,
    /// What was passed over.
    pub warnings: Vec<String>,
}

/// Why a file cannot be used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fault {
    /// A line is wrong, and perhaps in which way. Lines count from 1.
    Line(usize, Option<String>),
    /// No line says what this task runs.
    Missing(u32),
}

impl Programs {
    /// Reads a file for a step of `ntasks` tasks, or of as many as it names.
    pub fn parse(text: &str, ntasks: Option<u32>) -> Result<Self, Fault> {
        let mut read = Self {
            lines: Vec::new(),
            ntasks: 0,
            warnings: Vec::new(),
        };
        // The ranks named so far, in order and apart.
        let mut taken: Vec<(u32, u32)> = Vec::new();
        let mut star = false;
        for (number, line) in logical_lines(text) {
            let line = line.trim_start();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let wrong = |what: &str| Fault::Line(number, Some(what.to_owned()));
            if star {
                return Err(wrong("Task range specification with asterisk must be last"));
            }
            let (spec, rest) = line
                .split_once(|c: char| c.is_ascii_whitespace())
                .unwrap_or((line, ""));
            let mut ranks = Vec::new();
            if spec == "*" {
                star = true;
            } else {
                ranks = read.ranges(number, spec)?;
            }
            for &(first, last) in &ranks {
                if let Some(n) = ntasks
                    && last >= n
                {
                    let id = first.max(n);
                    return Err(wrong(&format!("Invalid task id, {id} >= ntasks")));
                }
                if let Some(twice) = take(&mut taken, first, last) {
                    return Err(wrong(&format!("Duplicate record for task {twice}")));
                }
            }
            let words = words(rest).map_err(wrong)?;
            if words.is_empty() {
                return Err(Fault::Line(number, None));
            }
            read.lines.push(Line { ranks, words });
        }
        let named = taken.last().map_or(1, |r| r.1.saturating_add(1));
        read.ntasks = ntasks.unwrap_or(named);
        if !star {
            // The first number that no range holds.
            let next = taken.iter().fold(0, |next, r| {
                if r.0 == next {
                    r.1.saturating_add(1)
                } else {
                    next
                }
            });
            if next < read.ntasks {
                return Err(Fault::Missing(next));
            }
        }
        Ok(read)
    }

    /// The ranges of a list such as `0,2-4`.
    fn ranges(&mut self, line: usize, spec: &str) -> Result<Vec<(u32, u32)>, Fault> {
        let wrong = |what: String| Fault::Line(line, Some(what));
        let bad = || wrong(format!("Invalid task range specification ({spec})"));
        let mut ranges = Vec::new();
        for item in spec.split(',') {
            if item.is_empty() {
                let why = format!("Invalid task range specification ({spec}) ignored.");
                if !self.warnings.contains(&why) {
                    self.warnings.push(why);
                }
                continue;
            }
            let (first, last) = item.split_once('-').unwrap_or((item, ""));
            let number = |text: &str| {
                let digits = text.bytes().all(|b| b.is_ascii_digit());
                text.parse::<u32>().ok().filter(|_| digits).ok_or_else(bad)
            };
            let first = number(first)?;
            let last = if last.is_empty() {
                first
            } else {
                number(last)?
            };
            if last < first {
                return Err(wrong(format!("Invalid task range, {item}")));
            }
            ranges.push((first, last));
        }
        Ok(ranges)
    }

    /// The program of a task and its arguments, without those of the command line.
    pub fn argv(&self, task: u32) -> Option<Vec<String>> {
        let (line, offset) = self.lines.iter().find_map(|line| {
            if line.ranks.is_empty() {
                return Some((line, task));
            }
            let mut before = 0_u32;
            for &(first, last) in &line.ranks {
                if (first..=last).contains(&task) {
                    return Some((line, before + (task - first)));
                }
                before = before.saturating_add(last - first).saturating_add(1);
            }
            None
        })?;
        let word = |pieces: &Vec<Piece>| {
            let piece = |p: &Piece| match p {
                Piece::Text(text) => text.clone(),
                Piece::Task => task.to_string(),
                Piece::Offset => offset.to_string(),
            };
            pieces.iter().map(piece).collect()
        };
        Some(line.words.iter().map(word).collect())
    }
}

/// The lines of the file, those that end in a backslash joined with the next, each with the
/// number of its first line.
fn logical_lines(text: &str) -> impl Iterator<Item = (usize, String)> {
    let mut lines = text.lines().zip(1..).peekable();
    std::iter::from_fn(move || {
        let (first, number) = lines.next()?;
        let mut joined = first.to_owned();
        while joined.bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 1
            && let Some((next, _)) = lines.peek().copied()
        {
            joined.pop();
            joined.push_str(next);
            lines.next();
        }
        Some((number, joined))
    })
}

/// Adds a range to those taken, which stay in order and apart. Returns a number that is in
/// it and was taken already.
fn take(taken: &mut Vec<(u32, u32)>, first: u32, last: u32) -> Option<u32> {
    let at = taken.partition_point(|r| r.1 < first);
    if let Some(r) = taken.get(at)
        && r.0 <= last
    {
        return Some(first.max(r.0));
    }
    taken.insert(at, (first, last));
    // Neighbours become one, so that a gap shows as a gap.
    let mut merged: Vec<(u32, u32)> = Vec::with_capacity(taken.len());
    for &(first, last) in taken.iter() {
        match merged.last_mut() {
            Some(before) if before.1.checked_add(1) == Some(first) => before.1 = last,
            _ => merged.push((first, last)),
        }
    }
    *taken = merged;
    None
}

/// Cuts the rest of a line into words.
fn words(text: &str) -> Result<Vec<Vec<Piece>>, &'static str> {
    fn literal(word: &mut Vec<Piece>, c: char) {
        match word.last_mut() {
            Some(Piece::Text(text)) => text.push(c),
            _ => word.push(Piece::Text(c.to_string())),
        }
    }
    let mut words = Vec::new();
    let mut word: Option<Vec<Piece>> = None;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c.is_ascii_whitespace() {
            words.extend(word.take());
            continue;
        }
        let word = word.get_or_insert_default();
        match c {
            '\'' => loop {
                match chars.next() {
                    Some('\'') => break,
                    Some(c) => literal(word, c),
                    None => return Err("Unterminated quote"),
                }
            },
            '\\' => {
                if let Some(c) = chars.next() {
                    literal(word, c);
                }
            }
            '%' => match chars.next() {
                Some('t') => word.push(Piece::Task),
                Some('o') => word.push(Piece::Offset),
                _ => {}
            },
            '\0' => return Err("A NUL byte"),
            c => literal(word, c),
        }
    }
    words.extend(word);
    Ok(words)
}
