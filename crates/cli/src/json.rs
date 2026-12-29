//! Just enough of a JSON writer for `--json`: indented as Slurm indents, `/` escaped as
//! Slurm escapes it, and the shapes of its data parser that the commands share.

use std::fmt::{Display, Write};

use purr_conf::grammar::signal_name;
use purr_core::job::Exit;

/// The data parser whose documents these are.
const PARSER: &str = "data_parser/v0.0.44";

/// Slurm's number that may be unset or without bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Num {
    /// A value.
    Is(i64),
    /// No value.
    Unset,
    /// No limit.
    Infinite,
}

impl<T: Into<i64>> From<Option<T>> for Num {
    fn from(value: Option<T>) -> Self {
        value.map_or(Self::Unset, |v| Self::Is(v.into()))
    }
}

/// A document being written. Members of an object have a key, those of an array the key `""`.
#[derive(Debug, Default)]
pub struct Json {
    out: String,
    /// For every open object or array: whether it has a member already.
    open: Vec<bool>,
    /// All on one line.
    flat: bool,
    /// `/` is written as it is.
    plain: bool,
}

impl Json {
    /// [`Self::compact`] if `compact`, else [`Self::document`].
    #[must_use]
    pub fn shaped(compact: bool, members: impl FnOnce(&mut Self)) -> String {
        if compact {
            Self::compact(members)
        } else {
            Self::document(members)
        }
    }

    /// A document that is one object, on one line and with nothing that JSON does not ask for:
    /// for programs, which pay for every character.
    #[must_use]
    pub fn compact(members: impl FnOnce(&mut Self)) -> String {
        let mut json = Self {
            flat: true,
            plain: true,
            ..Self::default()
        };
        json.nest('{', '}', members);
        json.out.push('\n');
        json.out
    }

    /// A document that is one object.
    #[must_use]
    pub fn document(members: impl FnOnce(&mut Self)) -> String {
        let mut json = Self::default();
        json.nest('{', '}', members);
        json.out.push('\n');
        json.out
    }

    /// An object on a line of its own.
    #[must_use]
    pub fn line(members: impl FnOnce(&mut Self)) -> String {
        let mut json = Self {
            flat: true,
            ..Self::default()
        };
        json.nest('{', '}', members);
        json.out.push('\n');
        json.out
    }

    fn newline(&mut self) {
        if self.flat {
            return;
        }
        self.out.push('\n');
        for _ in &self.open {
            self.out.push_str("  ");
        }
    }

    fn member(&mut self, key: &str) {
        if let Some(more) = self.open.last_mut() {
            if std::mem::replace(more, true) {
                self.out.push(',');
            }
            self.newline();
        }
        if !key.is_empty() {
            self.string(key);
            self.out.push_str(if self.flat { ":" } else { ": " });
        }
    }

    fn nest(&mut self, open: char, close: char, members: impl FnOnce(&mut Self)) {
        self.out.push(open);
        self.open.push(false);
        members(self);
        if self.open.pop() == Some(true) {
            self.newline();
        }
        self.out.push(close);
    }

    fn string(&mut self, s: &str) {
        self.out.push('"');
        for c in s.chars() {
            match c {
                '/' if self.plain => self.out.push(c),
                '"' | '\\' | '/' => {
                    self.out.push('\\');
                    self.out.push(c);
                }
                '\n' => self.out.push_str("\\n"),
                '\r' => self.out.push_str("\\r"),
                '\t' => self.out.push_str("\\t"),
                // DEL and the C1 controls too: a terminal obeys them when a document is printed.
                c if c.is_control() => {
                    let _ = write!(self.out, "\\u{:04x}", u32::from(c));
                }
                c => self.out.push(c),
            }
        }
        self.out.push('"');
    }

    /// A member whose text is JSON already: a number, `true` or `null`.
    pub fn raw(&mut self, key: &str, value: impl Display) {
        self.member(key);
        let _ = write!(self.out, "{value}");
    }

    /// A string.
    pub fn str(&mut self, key: &str, value: &str) {
        self.member(key);
        self.string(value);
    }

    /// An object.
    pub fn obj(&mut self, key: &str, members: impl FnOnce(&mut Self)) {
        self.member(key);
        self.nest('{', '}', members);
    }

    /// An array.
    pub fn arr(&mut self, key: &str, items: impl FnOnce(&mut Self)) {
        self.member(key);
        self.nest('[', ']', items);
    }

    /// An array of strings.
    pub fn strs<S: AsRef<str>>(&mut self, key: &str, values: impl IntoIterator<Item = S>) {
        self.arr(key, |j| {
            for v in values {
                j.str("", v.as_ref());
            }
        });
    }

    /// `{"set", "infinite", "number"}`.
    pub fn num(&mut self, key: &str, value: impl Into<Num>) {
        let (set, infinite, number) = match value.into() {
            Num::Is(n) => (true, false, n),
            Num::Unset => (false, false, 0),
            Num::Infinite => (false, true, 0),
        };
        self.obj(key, |j| {
            j.raw("set", set);
            j.raw("infinite", infinite);
            j.raw("number", number);
        });
    }

