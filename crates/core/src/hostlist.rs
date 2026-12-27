//! Compact lists of host names: `node[1-3,07-09],login`.

use std::fmt::Write;

/// Most names one expression may expand to.
const MAX_NAMES: usize = 1 << 20;

/// Splits at commas that are outside brackets.
pub fn split(list: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut depth, mut from) = (0_u32, 0);
    for (i, c) in list.char_indices() {
        match c {
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                out.push(&list[from..i]);
                from = i + 1;
            }
            _ => {}
        }
    }
    out.push(&list[from..]);
    out.retain(|s| !s.trim().is_empty());
    out.iter().map(|s| s.trim()).collect()
}

/// Expands a list. `None` if it is malformed or absurdly long.
pub fn expand(list: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for item in split(list) {
        expand_one(item, &mut out)?;
        if out.len() > MAX_NAMES {
            return None;
        }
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
fn expand_one(item: &str, out: &mut Vec<String>) -> Option<()> {
    let mut names = vec![String::new()];
    let mut rest = item;
    while let Some((head, tail)) = rest.split_once('[') {
        let (body, tail) = tail.split_once(']')?;
        let ranges = body.split(',').map(range).collect::<Option<Vec<_>>>()?;
        let count: u64 = ranges.iter().map(|(from, to, _)| to - from + 1).sum();
        if head.contains(']') || count.saturating_mul(names.len() as u64) > MAX_NAMES as u64 {
            return None;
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
    out.extend(names.into_iter().map(|name| name + rest));
    Some(())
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
pub fn compress<S: AsRef<str>>(names: &[S]) -> String {
    struct Group<'a> {
        prefix: &'a str,
        width: usize,
        numbers: Vec<u64>,
    }
    let mut groups: Vec<Result<Group<'_>, &str>> = Vec::new();
    for name in names.iter().map(AsRef::as_ref) {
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
