//! What a job records about its results: names with values, set with `purr outcome` or written
//! to the file of `PURR_OUTCOME`, which `--dependency=afterif:...` can ask for.
//!
//! An outcome is kept among the labels of its job, each name behind `outcome.`, so it goes
//! wherever the record goes without a new shape for stored jobs. What the file of a job holds
//! reaches the controller in the note of its report, for the same reason: a report is part of
//! the stored log.

// GUARDRAIL-ALLOW(DESIGN-PARSE-DONT-VALIDATE): owner=API-DESIGN reason=distinct label, note, line, and condition functions check unrelated inputs for emptiness
use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};

/// Labels with this before their name hold the outcome.
pub const PREFIX: &str = "outcome.";
/// Names a job may record.
pub const MOST: usize = 32;
/// Bytes of a name and of a value.
pub const KEY: usize = 64;
/// Bytes of a value.
pub const VALUE: usize = 256;
/// Bytes of the file that a node reads.
pub const FILE: usize = 16 << 10;

/// Marks where the outcome begins in the note of a report. No note has such a byte.
const IN_NOTE: &str = "\u{1}outcome\n";

/// Names and values, the last value of each name.
pub type Entries = Vec<(String, String)>;

/// Whether a name can be recorded: letters, digits, `_`, `-` and `.`.
#[must_use]
pub fn valid_key(key: &str) -> bool {
    let fine = |c: char| c.is_ascii_alphanumeric() || "_-.".contains(c);
    !key.is_empty() && key.len() <= KEY && key.chars().all(fine)
}

/// A value without control characters, cut to what may be kept.
fn value(text: &str) -> String {
    let mut out: String = text.chars().filter(|c| !c.is_control()).collect();
    let cut = (0..=VALUE).rev().find(|&i| out.is_char_boundary(i));
    out.truncate(cut.unwrap_or(0));
    out
}

/// Adds to `entries`, or replaces, the value of a name; one too many is left out.
pub fn set(entries: &mut Entries, key: &str, text: &str) {
    if !valid_key(key) {
        return;
    }
    let text = value(text);
    if let Some(e) = entries.iter_mut().find(|e| e.0 == key) {
        e.1 = text;
    } else if entries.len() < MOST {
        entries.push((key.to_owned(), text));
    }
}

/// The `name=value` lines of a file. Empty lines and those that start with `#` are passed
/// over, as are those that are nothing of the kind.
#[must_use]
pub fn parse(text: &str) -> Entries {
    let mut entries = Entries::new();
    let lines = text.lines().map(str::trim);
    for line in lines.filter(|l| !l.is_empty() && !l.starts_with('#')) {
        if let Some((key, text)) = line.split_once('=') {
            set(&mut entries, key.trim_end(), text.trim_start());
        }
    }
    entries
}

/// The outcome among the labels of a job.
pub fn of(labels: &[(String, String)]) -> impl Iterator<Item = (&str, &str)> {
    labels
        .iter()
        .filter_map(|(name, value)| Some((name.strip_prefix(PREFIX)?, &**value)))
}

/// Records entries among the labels of a job. An empty value removes its name.
pub fn merge(labels: &mut Entries, entries: &[(String, String)]) {
    for (key, text) in entries {
        if !valid_key(key) {
            continue;
        }
        let name = format!("{PREFIX}{key}");
        labels.retain(|l| l.0 != name);
        if !text.is_empty() && of(labels).count() < MOST {
            labels.push((name, value(text)));
        }
    }
}

/// Whether `merge` would keep all of these, so that nothing is dropped in silence. It only
/// looks: an update of a large array asks this once for every task.
#[must_use]
pub fn fits(labels: &[(String, String)], entries: &[(String, String)]) -> bool {
    let adds = entries.iter().filter(|e| !e.1.is_empty());
    if !adds.clone().all(|(key, _)| valid_key(key)) {
        return false;
    }
    let mut names: BTreeSet<&str> = of(labels).map(|(name, _)| name).collect();
    entries.iter().all(|(key, text)| {
        if text.is_empty() {
            names.remove(&**key);
            return true;
        }
        names.insert(key);
        names.len() <= MOST
    })
}