    /// The object for an exit status.
    pub fn exit(&mut self, key: &str, exit: Exit) {
        let signalled = exit.signal != 0;
        let status = match (signalled, exit.code) {
            (true, _) => "SIGNALED",
            (false, 0) => "SUCCESS",
            (false, _) => "ERROR",
        };
        self.obj(key, |j| {
            j.strs("status", [status]);
            j.num("return_code", (!signalled).then_some(exit.code));
            j.obj("signal", |j| {
                j.num("id", signalled.then_some(exit.signal));
                let number = i32::from(exit.signal);
                let name = match signal_name(number) {
                    Some(name) => name.to_owned(),
                    None if signalled => number.to_string(),
                    None => String::new(),
                };
                j.str("name", &name);
            });
        });
    }

    /// The `meta`, `errors` and `warnings` members that close every document of a command.
    pub fn trailer(&mut self, command: &[&str], cluster: &str) {
        let user = purr_sys::user::by_uid(rustix::process::getuid().as_raw());
        let gid = rustix::process::getgid().as_raw();
        self.close(&Closing {
            user: &user.map(|u| u.name).unwrap_or_default(),
            group: &purr_sys::user::group_name(gid).unwrap_or_default(),
            command,
            cluster,
            ..Closing::default()
        });
    }

    /// The same for a document that is made for somebody else.
    pub fn close(&mut self, closing: &Closing<'_>) {
        self.obj("meta", |j| {
            j.obj("plugin", |j| {
                j.str("type", closing.kind);
                j.str("name", "");
                j.str("data_parser", PARSER);
                j.str("accounting_storage", "");
            });
            j.obj("client", |j| {
                j.str("source", closing.source);
                j.str("user", closing.user);
                j.str("group", closing.group);
            });
            j.strs("command", closing.command);
            j.obj("slurm", |j| {
                j.obj("version", |j| {
                    j.str("major", env!("CARGO_PKG_VERSION_MAJOR"));
                    j.str("micro", env!("CARGO_PKG_VERSION_PATCH"));
                    j.str("minor", env!("CARGO_PKG_VERSION_MINOR"));
                });
                j.str("release", env!("CARGO_PKG_VERSION"));
                j.str("cluster", closing.cluster);
            });
        });
        self.arr("errors", |j| {
            for remark in closing.errors {
                j.obj("", |j| {
                    j.str("description", &remark.description);
                    // Slurm's numbers are not part of what it documents.
                    j.raw("error_number", -1);
                    j.str("error", &remark.error);
                    j.str("source", &remark.source);
                });
            }
        });
        self.arr("warnings", |j| {
            for remark in closing.warnings {
                j.obj("", |j| {
                    j.str("description", &remark.description);
                    j.str("source", &remark.source);
                });
            }
        });
    }
}

/// One entry of `errors` or `warnings`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Remark {
    /// What went wrong, in full.
    pub description: String,
    /// Slurm's short text for an error; warnings have none.
    pub error: String,
    /// Where it was seen.
    pub source: String,
}

/// Who asked, what was run and what went wrong: the members that close a document.
#[derive(Clone, Copy, Debug, Default)]
pub struct Closing<'a> {
    /// `meta.plugin.type`.
    pub kind: &'a str,
    /// Where the request came from.
    pub source: &'a str,
    /// Whose it is, and their primary group.
    pub user: &'a str,
    /// The group of that user.
    pub group: &'a str,
    /// What was run.
    pub command: &'a [&'a str],
    /// The cluster that answered.
    pub cluster: &'a str,
    /// What failed.
    pub errors: &'a [Remark],
    /// What did not fail but should be known.
    pub warnings: &'a [Remark],
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn documents_are_indented_escaped_and_closed() {
        let text = Json::document(|j| {
            j.str("path", "/a \"b\"\n\u{1}\u{7f}\u{9b}");
            j.arr("none", |_| {});
            j.obj("o", |j| j.strs("list", ["x", "y"]));
            j.num("limit", Num::Infinite);
        });
        assert_eq!(
            text,
            r#"{
  "path": "\/a \"b\"\n\u0001\u007f\u009b",
  "none": [],
  "o": {
    "list": [
      "x",
      "y"
    ]
  },
  "limit": {
    "set": false,
    "infinite": true,
    "number": 0
  }
}
"#
        );
    }

    #[test]
    fn exit_statuses_name_their_signals() {
        let show = |code, signal| Json::document(|j| j.exit("e", Exit { code, signal }));
        assert!(show(0, 9).contains("\"SIGNALED\""));
        assert!(show(0, 9).contains("\"name\": \"KILL\""));
        assert!(show(0, 125).contains("\"name\": \"125\""));
        assert!(show(3, 0).contains("\"ERROR\""));
        assert!(show(0, 0).contains("\"SUCCESS\""));
    }
}
