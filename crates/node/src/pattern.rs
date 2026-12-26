//! File name patterns such as `slurm-%j.out`, expanded where the file is.

/// What the letters of a pattern stand for.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Names<'a> {
    pub(crate) job: u32,
    /// `None` for the batch script.
    pub(crate) step: Option<u32>,
    /// Array job id and task index.
    pub(crate) array: Option<(u32, u32)>,
    pub(crate) node: &'a str,
    pub(crate) node_index: u32,
    pub(crate) task: u32,
    pub(crate) user: &'a str,
    pub(crate) name: &'a str,
    pub(crate) restart: u32,
}

/// What `%a` says outside an array.
const NOT_AN_ARRAY: u32 = 0xffff_fffe;
/// No longer path can be opened. The job chooses the pattern and much of what stands in it.
const LONGEST: usize = libc::PATH_MAX as usize;

/// The letters of a pattern with their widths, and where they are.
fn specifiers(pattern: &str) -> impl Iterator<Item = (usize, usize, usize, char)> + '_ {
    let mut chars = pattern.char_indices().peekable();
    std::iter::from_fn(move || {
        while let Some((start, c)) = chars.next() {
            if c != '%' {
                continue;
            }
            let mut width = 0_usize;
            while let Some(&(_, d)) = chars.peek()
                && let Some(digit) = d.to_digit(10)
            {
                width = (width * 10 + digit as usize).min(10);
                chars.next();
            }
            if let Some((at, letter)) = chars.next() {
                return Some((start, at + letter.len_utf8(), width, letter));
            }
        }
        None
    })
}

/// True if the files of different tasks can differ.
pub(crate) fn varies_by_task(pattern: &str) -> bool {
    !pattern.contains('\\') && specifiers(pattern).any(|(.., c)| c == 't')
}

/// True if the files of different nodes can differ.
pub(crate) fn varies_by_node(pattern: &str) -> bool {
    !pattern.contains('\\') && specifiers(pattern).any(|(.., c)| matches!(c, 't' | 'n' | 'N'))
}

/// Replaces the patterns. A backslash anywhere turns them all off, and backslashes are
/// removed. An unknown pattern stays as it is.
pub(crate) fn expand(pattern: &str, names: &Names<'_>) -> String {
    if pattern.contains('\\') {
        return pattern.replace('\\', "");
    }
    let short = names.node.split('.').next().unwrap_or(names.node);
    let mut out = String::new();
    let mut done = 0;
    for (start, end, width, letter) in specifiers(pattern) {
        let number = |n: u32| format!("{n:0width$}");
        let array_task = names.array.map_or(NOT_AN_ARRAY, |(_, task)| task);
        let value = match letter {
            '%' => "%".to_owned(),
            'A' => number(names.array.map_or(names.job, |(base, _)| base)),
            'a' => number(array_task),
            'b' => number(array_task % 10),
            'j' => number(names.job),
            'J' => match names.step {
                Some(step) => format!("{}.{step}", names.job),
                None => names.job.to_string(),
            },
            's' => names.step.map_or_else(|| "batch".to_owned(), number),
            'N' => short.to_owned(),
            'n' => number(names.node_index),
            't' => number(names.task),
            'u' => names.user.to_owned(),
            'x' => names.name.to_owned(),
            'r' => number(names.restart),
            _ => continue,
        };
        out.push_str(&pattern[done..start]);
        out.push_str(&value);
        done = end;
        if out.len() >= LONGEST {
            break;
        }
    }
    out.push_str(&pattern[done..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAMES: Names<'static> = Names {
        job: 123,
        step: Some(4),
        array: Some((120, 7)),
        node: "node3.cluster",
        node_index: 2,
        task: 11,
        user: "alice",
        name: "train",
        restart: 1,
    };

    #[test]
    fn every_pattern_is_replaced() {
        let got = expand("%A_%a|%b|%j|%J|%s|%N|%n|%t|%u|%x|%r|%%", &NAMES);
        assert_eq!(got, "120_7|7|123|123.4|4|node3|2|11|alice|train|1|%");
    }

    #[test]
    fn numbers_are_padded_and_text_is_not() {
        assert_eq!(
            expand("out-%4j-%5t%9x.%12n", &NAMES),
            "out-0123-00011train.0000000002"
        );
    }

    #[test]
    fn the_batch_script_is_not_a_numbered_step_and_not_an_array() {
        let plain = Names {
            step: None,
            array: None,
            ..NAMES
        };
        let got = expand("%A.%a.%J.%s", &plain);
        assert_eq!(got, "123.4294967294.123.batch");
    }

    #[test]
    fn a_long_name_does_not_multiply_without_end() {
        let name = "n".repeat(10_000);
        let names = Names {
            name: &name,
            ..NAMES
        };
        let pattern = "%x".repeat(10_000);
        let got = expand(&pattern, &names);
        assert!((LONGEST..100_000).contains(&got.len()), "{}", got.len());
    }

    #[test]
    fn unknown_patterns_and_backslashes() {
        assert_eq!(expand("%q-%j-%", &NAMES), "%q-123-%");
        assert_eq!(expand(r"a\%j", &NAMES), "a%j");
        assert!(!varies_by_task(r"\%t"));
        assert!(varies_by_task("x%3t") && varies_by_node("x%N") && !varies_by_node("x%j%%n"));
    }
}
