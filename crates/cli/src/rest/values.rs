//! The values of request bodies, in the shapes Slurm writes them.

use std::collections::HashMap;

use purr_core::hostlist;
use purr_net::json::Value;

use super::reply::Failure;

/// A number that may be unset or without bound: Slurm takes `5` and
/// `{"set": true, "infinite": false, "number": 5}` alike.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Number {
    Unset,
    Infinite,
    Is(i64),
}

fn wrong(field: &str, what: &str) -> Failure {
    Failure::bad(format!("{field} is not {what}"))
}

pub(super) fn number(value: &Value, field: &str) -> Result<Number, Failure> {
    let whole = |v: &Value| v.as_i64().ok_or_else(|| wrong(field, "a whole number"));
    match value {
        Value::Null => Ok(Number::Unset),
        Value::Object(_) => {
            let is = |name: &str| value.get(name).and_then(Value::as_bool) == Some(true);
            let given = value.get("number").map(whole).transpose()?;
            Ok(if is("infinite") {
                Number::Infinite
            } else if value.get("set").and_then(Value::as_bool) == Some(false) {
                Number::Unset
            } else {
                given.map_or(Number::Unset, Number::Is)
            })
        }
        other => Ok(Number::Is(whole(other)?)),
    }
}

/// A whole number, if the field is set.
pub(super) fn set(value: &Value, field: &str) -> Result<Option<i64>, Failure> {
    match number(value, field)? {
        Number::Unset => Ok(None),
        Number::Is(n) => Ok(Some(n)),
        Number::Infinite => Err(wrong(field, "a number with a bound")),
    }
}

/// Text; `null` and the empty string say nothing.
pub(super) fn text<'v>(value: &'v Value, field: &str) -> Result<Option<&'v str>, Failure> {
    match value {
        Value::Null => Ok(None),
        other => {
            let text = other.as_str().ok_or_else(|| wrong(field, "a string"))?;
            Ok(Some(text).filter(|t| !t.is_empty()))
        }
    }
}

pub(super) fn flag(value: &Value, field: &str) -> Result<Option<bool>, Failure> {
    match value {
        Value::Null => Ok(None),
        other => other
            .as_bool()
            .map(Some)
            .ok_or_else(|| wrong(field, "true or false")),
    }
}

/// An array of strings; one string alone is a list of one.
pub(super) fn list<'v>(value: &'v Value, field: &str) -> Result<Vec<&'v str>, Failure> {
    let strings = || wrong(field, "a list of strings");
    match value {
        Value::Null => Ok(Vec::new()),
        Value::String(one) => Ok(if one.is_empty() {
            Vec::new()
        } else {
            vec![one]
        }),
        Value::Array(items) => items
            .iter()
            .map(|item| item.as_str().ok_or_else(strings))
            .collect(),
        Value::Bool(_) | Value::Number(_) | Value::Object(_) => Err(strings()),
    }
}

/// The members of an object with each name once: of a name given twice the last one counts, as
/// [`Value::get`] has it, and none is looked at twice.
pub(super) fn once(mut members: Vec<(String, Value)>) -> Vec<(String, Value)> {
    let places = members.iter().enumerate();
    let last: HashMap<String, usize> = places.map(|(at, m)| (m.0.clone(), at)).collect();
    let mut at = 0;
    members.retain(|m| {
        let keep = last.get(&m.0) == Some(&at);
        at += 1;
        keep
    });
    members
}

/// Most nodes that one request may name; a cluster has no more (`MaxNodeCount`).
const NAMES: u64 = 1 << 16;
/// The longest name that an expression may stand for, and most groups of brackets in one.
const NAME: usize = 255;
const GROUPS: usize = 8;

/// How many names one expression of node names stands for, how long they may get, and how
/// many groups of brackets it has, without writing any of them out.
fn measure(expression: &str) -> (u64, usize, usize) {
    let (mut names, mut length, mut groups) = (1_u64, 0, 0);
    let mut rest = expression;
    while let Some((head, tail)) = rest.split_once('[')
        && let Some((ranges, after)) = tail.split_once(']')
    {
        let (mut numbers, mut widest) = (0_u64, 0);
        for range in ranges.split(',') {
            let (first, last) = range.split_once('-').unwrap_or((range, range));
            let count = match (first.parse::<u64>(), last.parse::<u64>()) {
                (Ok(from), Ok(to)) => to.saturating_sub(from).saturating_add(1),
                _ => 1,
            };
            numbers = numbers.saturating_add(count);
            widest = widest.max(first.len()).max(last.len());
        }
        names = names.saturating_mul(numbers);
        length += head.len() + widest;
        groups += 1;
        rest = after;
    }
    (names, length + rest.len(), groups)
}

/// Refuses node names that stand for more nodes than a cluster has, or that are longer or
/// more deeply built than a name of a node is. All of a request are counted together, before
/// any is written out: a few bytes can stand for millions of names.
pub(super) fn bounded<'w>(words: impl IntoIterator<Item = &'w str>) -> Result<(), Failure> {
    let mut all = 0_u64;
    for expression in words.into_iter().flat_map(hostlist::split) {
        let (names, length, groups) = measure(expression);
        all = all.saturating_add(names);
        if all > NAMES {
            return Err(Failure::bad(format!("more than {NAMES} nodes are named")));
        }
        if length > NAME || groups > GROUPS {
            let shown: String = expression.chars().take(64).collect();
            return Err(Failure::bad(format!("not a name of nodes: {shown}...")));
        }
    }
    Ok(())
}

/// A typed Unix time or a scheduler instant such as `now+1h`.
pub(super) fn instant(value: &Value, field: &str) -> Result<Option<String>, Failure> {
    if let Value::String(word) = value {
        return Ok(Some(word.clone()));
    }
    Ok(set(value, field)?
        .filter(|at| *at > 0)
        .map(|at| format!("uts{at}")))
}

/// Bounded node selectors. Never discard a malformed or empty element.
pub(super) fn hosts(words: &[&str]) -> Result<Vec<String>, Failure> {
    bounded(words.iter().copied())?;
    if words.is_empty() {
        return Ok(Vec::new());
    }
    crate::glob::nodes(&words.join(",")).map_err(Failure::bad)
}

#[cfg(test)]
mod tests {
    use purr_net::json;

    use super::*;

    fn read(text: &str) -> Value {
        json::parse(text.as_bytes()).unwrap()
    }

    #[test]
    fn numbers_come_bare_or_in_their_object() {
        for (text, expected) in [
            ("5", Number::Is(5)),
            ("null", Number::Unset),
            (
                r#"{"set": true, "infinite": false, "number": 7}"#,
                Number::Is(7),
            ),
            (r#"{"number": 7}"#, Number::Is(7)),
            (r#"{"set": false, "number": 7}"#, Number::Unset),
            (r#"{"set": false, "infinite": true}"#, Number::Infinite),
            ("{}", Number::Unset),
        ] {
            assert_eq!(number(&read(text), "x").unwrap(), expected, "{text}");
        }
        for wrong in ["1.5", r#""5""#, r#"{"number": "5"}"#, "[5]"] {
            assert!(number(&read(wrong), "x").is_err(), "{wrong}");
        }
        assert_eq!(list(&read(r#""a""#), "x").unwrap(), ["a"]);
        assert!(list(&read("[1]"), "x").is_err());
        assert_eq!(text(&read(r#""""#), "x").unwrap(), None);
    }
}
