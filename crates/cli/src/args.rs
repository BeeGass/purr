//! A command line read into the options that were given, by long name, and the operands.

use std::time::Duration;

use purr_core::view::ME;

use crate::opts::{Item, Opt, Order, Reader, Takes};
use crate::{Stop, bad_option, text};

/// Reads a table of options written as `name=x` (takes a value), `name?x` (may have one
/// attached) or `name:x` (takes none), `x` being the short letter if there is one. Each
/// option is known to the caller by its long name. A `+` in front marks one that Slurm does
/// not have, see [`Opt::own`].
#[must_use]
pub fn table(spec: &'static str) -> Vec<Opt<&'static str>> {
    let option = |word: &'static str| {
        let (own, word) = word
            .strip_prefix('+')
            .map_or((false, word), |word| (true, word));
        let (name, rest) = word.split_at(word.find(['=', '?', ':'])?);
        let mut rest = rest.chars();
        let takes = match rest.next()? {
            '=' => Takes::Value,
            '?' => Takes::Maybe,
            _ => Takes::Nothing,
        };
        Some(Opt {
            long: name,
            short: rest.next(),
            takes,
            id: name,
            own,
        })
    };
    spec.split_whitespace().filter_map(option).collect()
}

/// What was on a command line.
#[derive(Debug, Default)]
pub struct Args {
    /// The options in the order given.
    given: Vec<(&'static str, Option<String>)>,
    /// Everything else.
    pub operands: Vec<String>,
}

impl Args {
    /// Reads `args` against the options of `spec`. Those named in `next` take the following
    /// word as their value when none is attached and that word is not an option.
    ///
    /// # Errors
    /// Returns a `Stop` error if option parsing fails.
    pub fn read(
        cmd: &str,
        spec: &'static str,
        args: Vec<String>,
        next: &[&str],
    ) -> Result<Self, Stop> {
        Self::ordered(cmd, &table(spec), Order::Any, args, next)
    }

    fn ordered(
        cmd: &str,
        options: &[Opt<&'static str>],
        order: Order,
        args: Vec<String>,
        next: &[&str],
    ) -> Result<Self, Stop> {
        let mut read = Self::default();
        let mut open = false;
        for item in Reader::new(options, order, args) {
            match item.map_err(|m| bad_option(cmd, &m))? {
                Item::Opt(name, value) => {
                    open = value.is_none() && next.contains(&name);
                    read.given.push((name, value));
                }
                Item::Operand(word) => match read.given.last_mut() {
                    Some((_, value)) if std::mem::take(&mut open) => *value = Some(word),
                    _ => read.operands.push(word), // exhaustive-ok: guarded Option match
                },
            }
        }
        Ok(read)
    }

    /// [`Self::read`] for a command that answers `--help` or `--usage` with `help` and
    /// `--version` with its version, as they all do.
    ///
    /// # Errors
    /// Returns `Stop::Fail` on invalid options or `Stop::Print` for help, usage, or version.
    pub fn command(
        cmd: &str,
        spec: &'static str,
        help: &str,
        args: Vec<String>,
        next: &[&str],
    ) -> Result<Self, Stop> {
        Self::read(cmd, spec, args, next)?.unless_asked(help)
    }

    /// [`Self::command`] for one that runs another: the first operand ends the options, since
    /// what follows it belongs to that.
    ///
    /// # Errors
    /// Returns `Stop::Fail` on invalid options before the first operand, or `Stop::Print` for
    /// help, usage, or version.
    pub fn before_command(
        cmd: &str,
        spec: &'static str,
        help: &str,
        args: Vec<String>,
    ) -> Result<Self, Stop> {
        Self::before_command_with(cmd, &table(spec), help, args)
    }

    /// Also accept options declared by the site for this invocation.
    pub(crate) fn before_command_with(
        cmd: &str,
        options: &[Opt<&'static str>],
        help: &str,
        args: Vec<String>,
    ) -> Result<Self, Stop> {
        Self::ordered(cmd, options, Order::OptionsFirst, args, &[])?.unless_asked(help)
    }

    fn unless_asked(self, help: &str) -> Result<Self, Stop> {
        if self.has("help") || self.has("usage") {
            return Err(Stop::Print(help.to_owned()));
        }
        if self.has("version") {
            return Err(Stop::Print(format!("{}\n", text::VERSION)));
        }
        Ok(self)
    }

    /// `--iterate`: how long to wait before listing again, in whole seconds above zero.
    ///
    /// # Errors
    /// Returns `Stop::Fail` if `--iterate` is not a positive duration in whole seconds.
    pub fn interval(&self, cmd: &str) -> Result<Option<Duration>, Stop> {
        let Some(value) = self.get("iterate") else {
            return Ok(None);
        };
        let seconds = purr_conf::grammar::seconds(value).filter(|s| *s > 0);
        let bad = || Stop::error(cmd, format_args!("Invalid --iterate value: {value}"));
        Ok(Some(Duration::from_secs(seconds.ok_or_else(bad)?)))
    }

    /// Whether an option was given.
    #[must_use]
    pub fn has(&self, name: &str) -> bool {
        self.given.iter().any(|g| g.0 == name)
    }

    /// All values, in command-line order, for an option whose occurrences add up.
    pub(crate) fn values<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
        self.given
            .iter()
            .filter(move |g| g.0 == name)
            .filter_map(|g| g.1.as_deref())
    }

    /// The value of the last occurrence of an option.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&str> {
        let last = self.given.iter().rev().find(|g| g.0 == name);
        last.and_then(|g| g.1.as_deref())
    }
}

/// The items of a list separated by commas.
pub fn items(value: Option<&str>) -> impl Iterator<Item = &str> {
    let parts = value.into_iter().flat_map(|v| v.split(','));
    parts.filter(|v| !v.is_empty())
}

/// The id of a user given by number or login name.
#[must_use]
pub fn uid(name: &str) -> Option<u32> {
    let named = || purr_sys::user::by_name(name).map(|u| u.uid);
    name.parse().ok().or_else(named)
}

/// The user whose jobs are asked for, given by number or login name. One's own name means
/// [`ME`], since one may have another number in the cluster that is asked.
#[must_use]
pub fn whose(name: &str) -> Option<u32> {
    let own = rustix::process::getuid().as_raw();
    let by_number = name.parse().ok();
    by_number.or_else(|| uid(name).map(|uid| if uid == own { ME } else { uid }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_may_follow_and_the_last_one_counts() {
        let read = |line: &str| {
            let args = line.split_whitespace().map(str::to_owned).collect();
            Args::read("x", "noheader:h jobs?j", args, &["jobs"]).unwrap()
        };
        let a = read("-j 1 -h -j 2 word");
        assert_eq!((a.get("jobs"), a.has("noheader")), (Some("2"), true));
        assert_eq!(a.operands, ["word"]);
        let b = read("-j -h 5 --jobs=");
        assert_eq!(
            (b.get("jobs"), &b.operands[..]),
            (Some(""), &["5".to_owned()][..])
        );
    }
}
