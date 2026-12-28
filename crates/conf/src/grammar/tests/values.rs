//! Sizes, signals, arrays, job selections, dependencies, resources, constraints and node counts.

use super::*;

#[test]
fn named_units_keep_the_bare_unit_of_each_flag() {
    assert_eq!(seconds("2h30m"), Some(9000));
    assert_eq!(seconds("2"), Some(2));
    assert_eq!(seconds("1.1s"), Some(2));
    assert_eq!(seconds("1m1h"), None);
    assert_eq!(seconds("18446744073709551615h"), None);
    assert_eq!(
        warn_signal("USR1@2m30s").unwrap().before,
        purr_core::time::Span::from_secs(150)
    );
    assert!(warn_signal("USR1@19h").is_err());
    assert_eq!(bytes("1.5TiB"), Some(3 << 39));
    assert_eq!(bytes("1.5KiB"), Some(1536));
    assert_eq!(bytes("512"), Some(512));
    assert_eq!(bytes("18446744073709551615.0B"), Some(u64::MAX));
    assert_eq!(bytes("18446744073709551615.000001B"), None);
    assert_eq!(bytes("18446744073709551615KiB"), None);
    assert_eq!(memory_mb("1B"), Ok(1));
    assert_eq!(memory_mb("1.5TiB"), Ok(3 << 19));
    assert_eq!(memory_mb("512"), Ok(512));
}

#[test]
fn memory_sizes() {
    let good = [
        ("16G", 16_384),
        ("16g", 16_384),
        ("16GB", 16_384),
        ("2048M", 2048),
        ("1024", 1024),
        ("1500K", 2),
        ("1K", 1),
        ("1T", 1 << 20),
        ("1.5T", 3 << 19),
        ("1.5G", 1536),
        (".5G", 512),
        ("16GiB", 16_384),
        ("0.0001G", 1),
        ("0", 0),
    ];
    for (s, mb) in good {
        assert_eq!(memory_mb(s), Ok(mb), "{s}");
    }
    for s in [
        "",
        "G",
        "-1",
        "1.G",
        ".G",
        "1.5.5G",
        "16X",
        "16 G",
        "16GBB",
        "18446744073709551615T",
    ] {
        assert!(memory_mb(s).is_err(), "{s}");
    }
}

#[test]
fn signals() {
    for (s, n) in [
        ("9", 9),
        ("KILL", 9),
        ("sigterm", 15),
        ("usr1", 10),
        ("64", 64),
    ] {
        assert_eq!(signal(s), Ok(n), "{s}");
    }
    for n in 1..=31 {
        let name = signal_name(n).unwrap();
        assert_eq!(signal(name), Ok(n));
        assert_eq!(signal(&format!("sig{}", name.to_lowercase())), Ok(n));
    }
    assert_eq!(signal_name(9), Some("KILL"));
    assert_eq!(signal_name(0), None);
    assert_eq!(signal_name(32), None);
    assert_eq!(signal_name(-1), None);
    for s in ["", "0", "65", "SIG", "SIGFOO", "-9", "9.0"] {
        assert!(signal(s).is_err(), "{s}");
    }
}

#[test]
fn warning_signals() {
    let warn = |signal, secs, batch_only| WarnSignal {
        signal,
        before: Span::from_secs(secs),
        batch_only,
    };
    assert_eq!(warn_signal("USR1@300"), Ok(warn(10, 300, false)));
    assert_eq!(warn_signal("B:USR1@60"), Ok(warn(10, 60, true)));
    assert_eq!(warn_signal("10"), Ok(warn(10, 60, false)));
    assert_eq!(warn_signal("R:TERM"), Ok(warn(15, 60, false)));
    assert_eq!(warn_signal("RB:9@0"), Ok(warn(9, 0, true)));
    for s in ["X:USR1", "USR1@", "USR1@70000", "@5", "B:", "", "USR1@1:00"] {
        assert!(warn_signal(s).is_err(), "{s}");
    }
}

#[test]
fn arrays() {
    let range = |first, last, step| TaskRange { first, last, step };
    let spec = |ranges, max_running| ArraySpec {
        ranges,
        max_running,
    };
    assert_eq!(
        array("0-15:4,20%3"),
        Ok(spec(vec![range(0, 15, 4), range(20, 20, 1)], Some(3)))
    );
    assert_eq!(array("5"), Ok(spec(vec![range(5, 5, 1)], None)));
    assert_eq!(array("1-3%0"), Ok(spec(vec![range(1, 3, 1)], None)));
    for s in [
        "", "1-", "3-1", "1:0", "a", "1,,2", "1-2%", "%3", "-1", "1-2%3%4",
    ] {
        assert!(array(s).is_err(), "{s}");
    }
}

