//! Command-line options with the conventions of GNU `getopt_long`, which Slurm uses.
//!
//! `--name value`, `--name=value`, unambiguous prefixes of long names, bundled short options
//! (`-nPX`) and attached values (`-j123`) all work. `--` ends the options.

use std::collections::VecDeque;
use std::fmt;

/// Whether an option takes a value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Takes {
    /// `--hold`.
    Nothing,
    /// `--time=10`, `--time 10`, `-t10`, `-t 10`.
    Value,
    /// `--json` or `--json=v0.0.44`; the value must be attached.
    Maybe,
}

/// One option. `T` identifies it to the caller.
#[derive(Clone, Copy, Debug)]
pub struct Opt<T> {
    /// Name without dashes; empty if there is only a short form.
    pub long: &'static str,
    /// One-letter form.
    pub short: Option<char>,
    /// Whether it takes a value.
    pub takes: Takes,
    /// What the caller gets back.
    pub id: T,
    /// Not one of Slurm's: only known by its full name, so that what an abbreviation or a
    /// mistake means stays as it is there, and left out of `--help`.
    pub own: bool,
}

impl<T> Opt<T> {
    /// An option that Slurm does not have.
    #[must_use]
    pub const fn own(mut self) -> Self {
        self.own = true;
        self
    }
}

/// Shorthand for tables: an option without a value.
#[must_use]
pub const fn flag<T>(long: &'static str, short: Option<char>, id: T) -> Opt<T> {
    let takes = Takes::Nothing;
    Opt {
        long,
        short,
        takes,
        id,
        own: false,
    }
}

/// Shorthand for tables: an option with a value.
#[must_use]
pub const fn value<T>(long: &'static str, short: Option<char>, id: T) -> Opt<T> {
    let takes = Takes::Value;
    Opt {
        long,
        short,
        takes,
        id,
        own: false,
    }
}

/// Shorthand for tables: an option with an optional attached value.
#[must_use]
pub const fn maybe<T>(long: &'static str, short: Option<char>, id: T) -> Opt<T> {
    let takes = Takes::Maybe;
    Opt {
        long,
        short,
        takes,
        id,
        own: false,
    }
}

/// A piece of the command line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item<T> {
    /// An option with its value, which is empty for a [`Takes::Nothing`] option.
    Opt(T, Option<String>),
    /// Anything else.
    Operand(String),
}

/// A mistake on the command line. The text is what `getopt_long` prints after the command name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mistake(pub String);

impl fmt::Display for Mistake {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Whether options may follow operands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    /// `squeue`, `sacct`, `scontrol` and others: options may come anywhere.
    Any,
    /// `sbatch`, `srun`, `salloc`: the first operand ends the options.
    OptionsFirst,
}

/// Reads a command line piece by piece.
#[derive(Debug)]
pub struct Reader<'t, T> {
    table: &'t [Opt<T>],
    args: VecDeque<String>,
    /// Rest of a group of short options.
    group: String,
    order: Order,
    /// Everything left is an operand.
    ended: bool,
}

impl<'t, T: Copy> Reader<'t, T> {
    /// Starts reading.
    #[must_use]
    pub fn new(table: &'t [Opt<T>], order: Order, args: impl IntoIterator<Item = String>) -> Self {
        Self {
            table,
            args: args.into_iter().collect(),
            group: String::new(),
            order,
            ended: false,
        }
    }

    /// What was not read yet.
    #[must_use]
    pub fn rest(self) -> Vec<String> {
        self.args.into()
    }

    fn short(&mut self) -> Result<Item<T>, Mistake> {
        let mut chars = self.group.chars();
        let c = chars.next().unwrap_or_default();
        let rest = chars.as_str().to_owned();
        let Some(opt) = self.table.iter().find(|o| o.short == Some(c)) else {
            self.group = rest;
            return Err(Mistake(format!("invalid option -- '{c}'")));
        };
        if opt.takes == Takes::Nothing {
            self.group = rest;
            return Ok(Item::Opt(opt.id, None));
        }
        self.group.clear();
        let attached = (!rest.is_empty()).then_some(rest);
        if opt.takes == Takes::Maybe || attached.is_some() {
            return Ok(Item::Opt(opt.id, attached));
        }
        match self.args.pop_front() {
            Some(v) => Ok(Item::Opt(opt.id, Some(v))),
            None => Err(Mistake(format!("option requires an argument -- '{c}'"))),
        }
    }