/// Takes the outcome out of the labels, as for a new attempt.
pub fn forget(labels: &mut Entries) {
    labels.retain(|l| !l.0.starts_with(PREFIX));
}

/// The note of a report with these entries behind it.
#[must_use]
pub fn attach(note: Option<String>, entries: &[(String, String)]) -> Option<String> {
    if entries.is_empty() {
        return note;
    }
    let mut out = note.unwrap_or_default();
    out.push_str(IN_NOTE);
    for (key, text) in entries {
        out.push_str(key);
        out.push('=');
        out.push_str(text);
        out.push('\n');
    }
    Some(out)
}

/// The note of a report and the entries that came with it.
#[must_use]
pub fn detach(note: Option<String>) -> (Option<String>, Entries) {
    let Some(mut note) = note else {
        return (None, Entries::new());
    };
    let Some(at) = note.find(IN_NOTE) else {
        return (Some(note), Entries::new());
    };
    let entries = parse(&note[at + IN_NOTE.len()..]);
    note.truncate(at);
    (Some(note).filter(|n| !n.is_empty()), entries)
}

/// How a condition compares.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Op {
    /// Less.
    Lt,
    /// Less or equal.
    Le,
    /// Greater.
    Gt,
    /// Greater or equal.
    Ge,
    /// Equal.
    Eq,
    /// Not equal.
    Ne,
}

impl Op {
    const ALL: [(Self, &str); 6] = [
        (Self::Lt, "lt"),
        (Self::Le, "le"),
        (Self::Gt, "gt"),
        (Self::Ge, "ge"),
        (Self::Eq, "eq"),
        (Self::Ne, "ne"),
    ];

    fn name(self) -> &'static str {
        Self::ALL
            .iter()
            .find(|(op, _)| *op == self)
            .map_or("eq", |(_, name)| name)
    }
}

/// `loss.lt.0.5`: what an outcome has to say for `afterif` to be met. The words need no
/// quoting in a shell.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Condition {
    /// Of which name.
    pub key: String,
    /// How it compares.
    pub op: Op,
    /// With what. Numbers are compared as numbers.
    pub value: String,
}

impl Condition {
    /// Reads `NAME.OP.VALUE`, at the first of `.lt.`, `.le.`, `.gt.`, `.ge.`, `.eq.` and `.ne.`.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let found = Op::ALL.iter().filter_map(|&(op, name)| {
            let mark = format!(".{name}.");
            Some((text.find(&mark)?, op, mark.len()))
        });
        let (at, op, len) = found.min_by_key(|f| f.0)?;
        let (key, value) = (&text[..at], &text[at + len..]);
        let fine = valid_key(key) && !value.is_empty() && value.len() <= VALUE;
        fine.then(|| Self {
            key: key.to_owned(),
            op,
            value: value.to_owned(),
        })
    }

    /// Whether the outcome among these labels meets it. A name that is not there, and a value
    /// that is no number where one is compared, do not.
    #[must_use]
    pub fn holds(&self, labels: &[(String, String)]) -> bool {
        let Some((_, said)) = of(labels).find(|(key, _)| *key == self.key) else {
            return false;
        };
        // Even an all-digit digest must compare byte-for-byte.
        if self.key.starts_with(crate::artifact::PREFIX) && self.key.ends_with(".sha256") {
            return match self.op {
                Op::Eq => said == self.value,
                Op::Ne => said != self.value,
                Op::Lt | Op::Le | Op::Gt | Op::Ge => false,
            };
        }
        // No order if one of them is no number.
        let numbers = said.parse::<f64>().ok().zip(self.value.parse::<f64>().ok());
        let order = numbers.and_then(|(a, b)| a.partial_cmp(&b));
        match (self.op, order) {
            (Op::Eq, Some(order)) => order.is_eq(),
            (Op::Ne, Some(order)) => order.is_ne(),
            (Op::Eq, None) => said == self.value,
            (Op::Ne, None) => said != self.value,
            (Op::Lt, Some(order)) => order.is_lt(),
            (Op::Le, Some(order)) => order.is_le(),
            (Op::Gt, Some(order)) => order.is_gt(),
            (Op::Ge, Some(order)) => order.is_ge(),
            (_, None) => false,
        }
    }
}

