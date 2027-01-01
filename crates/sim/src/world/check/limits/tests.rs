//! Pending-job CPU bounds and the histories that exposed incomplete observations.

#[path = "../../../../../../proof/accounting_cases.rs"]
mod lean;

use super::*;
use purr_core::spec::Constraint;

#[test]
fn replay_counted_placement_and_guest_report_order() {
    for seed in [75_003_619, 70_047_331] {
        assert_eq!(crate::world::play(seed, None).failure, None, "seed {seed}");
    }
}

fn counted(counts: &[u32]) -> Option<Constraint> {
    let feature = |(i, &n): (usize, &u32)| {
        Constraint::Count(Box::new(Constraint::Has(format!("feature{i}"))), n)
    };
    (!counts.is_empty()).then(|| Constraint::All(counts.iter().enumerate().map(feature).collect()))
}

#[test]
fn only_the_larger_feasible_shape_can_explain_a_group_limit() {
    let mut res = Resources {
        min_nodes: 1,
        ntasks: Some(1),
        constraint: Some(Constraint::Not(Box::new(Constraint::Has("alpha".into())))),
        ..Resources::default()
    };
    let ordinary = at_most(&res).unwrap();
    assert_eq!((ordinary.all, ordinary.most), (2, 2));
    res.set_extras(|e| e.prefer = counted(&[1, 1]));
    let takes = at_most(&res).unwrap();
    assert_eq!((takes.all, takes.most), (4, 2));
    let exceeds = |bound, max| {
        let group = (bound == Bound::GrpTres).then_some(Whose::Assoc(5));
        over(Limit { bound, group, max }, takes, Span(0), |_| (0, 0))
    };
    assert!(exceeds(Bound::GrpTres, 3));
    assert!(!exceeds(Bound::GrpTres, 4));
    assert!(!exceeds(Bound::MaxTresPn, 2));
    res.max_nodes = Some(1);
    assert_eq!(at_most(&res).unwrap().all, 2);
    res.max_nodes = None;
    res.constraint = counted(&[2]);
    assert_eq!(at_most(&res).unwrap().all, 4);
    res.constraint = counted(&[1, 2]);
    assert_eq!(at_most(&res).unwrap().all, 6);
}

#[test]
fn accounting_contract_cpu_bounds() -> std::io::Result<()> {
    let shapes: &[&[u32]] = &[&[], &[1], &[2], &[1, 1], &[1, 2]];
    let mut cases = Vec::new();
    for ordinary in shapes {
        for preferred in shapes {
            for cap in [None, Some(1), Some(2), Some(3)] {
                for (min, tasks, cpus, named) in [
                    (1, None, None, 0),
                    (1, Some(1), Some(1), 0),
                    (1, Some(1), Some(2), 2),
                    (2, Some(3), Some(4), 1),
                    (3, Some(2), Some(1), 0),
                ] {
                    let mut res = Resources {
                        min_nodes: min,
                        max_nodes: cap,
                        ntasks: tasks,
                        cpus_per_task: cpus,
                        nodelist: (0..named).map(|i| format!("n{i}")).collect(),
                        constraint: counted(ordinary),
                        ..Resources::default()
                    };
                    res.set_extras(|e| e.prefer = counted(preferred));
                    for exclusive in [false, true] {
                        res.exclusive = exclusive;
                        let opt = |v: Option<u32>| v.map_or_else(|| "-".into(), |n| n.to_string());
                        let mut question = format!(
                            "cpu-bounds {min} {} {} {} {named} {}",
                            opt(cap),
                            opt(tasks),
                            opt(cpus),
                            u8::from(exclusive)
                        );
                        for counts in [ordinary, preferred] {
                            use std::fmt::Write;
                            write!(question, " {}", counts.len()).unwrap();
                            for n in *counts {
                                write!(question, " {n}").unwrap();
                            }
                        }
                        let result = at_most(&res);
                        assert_eq!(result.is_none(), exclusive);
                        let row =
                            result.map_or_else(|| "-".into(), |v| format!("{} {}", v.all, v.most));
                        cases.push((question, row));
                    }
                }
            }
        }
    }
    assert_eq!(cases.len(), 1_000);
    lean::compare(&cases)
}
