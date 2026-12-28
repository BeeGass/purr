//! Compact lists of host names: `node[1-3,07-09],login`.
// GUARDRAIL-ALLOW(DESIGN-PARSE-DONT-VALIDATE): owner=API-DESIGN reason=distinct string and slice inputs check emptiness independently

use std::fmt::Write;

/// Most names one expression may expand to.
const MAX_NAMES: usize = 1 << 20;
/// Keep a long repeated prefix and a short range from multiplying into GiBs.
const MAX_BYTES: usize = 64 << 20;

fn items(list: &str) -> impl Iterator<Item = &str> {
    let mut depth = 0_usize;
    list.split(move |c| {
        match c {
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            _ => {}
        }
        c == ',' && depth == 0
    })
    .map(str::trim)
}

/// Splits at commas that are outside brackets.
#[must_use]
pub fn split(list: &str) -> Vec<&str> {
    items(list).filter(|s| !s.is_empty()).collect()
}

/// Expands a list. `None` if it is malformed or absurdly long.
#[must_use]
pub fn expand(list: &str) -> Option<Vec<String>> {
    let mut bytes = MAX_BYTES;
    let mut out = Vec::new();
    for item in split(list) {
        expand_one(item, &mut out, MAX_NAMES, &mut bytes, false)?;
    }
    Some(out)
}

/// Expand a selector, including globs left for the caller to match. Unlike a
/// plain host list, empty entries are errors. Free-form names may also have
/// literal nonnumeric brackets such as `model[test]` alongside numeric ranges.
#[must_use]
pub fn patterns(list: &str, max: usize, free_form: bool) -> Option<Vec<String>> {
    let mut bytes = MAX_BYTES;
    let mut out = Vec::new();
    for item in items(list) {
        if item.is_empty() {
            return None;
        }
        expand_one(item, &mut out, max.min(MAX_NAMES), &mut bytes, free_form)?;
    }
    Some(out)
}

/// `3` or `08-11`: the first number, the last one, and how many digits they have at least.
fn range(text: &str) -> Option<(u64, u64, usize)> {
    let (first, last) = text.split_once('-').unwrap_or((text, text));
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(first) || !digits(last) {
        return None;
    }
    let (from, to): (u64, u64) = (first.parse().ok()?, last.parse().ok()?);
    (from <= to && to - from < MAX_NAMES as u64).then_some((from, to, first.len()))
}

/// Adds the names that one item stands for. Several bracket groups multiply.
fn expand_one(
    item: &str,
    out: &mut Vec<String>,
    max: usize,
    bytes: &mut usize,
    free_form: bool,
) -> Option<()> {
    let room = max.checked_sub(out.len())?;
    if room == 0 {
        return None;
    }
    let mut names = vec![String::new()];
    let mut width = 0;
    let mut rest = item;
    while let Some((head, tail)) = rest.split_once('[') {
        let (body, tail) = tail.split_once(']')?;
        if head.contains(']') || body.contains('[') {
            return None;
        }
        if free_form && body.starts_with(|c: char| c.is_alphabetic()) {
            let literal = &rest[..rest.len() - tail.len()];
            width += literal.len();
            if width > *bytes / names.len() {
                return None;
            }
            for name in &mut names {
                name.push_str(literal);
            }
            rest = tail;
            continue;
        }
        let ranges = body.split(',').map(range).collect::<Option<Vec<_>>>()?;
        let count: u64 = ranges.iter().map(|(from, to, _)| to - from + 1).sum();
        let next = count.saturating_mul(names.len() as u64);
        let widest = ranges
            .iter()
            .map(|&(_, n, w)| w.max(n.checked_ilog10().unwrap_or(0) as usize + 1))
            .max()?;
        width += head.len() + widest;
        if next > room as u64 || width > *bytes / next as usize {
            return None;
        }
        if let [(n, end, w)] = ranges[..]
            && n == end
        {
            for name in &mut names {
                write!(name, "{head}{n:0w$}").ok()?;
            }
            rest = tail;
            continue;
        }
        let numbers = || {
            ranges
                .iter()
                .flat_map(|&(from, to, w)| (from..=to).map(move |n| (n, w)))
        };
        let longer = names
            .iter()
            .flat_map(|name| numbers().map(move |(n, w)| format!("{name}{head}{n:0w$}")));
        names = longer.collect();
        rest = tail;
    }
    if rest.contains(']') {
        return None;
    }
    *bytes = bytes.checked_sub((width + rest.len()).checked_mul(names.len())?)?;
    out.extend(names.into_iter().map(|name| name + rest));
    Some(())
}

