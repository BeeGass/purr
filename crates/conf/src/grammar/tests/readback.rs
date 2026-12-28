//! Whatever is written reads back as it was, and no value brings a reader down.

use proptest::prelude::*;

use super::*;

fn formula(depth: u32) -> impl Strategy<Value = Constraint> {
    let leaf = "[abc]".prop_map(Constraint::Has);
    leaf.prop_recursive(depth, 16, 3, |inner| {
        prop_oneof![
            proptest::collection::vec(inner.clone(), 2..4).prop_map(Constraint::All),
            proptest::collection::vec(inner, 2..4).prop_map(Constraint::Any),
        ]
    })
}

/// Every set of the features a, b and c.
fn feature_sets() -> Vec<Vec<String>> {
    (0..8)
        .map(|m| {
            let has = |i: usize| m & (1 << i) != 0;
            ["a", "b", "c"]
                .iter()
                .enumerate()
                .filter(|(i, _)| has(*i))
                .map(|(_, f)| (*f).to_owned())
                .collect()
        })
        .collect()
}

fn options() -> impl Strategy<Value = String> {
    prop_oneof![
        any::<String>(),
        "[-0-9a-zA-Z:+/.,_%\\[\\]@ &|()*?=#!]{0,40}",
        "(now|today|uts|noon|[0-9]{1,6})([-+ T:/.]?(now|am|pm|[0-9]{1,4}|hour)){0,5}",
        "(afterok|singleton|gpu|gres/|[0-9]{1,3})([:=,?+_-]{1,2}(gpu|[0-9]{1,3}|\\*)?){0,6}",
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1024))]

    #[test]
    fn nothing_panics(s in options(), past: bool, secs in -4_000_000_000_i64..8_000_000_000) {
        let _ = duration(&s);
        let _ = instant(&s, Time::from_secs(secs), past);
        let _ = instant(&s, Time::FAR, past);
        let _ = memory_mb(&s);
        let _ = signal(&s);
        let _ = warn_signal(&s);
        let _ = array(&s);
        let _ = dependency(&s);
        let _ = gres(&s, Per::Node);
        let _ = gpus(&s, Per::Job);
        let _ = constraint(&s);
        let _ = node_count(&s);
        let _ = job_sel(&s);
    }

    #[test]
    fn round_the_combined_duration_once(h in 0_u64..1_000_000, m in 0_u64..1_000_000,
        s in 0_u64..1_000_000, bytes_part in 0_u64..1_000_000) {
        let text = format!("0.{h:06}h0.{m:06}m0.{s:06}s");
        let micros = h * 3600 + m * 60 + s;
        prop_assert_eq!(seconds(&text), Some(micros.div_ceil(1_000_000)));
        prop_assert_eq!(minute_count(&text), Some(micros.div_ceil(60_000_000)));
        let size = format!("0.{bytes_part:06}TiB");
        prop_assert_eq!(bytes(&size), Some((bytes_part << 40).div_ceil(1_000_000)));
        prop_assert_eq!(memory_mb(&size), Ok((bytes_part << 20).div_ceil(1_000_000)));
    }

    #[test]
    fn durations_read_back(m in 1_u64..10_000_000, secs in 0_u64..60) {
        let (d, h, min) = (m / 1440, m / 60 % 24, m % 60);
        let want = Span::from_mins(m as i64);
        prop_assert_eq!(duration(&format!("{m}")), Ok(want));
        prop_assert_eq!(duration(&format!("{d}-{h}:{min:02}")), Ok(want));
        prop_assert_eq!(duration(&format!("{}:{min:02}:00", m / 60)), Ok(want));
        // A part of a minute counts as a whole one.
        let longer = Span::from_mins(m as i64 + i64::from(secs > 0));
        prop_assert_eq!(duration(&format!("{m}:{secs:02}")), Ok(longer));
    }

    #[test]
    fn sizes_read_back(n in 0_u64..1 << 40) {
        prop_assert_eq!(memory_mb(&format!("{n}M")), Ok(n));
        prop_assert_eq!(memory_mb(&format!("{n}")), Ok(n));
        prop_assert_eq!(memory_mb(&format!("{n}G")), Ok(n * 1024));
        prop_assert_eq!(memory_mb(&format!("{n}K")), Ok(n.div_ceil(1024)));
    }

    #[test]
    fn a_written_instant_reads_back(secs in 0_i64..4_102_444_800, past: bool) {
        let t = localtime::local(secs);
        let s = format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
            t.year, t.month, t.day, t.hour, t.minute, t.second
        );
        let back = instant(&s, now(), past).unwrap();
        prop_assert_eq!(localtime::local(back.secs()), t);
    }

    #[test]
    fn arrays_read_back(
        ranges in proptest::collection::vec((0_u32..5000, 0_u32..50, 1_u32..5), 1..5),
        max in proptest::option::of(1_u32..100),
    ) {
        let spec = ArraySpec {
            ranges: ranges
                .iter()
                .map(|&(first, len, step)| TaskRange { first, last: first + len, step })
                .collect(),
            max_running: max,
        };
        let written: Vec<String> = spec
            .ranges
            .iter()
            .map(|r| format!("{}-{}:{}", r.first, r.last, r.step))
            .collect();
        let limit = max.map_or(String::new(), |m| format!("%{m}"));
        prop_assert_eq!(array(&format!("{}{limit}", written.join(","))), Ok(spec));
    }

    #[test]
    fn selections_read_back(
        job in 1_u32..1_000_000,
        ranges in proptest::option::of(
            proptest::collection::vec((0_u32..100, 0_u32..20, 1_u32..4), 1..4)
        ),
    ) {
        let sel = JobSel {
            job: JobId(job),
            tasks: ranges.map(|r| {
                r.iter()
                    .map(|&(first, len, step)| TaskRange { first, last: first + len, step })
                    .collect()
            }),
        };
        let back = job_sel(&sel.to_string()).unwrap();
        prop_assert_eq!(back.job, sel.job);
        prop_assert_eq!(back.tasks.is_none(), sel.tasks.is_none());
        for task in 0..130 {
            prop_assert_eq!(back.includes(Some(task)), sel.includes(Some(task)), "task {}", task);
        }
    }

    #[test]
    fn dependencies_read_back(
        terms in proptest::collection::vec(
            (0_usize..5, (1_u32..999, proptest::option::of(0_u32..99)), 0_u32..5),
            1..5,
        ),
        any: bool,
    ) {
        let kinds = ["after", "afterany", "afterok", "afternotok", "aftercorr"];
        let want: Vec<DepTerm> = terms
            .iter()
            .map(|&(k, (job, task), mins)| {
                let job = DepJob { job: JobId(job), task };
                match k {
                    0 => DepTerm::After(job, Span::from_mins(mins.into())),
                    1 => DepTerm::AfterAny(job),
                    2 => DepTerm::AfterOk(job),
                    3 => DepTerm::AfterNotOk(job),
                    _ => DepTerm::AfterCorr(job),
                }
            })
            .collect();
        let written: Vec<String> = terms
            .iter()
            .map(|&(k, (job, task), mins)| {
                let task = task.map(|t| format!("_{t}")).unwrap_or_default();
                match k {
                    0 => format!("after:{job}{task}+{mins}"),
                    _ => format!("{}:{job}{task}", kinds[k]),
                }
            })
            .collect();
        let sep = if any && terms.len() > 1 { "?" } else { "," };
        let got = dependency(&written.join(sep)).unwrap().unwrap();
        prop_assert_eq!(got.terms, want);
        prop_assert_eq!(got.all, sep == ",");
    }

    #[test]
    fn dependency_ranges_match_an_explicit_list(
        first in 0_u32..80, width in 0_u32..35, step in 1_u32..15, extra in 0_u32..120, any: bool,
    ) {
        let last = first + width;
        let separator = if any { "?" } else { "," };
        let compact = format!("afterok:3_[{first}-{last}:{step},{extra}]{separator}afterany:9");
        let tasks = (0..=120).filter(|&n| {
            n == extra || (first..=last).contains(&n) && (n - first).is_multiple_of(step)
        });
        let expanded = tasks.map(|n| format!("afterok:3_{n}"))
            .chain(["afterany:9".to_owned()])
            .collect::<Vec<_>>()
            .join(separator);
        prop_assert_eq!(dependency(&compact).unwrap(), dependency(&expanded).unwrap());
    }

    #[test]
    fn resources_read_back(
        list in proptest::collection::btree_map(
            ("[a-z]{1,4}", proptest::option::of("[a-z][a-z0-9]{0,3}")),
            1_u32..2000,
            1..4,
        )
    ) {
        let written: Vec<String> = list
            .iter()
            .map(|((kind, model), n)| match model {
                Some(m) => format!("{kind}:{m}:{n}"),
                None => format!("{kind}:{n}"),
            })
            .collect();
        prop_assume!(!list.keys().any(|(kind, _)| kind == "none"));
        let got = gres(&written.join(","), Per::Node).unwrap();
        prop_assert_eq!(got.len(), list.len());
        for g in got {
            prop_assert_eq!(list.get(&(g.kind, g.model)), Some(&g.count));
        }
    }

    /// Any tree, written out and read back, accepts the same nodes.
    #[test]
    fn constraints_read_back(tree in formula(3)) {
        let back = constraint(&tree.to_string()).unwrap();
        for set in feature_sets() {
            prop_assert_eq!(back.matches(&set), tree.matches(&set), "{} {:?}", tree, set);
        }
    }

    /// Without parentheses the operators apply strictly from left to right.
    #[test]
    fn constraints_fold_left_to_right(
        first in "[abc]",
        rest in proptest::collection::vec(("[&|,]", "[abc]"), 0..8),
    ) {
        let mut text = first.clone();
        for (op, name) in &rest {
            text += op;
            text += name;
        }
        let tree = constraint(&text).unwrap();
        for set in feature_sets() {
            let has = |f: &String| set.contains(f);
            let model = rest.iter().fold(has(&first), |acc, (op, name)| {
                if op == "|" { acc || has(name) } else { acc && has(name) }
            });
            prop_assert_eq!(tree.matches(&set), model, "{} {:?}", &text, &set);
        }
    }
}