#[test]
fn brackets_keep_one_array_selection_together() {
    assert_eq!(
        job_items("1_[0-6:2,9%2].batch, 2,3_[7,15].4").unwrap(),
        ["1_[0-6:2,9%2].batch", "2", "3_[7,15].4"]
    );
    for bad in [
        "", "1,", "1,,2", ",1", "1_[2,3", "1_2],3", "1_[[2]]", "1, ,2",
    ] {
        assert!(job_items(bad).is_err(), "{bad}");
    }
}

#[test]
fn job_selections() {
    let show = |s: &str| job_sel(s).unwrap().to_string();
    assert_eq!(show("123"), "123");
    assert_eq!(show("123_4"), "123_4");
    assert_eq!(show("123_*"), "123");
    assert_eq!(show("123_[1-3,7:2]"), "123_[1-3,7:2]");
    assert_eq!(
        show("123_[1-9:2%2]"),
        "123_[1-9:2]",
        "squeue shows the throttle"
    );
    let sel = job_sel("5_[0-8:4]").unwrap();
    let held: Vec<u32> = (0..12).filter(|i| sel.includes(Some(*i))).collect();
    assert_eq!(held, [0, 4, 8]);
    let wrong = [
        "",
        "0",
        "abc",
        "123.0",
        "123_",
        "123_[",
        "123_[]",
        "123_4-5",
        "123_[3-1]",
        "123+0",
        "-1",
        "123_[1%x]",
    ];
    for s in wrong {
        assert!(job_sel(s).is_err(), "{s}");
    }
}

#[test]
fn dependencies() {
    use DepTerm::{After, AfterAny, AfterCorr, AfterIf, AfterNotOk, AfterOk, Singleton};
    let id = |n| DepJob::from(JobId(n));
    let dep = |all, terms: &[DepTerm]| {
        Ok(Some(Dependency {
            all,
            terms: terms.to_vec(),
        }))
    };
    assert_eq!(
        dependency("afterok:1:2,afterany:3"),
        dep(true, &[AfterOk(id(1)), AfterOk(id(2)), AfterAny(id(3))])
    );
    assert_eq!(
        dependency("afterok:1?AfterNotOk:2"),
        dep(false, &[AfterOk(id(1)), AfterNotOk(id(2))])
    );
    assert_eq!(
        dependency("after:5+10:6"),
        dep(
            true,
            &[After(id(5), Span::from_mins(10)), After(id(6), Span(0))]
        )
    );
    assert_eq!(dependency("singleton"), dep(true, &[Singleton]));
    assert_eq!(
        dependency("123,124"),
        dep(true, &[AfterAny(id(123)), AfterAny(id(124))])
    );
    assert_eq!(
        dependency("aftercorr:100_*"),
        dep(true, &[AfterCorr(id(100))])
    );
    let fourth = DepJob {
        job: JobId(100),
        task: Some(4),
    };
    assert_eq!(dependency("afterok:100_4"), dep(true, &[AfterOk(fourth)]));
    let condition = |text| Condition::parse(text).expect("a condition");
    assert_eq!(
        dependency("afterif:100_4:val.loss.lt.0.5:stage.eq.done,afterok:2"),
        dep(
            true,
            &[
                AfterIf(
                    fourth,
                    vec![condition("val.loss.lt.0.5"), condition("stage.eq.done")]
                ),
                AfterOk(id(2))
            ]
        )
    );
    assert_eq!(dependency(""), Ok(None));
    assert_eq!(dependency("0"), Ok(None));
    let wrong = [
        "afterok",
        "afterok:",
        "afterok:x",
        "afterok:1,afterany:2?afterok:3",
        "expand:1",
        "foo:1",
        "afterok:1+5",
        "afterok:1_",
        "afterok:1_x",
        "afterok:1_2_3",
        "afterok:_2",
        "afterok:0",
        "after:1+",
        "afterok:1,",
        "afterif:1",
        "afterif:1:loss",
        "afterif:1:2",
        "afterif:x:loss.lt.1",
    ];
    for s in wrong {
        assert!(dependency(s).is_err(), "{s}");
    }
}