/// Conditions as a dependency writes them, `loss.lt.0.5:acc.ge.0.9`.
#[must_use]
pub fn written(conditions: &[Condition]) -> String {
    let each: Vec<String> = conditions.iter().map(ToString::to_string).collect();
    each.join(":")
}

impl fmt::Display for Condition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.key, self.op.name(), self.value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(list: &[(&str, &str)]) -> Entries {
        list.iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn a_file_gives_the_last_value_of_each_name() {
        let text = "# results\nloss=0.5\nacc = 0.9\nnot a line\nbad key=1\n\nloss=0.25\n";
        assert_eq!(parse(text), entries(&[("loss", "0.25"), ("acc", "0.9")]));
        let many: Vec<String> = (0..40).map(|i| format!("k{i}=1")).collect();
        let many = many.join("\n");
        assert_eq!(parse(&many).len(), MOST);
        let long = format!("note={}é\x07", "x".repeat(VALUE - 1));
        assert_eq!(parse(&long)[0].1.len(), VALUE - 1);
    }

    #[test]
    fn labels_hold_it_beside_the_others() {
        let mut labels = entries(&[("commit", "9f2c")]);
        merge(&mut labels, &entries(&[("loss", "0.5"), ("acc", "0.9")]));
        merge(&mut labels, &entries(&[("loss", "0.4"), ("acc", "")]));
        let said: Vec<(&str, &str)> = of(&labels).collect();
        assert_eq!(said, [("loss", "0.4")]);
        assert_eq!(labels.len(), 2);
        forget(&mut labels);
        assert_eq!(labels, entries(&[("commit", "9f2c")]));
    }

    #[test]
    fn what_would_be_dropped_does_not_fit() {
        let full: Entries = (0..MOST)
            .map(|i| (format!("{PREFIX}k{i}"), "1".to_owned()))
            .collect();
        assert!(fits(&full, &entries(&[("k0", "2")])));
        assert!(!fits(&full, &entries(&[("new", "1")])));
        assert!(fits(&full, &entries(&[("k0", ""), ("new", "1")])));
        assert!(!fits(&[], &entries(&[("bad name", "1")])));
        assert!(fits(&[], &entries(&[("bad name", "")])));
    }

    #[test]
    fn a_report_carries_it_in_its_note() {
        let said = entries(&[("loss", "0.5"), ("model", "a=b")]);
        for note in [None, Some("cannot read the output".to_owned())] {
            let carried = attach(note.clone(), &said);
            assert_eq!(detach(carried), (note, said.clone()));
        }
        assert_eq!(attach(None, &[]), None);
        assert_eq!(detach(Some("plain".into())), (Some("plain".into()), vec![]));
    }

    #[test]
    fn conditions_compare_numbers_as_numbers_and_words_as_words() {
        let labels = entries(&[
            ("outcome.val.loss", "0.45"),
            ("outcome.stage", "done"),
            ("loss", "0"),
        ]);
        let holds = |text: &str| Condition::parse(text).is_some_and(|c| c.holds(&labels));
        for met in [
            "val.loss.lt.0.5",
            "val.loss.le.0.45",
            "val.loss.ge.4e-1",
            "val.loss.eq.0.450",
            "stage.eq.done",
            "stage.ne.failed",
        ] {
            assert!(holds(met), "{met}");
        }
        for unmet in [
            "val.loss.gt.0.5",
            "val.loss.ne.0.45",
            "stage.lt.1",
            "loss.lt.1",
            "missing.ne.1",
        ] {
            assert!(!holds(unmet), "{unmet}");
        }
        let c = Condition::parse("a.ge.b.lt.c").expect("a condition");
        assert_eq!(
            (c.key.as_str(), c.op, c.value.as_str()),
            ("a", Op::Ge, "b.lt.c")
        );
        assert_eq!(c.to_string(), "a.ge.b.lt.c");
        for wrong in ["loss", "loss.lt.", ".lt.1", "lo ss.lt.1", "loss<1"] {
            assert_eq!(Condition::parse(wrong), None, "{wrong}");
        }
    }
}
