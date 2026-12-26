//! Sizes, signals, arrays, job selections, dependencies, resources, constraints and node counts.

use super::*;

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
        ".5G",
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
    use DepTerm::{After, AfterAny, AfterCorr, AfterNotOk, AfterOk, Singleton};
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
    ];
    for s in wrong {
        assert!(dependency(s).is_err(), "{s}");
    }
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
        "", "a&", "&a", "a b", "(a", "a)", "a*4", "[a|b]", "!a", "a||b", &deep, &long,
    ] {
        assert!(constraint(s).is_err(), "{s}");
    }
    assert!(constraint("a*4").unwrap_err().0.contains("not supported"));
    assert!(constraint("[a|b]").unwrap_err().0.contains("not supported"));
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