#[test]
fn dependency_ranges_are_individual_tasks() {
    for (compact, expanded) in [
        ("afterok:12_[1-3]", "afterok:12_1:12_2:12_3"),
        ("12_[0,3-7:2,5],14", "afterany:12_0:12_3:12_5:12_7:14"),
        ("after:7_[1,4]+5:9", "after:7_1+5:7_4+5:9"),
        ("after:7_[1,4]+.5h20s:9+0s", "after:7_1+31:7_4+31:9"),
        (
            "afterany:8_[0,2]?afternotok:9_[3-4]",
            "afterany:8_0:8_2?afternotok:9_3:9_4",
        ),
        ("aftercorr:1_[1,2],singleton", "aftercorr:1_1:1_2,singleton"),
        (
            "afterif:2_[0-2:2]:loss.lt.2:run.eq.ok",
            "afterif:2_0:loss.lt.2:run.eq.ok,afterif:2_2:loss.lt.2:run.eq.ok",
        ),
        (
            "afterok:3_[4294967294-4294967295]",
            "afterok:3_4294967294:3_4294967295",
        ),
    ] {
        let expected = dependency(expanded).unwrap();
        assert_eq!(dependency(compact), Ok(expected), "{compact}");
    }
}

#[test]
fn dependency_ranges_are_checked_before_expansion() {
    let literal = dependency("afterif:12_1:stage.eq.tag_[,afterok:13")
        .unwrap()
        .unwrap();
    assert_eq!(
        literal.terms.len(),
        2,
        "an outcome cannot hide a following dependency"
    );
    for text in [
        "afterok:12_[]",
        "afterok:12_[3-1]",
        "afterok:12_[1-4:0]",
        "afterok:12_[1-4",
        "afterok:12_[1,,3]",
        "afterok:12_[[1]]",
        "afterok:12_[1-2]x",
        "afterok:12_[1-2]+1",
        "afterok:12_[1,2],3?4",
        "afterok:12_[4294967296]",
        "afterok:0_[1]",
        "afterif:12_[1,3]",
    ] {
        assert!(dependency(text).is_err(), "{text}");
    }
    for text in [
        "afterok:1_[0-4294967295]",
        "afterok:1_[1,0-4294967295]",
        "afterok:1_[0-5000]:2_[0-4999]",
        "afterok:1_[0-5000],afterany:2_[0-4999]",
        "after:1_[0-9999],singleton",
    ] {
        let why = dependency(text).unwrap_err().to_string();
        assert!(why.contains("10000"), "{text}: {why}");
    }
    let exact = dependency("after:1_[0-9999]").unwrap().unwrap();
    assert_eq!(exact.terms.len(), Dependency::MAX_TERMS);
    let text = format!("afterif:1_[0-9999]:stage.eq.{}", "x".repeat(256));
    let why = dependency(&text).unwrap_err().to_string();
    assert!(why.contains("SLURM_JOB_DEPENDENCY"), "{why}");
    let text = format!("afterif:1_[1-2]{}", ":a.eq.b".repeat(33));
    assert!(dependency(&text).unwrap_err().to_string().contains("32"));
}

fn shown(list: &[GresReq]) -> String {
    let show = |g: &GresReq| match &g.model {
        Some(m) => format!("{}:{m}:{}", g.kind, g.count),
        None => format!("{}:{}", g.kind, g.count),
    };
    list.iter().map(show).collect::<Vec<_>>().join(" ")
}

#[test]
fn generic_resources() {
    let good = [
        ("gpu", "gpu:1"),
        ("gpu:2", "gpu:2"),
        ("gpu:a100", "gpu:a100:1"),
        ("gpu:a100:4", "gpu:a100:4"),
        ("shard:24", "shard:24"),
        ("gres/gpu=1", "gpu:1"),
        ("gres/gpu:a100=2", "gpu:a100:2"),
        ("gres:gpu:1", "gpu:1"),
        ("gres/shard:8", "shard:8"),
        ("gpu:1,shard:2", "gpu:1 shard:2"),
        ("bandwidth:1K", "bandwidth:1024"),
        ("gpu:1,gpu:1", "gpu:2"),
        ("gpu:3090:2", "gpu:3090:2"),
        ("gpu:1g.10gb:1", "gpu:1g.10gb:1"),
        ("none", ""),
        ("gpu:0", ""),
    ];
    for (s, want) in good {
        assert_eq!(shown(&gres(s, Per::Node).unwrap()), want, "{s}");
    }
    assert_eq!(gres("gpu", Per::Task).unwrap()[0].per, Per::Task);
    let wrong = [
        "",
        ":1",
        "gpu:",
        "gpu:a:b",
        "gpu:1:2:3",
        "gpu=",
        "gp u:1",
        "gpu:a100:-1",
        "gpu,,gpu",
    ];
    for s in wrong {
        assert!(gres(s, Per::Node).is_err(), "{s}");
    }

    assert_eq!(shown(&gpus("2", Per::Job).unwrap()), "gpu:2");
    assert_eq!(shown(&gpus("a100:4", Per::Job).unwrap()), "gpu:a100:4");
    assert_eq!(
        shown(&gpus("a100:1,v100:2", Per::Job).unwrap()),
        "gpu:a100:1 gpu:v100:2"
    );
    for s in ["", "a100", ":4", "a100:", "x", "1:a100"] {
        assert!(gpus(s, Per::Job).is_err(), "{s}");
    }
}