/// Whether a selector needs an inventory to expand.
#[must_use]
pub fn magic(pattern: &str) -> bool {
    pattern.contains(['*', '?'])
}

/// Match a complete name. `?` consumes one character. Case folding is ASCII only.
#[must_use]
pub fn matches(mut pattern: &str, mut word: &str, fold: bool) -> bool {
    if !magic(pattern) {
        return if fold {
            pattern.eq_ignore_ascii_case(word)
        } else {
            pattern == word
        };
    }
    let mut retry: Option<(&str, &str)> = None;
    while let Some(c) = word.chars().next() {
        match pattern.chars().next() {
            Some('*') => {
                pattern = pattern.trim_start_matches('*');
                if pattern.is_empty() {
                    return true;
                }
                retry = Some((pattern, word));
            }
            Some(p) if p == '?' || p == c || fold && p.eq_ignore_ascii_case(&c) => {
                pattern = &pattern[p.len_utf8()..];
                word = &word[c.len_utf8()..];
            }
            _ => {
                let Some((tail, was)) = retry else {
                    return false;
                };
                let Some(skip) = was.chars().next() else {
                    return false;
                };
                pattern = tail;
                word = &was[skip.len_utf8()..];
                retry = Some((tail, word));
            }
        }
    }
    pattern.trim_start_matches('*').is_empty()
}

/// Resolve every pattern or refuse the entire selection. Preserve expression
/// order and inventory order within each wildcard, without duplicate names.
///
/// # Errors
/// Returns an error if wildcard comparisons exceed the budget, any pattern
/// matches no known name, or the resulting list is empty.
// GUARDRAIL-ALLOW(DESIGN-STRINGLY-ERR): owner=API-DESIGN reason=preserves cross-crate Result<_, String> contract
pub fn resolve<'a>(
    kind: &str,
    patterns: &[String],
    names: &[&'a str],
) -> Result<Vec<String>, String> {
    use std::collections::HashSet;
    let known: HashSet<_> = names.iter().copied().collect();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut comparisons = 8_000_000_usize;
    for pattern in patterns {
        let mut matched = false;
        let mut take = |name: &'a str| {
            matched = true;
            if seen.insert(name) {
                out.push(name.to_owned());
            }
        };
        if magic(pattern) {
            comparisons = comparisons
                .checked_sub(names.len())
                .ok_or_else(|| format!("too many {kind} wildcard comparisons"))?;
            for &name in names {
                if matches(pattern, name, false) {
                    take(name);
                }
            }
        } else if let Some(name) = known.get(pattern.as_str()) {
            take(name);
        }
        if !matched {
            return Err(format!("no {kind} matches {pattern}"));
        }
    }
    if out.is_empty() {
        return Err(format!("empty {kind} list"));
    }
    Ok(out)
}

/// Splits a name into prefix and trailing number.
fn number(name: &str) -> Option<(&str, u64, usize)> {
    let digits = name.bytes().rev().take_while(u8::is_ascii_digit).count();
    // Longer numbers would not fit; treat such names as plain text.
    if digits == 0 || digits > 18 {
        return None;
    }
    let (prefix, tail) = name.split_at(name.len() - digits);
    Some((prefix, tail.parse().ok()?, digits))
}

/// Writes names in the shortest usual form, keeping the order in which prefixes first occur.
#[must_use]
pub fn compress<S: AsRef<str>>(names: &[S]) -> String {
    let refs: Vec<&str> = names.iter().map(AsRef::as_ref).collect();
    compress_inner(&refs)
}