    fn long(&mut self, text: &str) -> Result<Item<T>, Mistake> {
        let (name, attached) = match text.split_once('=') {
            Some((n, v)) => (n, Some(v.to_owned())),
            None => (text, None),
        };
        let exact = self.table.iter().find(|o| o.long == name);
        let starts = |o: &&Opt<T>| !name.is_empty() && !o.own && o.long.starts_with(name);
        let mut similar = self.table.iter().filter(starts);
        let opt = match (exact, similar.next(), similar.next()) {
            (Some(o), ..) | (None, Some(o), None) => o,
            (None, Some(_), Some(_)) => {
                let all: Vec<String> = self
                    .table
                    .iter()
                    .filter(starts)
                    .map(|o| format!(" '--{}'", o.long))
                    .collect();
                let all = all.concat();
                return Err(Mistake(format!(
                    "option '--{name}' is ambiguous; possibilities:{all}"
                )));
            }
            (None, None, _) => return Err(Mistake(format!("unrecognized option '--{name}'"))),
        };
        match (opt.takes, attached) {
            (Takes::Nothing, Some(_)) => {
                let why = format!("option '--{}' doesn't allow an argument", opt.long);
                Err(Mistake(why))
            }
            (Takes::Value, None) => {
                let why = || format!("option '--{}' requires an argument", opt.long);
                let next = self.args.pop_front().ok_or_else(|| Mistake(why()))?;
                Ok(Item::Opt(opt.id, Some(next)))
            }
            (_, v) => Ok(Item::Opt(opt.id, v)),
        }
    }
}

impl<T: Copy> Iterator for Reader<'_, T> {
    type Item = Result<Item<T>, Mistake>;

    fn next(&mut self) -> Option<Self::Item> {
        if !self.group.is_empty() {
            return Some(self.short());
        }
        let arg = self.args.pop_front()?;
        if self.ended {
            return Some(Ok(Item::Operand(arg)));
        }
        if arg == "--" {
            self.ended = true;
            return self.next();
        }
        if let Some(text) = arg.strip_prefix("--") {
            return Some(self.long(text));
        }
        match arg.strip_prefix('-') {
            // A single dash is an operand by convention: standard input.
            Some(group) if !group.is_empty() => {
                group.clone_into(&mut self.group);
                Some(self.short())
            }
            _ => {
                self.ended = self.order == Order::OptionsFirst;
                Some(Ok(Item::Operand(arg)))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TABLE: &[Opt<&str>] = &[
        flag("noheader", Some('n'), "n"),
        flag("parsable", Some('p'), "p"),
        flag("parsable2", Some('P'), "P"),
        value("partition", Some('r'), "r"),
        value("jobs", Some('j'), "j"),
        maybe("json", None, "json"),
    ];

    fn read(order: Order, line: &str) -> Vec<Result<Item<&'static str>, Mistake>> {
        let args = line.split_whitespace().map(str::to_owned);
        Reader::new(TABLE, order, args).collect()
    }

    fn all(order: Order, line: &str) -> String {
        let show = |i: Result<Item<&str>, Mistake>| match i {
            Ok(Item::Opt(id, None)) => format!("[{id}]"),
            Ok(Item::Opt(id, Some(v))) => format!("[{id}={v}]"),
            Ok(Item::Operand(o)) => o,
            Err(m) => format!("<{m}>"),
        };
        let parts: Vec<String> = read(order, line).into_iter().map(show).collect();
        parts.join(" ")
    }

    #[test]
    fn all_the_usual_spellings_work() {
        let any = |l| all(Order::Any, l);
        assert_eq!(any("-nPj5 -j 6 -j=7"), "[n] [P] [j=5] [j=6] [j==7]");
        assert_eq!(
            any("--jobs=1 --jobs 2 --job 3 --noh"),
            "[j=1] [j=2] [j=3] [n]"
        );
        assert_eq!(any("--json x --json=v1"), "[json] x [json=v1]");
        assert_eq!(any("show job 1 --json"), "show job 1 [json]");
        assert_eq!(any("-n -- -n --jobs - x"), "[n] -n --jobs - x");
        assert_eq!(any("--parsable"), "[p]", "an exact name is never ambiguous");
    }

    #[test]
    fn the_command_ends_the_options_of_launchers() {
        let first = |l| all(Order::OptionsFirst, l);
        assert_eq!(
            first("-n -r main cmd -n --jobs=2"),
            "[n] [r=main] cmd -n --jobs=2"
        );
        assert_eq!(first("-n -- -x"), "[n] -x");
    }

    #[test]
    fn mistakes_read_like_getopt() {
        let any = |l| all(Order::Any, l);
        assert_eq!(any("--nope"), "<unrecognized option '--nope'>");
        assert_eq!(any("-nz"), "[n] <invalid option -- 'z'>");
        assert_eq!(any("--jobs"), "<option '--jobs' requires an argument>");
        assert_eq!(any("-j"), "<option requires an argument -- 'j'>");
        assert_eq!(
            any("--noheader=1"),
            "<option '--noheader' doesn't allow an argument>"
        );
        assert_eq!(
            any("--par"),
            "<option '--par' is ambiguous; possibilities: '--parsable' '--parsable2' '--partition'>"
        );
    }
}