#[test]
fn constraints() {
    let text = |s: &str| constraint(s).unwrap().to_string();
    assert_eq!(text("intel"), "intel");
    assert_eq!(text("a&b&c"), "a&b&c");
    assert_eq!(text("a,b"), "a&b");
    assert_eq!(text("a|b|c"), "a|b|c");
    assert_eq!(text("(a|b)&c"), "(a|b)&c");
    // Strictly left to right, as the manual says.
    assert_eq!(text("a|b&c"), "(a|b)&c");
    assert_eq!(text("a&b|c"), "(a&b)|c");
    assert_eq!(text(" a & ( b | c ) "), "a&(b|c)");
    let deep = format!("{}a{}", "(".repeat(40), ")".repeat(40));
    let long = "a&".repeat(600) + "a";
    for s in [
        "", "a&", "&a", "a b", "(a", "a)", "!a", "a||b", &deep, &long,
    ] {
        assert!(constraint(s).is_err(), "{s}");
    }
}

#[test]
fn counts_and_matching_or_in_constraints() {
    // What Slurm 25.11 takes, and how it is written here.
    let good = [
        ("a*2", "a*2"),
        ("(a)*2", "a*2"),
        ("[a*2]", "a*2"),
        ("[a*2&b*4]", "[a*2&b*4]"),
        ("[a*2,b*4]", "[a*2&b*4]"),
        ("[(a|b)*2]", "[(a|b)*2]"),
        ("[(a&b)*1&b*1]", "[(a&b)*1&b*1]"),
        ("[a|b|c]", "[a|b|c]"),
        ("a&[b|c]", "a&[b|c]"),
        ("[a|b]&c", "[a|b]&c"),
        ("(a|b)&[c|d]", "(a|b)&[c|d]"),
        ("[a*1]&b", "[a*1]&b"),
        ("c&[a*1&b*1]", "c&[a*1&b*1]"),
        ("[a*1&b*1]&c", "[a*1&b*1]&c"),
    ];
    for (s, want) in good {
        let read = constraint(s).unwrap_or_else(|e| panic!("{s}: {}", e.0));
        assert_eq!(read.to_string(), want, "{s}");
        assert_eq!(constraint(&read.to_string()), Ok(read), "{s}");
    }
    for s in [
        "a*1&b",
        "a*1&b*1",
        "(a|b)*2",
        "(a&b)*2",
        "a*0",
        "a*x",
        "a*1|b*1",
        "[a*1|b*1]",
        "[a&b]",
        "[a*0&b*1]",
        "[a|b][a|b]",
        "[a|b]&[c|d]",
        "[[a|b]*2]",
        "([a|b])",
        "[a|b&c]",
        "a|[b|c]",
        "[b|c]|a",
        "[a|b",
        "a]",
        "[]",
        "[a|]",
        "a*1*2",
    ] {
        assert!(constraint(s).is_err(), "{s}: {:?}", constraint(s));
    }
    let has = |features: &[&str], s: &str| {
        let features: Vec<String> = features.iter().map(|f| (*f).to_owned()).collect();
        constraint(s).unwrap().matches(&features)
    };
    // One count leaves other nodes free, several do not.
    assert!(has(&["c"], "a*2"));
    assert!(!has(&["c"], "[a*1&b*1]"));
    assert!(has(&["b"], "[a*1&b*1]"));
    assert!(has(&["a", "c"], "c&[a*1&b*1]"));
    assert!(!has(&["a"], "c&[a*1&b*1]"));
    assert!(has(&["b"], "[a|b]"));
    assert!(!has(&["c"], "[a|b]"));
}

#[test]
fn node_counts() {
    assert_eq!(node_count("2"), Ok((2, Some(2))));
    assert_eq!(node_count("2-4"), Ok((2, Some(4))));
    assert_eq!(node_count("1k"), Ok((1024, Some(1024))));
    for s in ["0", "0-2", "4-2", "", "a", "1,2", "1-15:4", "-1", "2-"] {
        assert!(node_count(s).is_err(), "{s}");
    }
}