#[inline(never)]
fn compress_inner(names: &[&str]) -> String {
    struct Group<'a> {
        prefix: &'a str,
        width: usize,
        numbers: Vec<u64>,
    }
    let mut groups: Vec<Result<Group<'_>, &str>> = Vec::new();
    for &name in names {
        let Some((prefix, n, digits)) = number(name) else {
            groups.push(Err(name));
            continue;
        };
        // Zero-padded numbers only share a range with numbers of the same width.
        let padded = digits > 1 && name[prefix.len()..].starts_with('0');
        let same = groups
            .iter_mut()
            .flatten()
            .find(|g| g.prefix == prefix && (g.width == digits || (g.width == 1 && !padded)));
        match same {
            Some(g) => g.numbers.push(n),
            None => groups.push(Ok(Group {
                prefix,
                width: if padded { digits } else { 1 },
                numbers: vec![n],
            })),
        }
    }
    let mut out = String::new();
    for group in groups {
        if !out.is_empty() {
            out.push(',');
        }
        let mut g = match group {
            Ok(g) => g,
            Err(name) => {
                out.push_str(name);
                continue;
            }
        };
        out.push_str(g.prefix);
        g.numbers.sort_unstable();
        g.numbers.dedup();
        let w = g.width;
        if let [only] = g.numbers[..] {
            let _ = write!(out, "{only:0w$}");
            continue;
        }
        out.push('[');
        let mut i = 0;
        while i < g.numbers.len() {
            let first = g.numbers[i];
            while i + 1 < g.numbers.len() && g.numbers[i + 1] == g.numbers[i] + 1 {
                i += 1;
            }
            let last = g.numbers[i];
            if !out.ends_with('[') {
                out.push(',');
            }
            let _ = write!(out, "{first:0w$}");
            if last > first {
                let _ = write!(out, "-{last:0w$}");
            }
            i += 1;
        }
        out.push(']');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn expands_ranges_padding_and_products() {
        let all = |s| expand(s).unwrap().join(" ");
        assert_eq!(all("n[1-3,07],login"), "n1 n2 n3 n07 login");
        assert_eq!(all("n[08-11]"), "n08 n09 n10 n11");
        assert_eq!(all("r[1-2]n[1-2]"), "r1n1 r1n2 r2n1 r2n2");
        assert_eq!(all(""), "");
        assert_eq!(all("r[1-2]n[1,3]-ib"), "r1n1-ib r1n3-ib r2n1-ib r2n3-ib");
        for bad in [
            "n[1-",
            "n[a-b]",
            "n[3-1]",
            "n]1",
            "a]n[1]",
            "n[]",
            "n[0-99999999]",
            "n[0-9999][0-9999]",
        ] {
            assert_eq!(expand(bad), None, "{bad}");
        }
    }

    #[test]
    fn selectors_bound_products_and_preserve_literal_job_names() {
        let read = |s| patterns(s, 5, true);
        assert_eq!(
            read("model[test]-[01,03],r[1,2]*,x").unwrap(),
            ["model[test]-01", "model[test]-03", "r1*", "r2*", "x"]
        );
        assert!(patterns("model[test]", 5, false).is_none());
        for bad in [
            "",
            ",",
            "r1,",
            "r1,,r2",
            "r[2-1]",
            "r[1,]",
            "r1,r[0-4]",
            "r[1-2]n[1-3]",
            "r[0-18446744073709551615]",
            "n[a[b]]",
            "n[1-3",
        ] {
            assert!(read(bad).is_none(), "{bad}");
        }
        assert!(patterns(&format!("{}[0-9999]", "x".repeat(9000)), 10_000, false).is_none());
    }

    #[test]
    fn many_groups_take_no_more_stack_than_one() {
        let long = "[1]".repeat(100_000);
        assert_eq!(expand(&long).unwrap(), ["1".repeat(100_000)]);
    }

    #[test]
    fn compresses_like_slurm() {
        assert_eq!(compress(&["n1", "n2", "n3", "n5"]), "n[1-3,5]");
        assert_eq!(compress(&["n08", "n09", "n10"]), "n[08-10]");
        assert_eq!(compress(&["Atlas"]), "Atlas");
        assert_eq!(compress(&["n9", "n10", "login"]), "n[9-10],login");
        assert_eq!(compress::<&str>(&[]), "");
    }

    proptest! {
        #[test]
        fn expanding_undoes_compressing(
            mut names in proptest::collection::vec("(n|gpu|r1c)(0?[0-9]{1,3})?", 0..30)
        ) {
            names.sort();
            names.dedup();
            let mut back = expand(&compress(&names)).unwrap();
            back.sort();
            prop_assert_eq!(back, names);
        }
    }
}
