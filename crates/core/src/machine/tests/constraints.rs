//! Constraints that say something about the nodes of a job together: counts, `[a|b]`, and
//! what `--prefer` takes first.

use super::*;
use crate::spec::Constraint;

#[test]
fn processor_floors_hold_on_every_node_and_do_not_multiply_the_task_count() {
    for one in [true, false] {
        let mut w = World::with(config(2));
        let mut spec = batch(1);
        spec.res.one_thread_per_core = one;
        spec.res.min_nodes = 2;
        spec.res.max_nodes = Some(2);
        spec.res.ntasks = Some(2);
        spec.res.set_extras(|e| e.min_cpus = 15);
        let id = w.submit(spec.clone());
        let grant = w.job(id).alloc.as_ref().unwrap();
        assert_eq!(grant.nodes.len(), 2);
        for a in &grant.nodes {
            assert_eq!(a.tasks, 1);
            assert_eq!(a.cores.len(), if one { 15 } else { 8 });
        }
        w.restart();
        let blocked = w.submit(batch(17));
        assert_eq!(w.state(blocked).0, JobState::Pending);
        spec.res
            .set_extras(|e| e.min_cpus = if one { 17 } else { 33 });
        assert!(matches!(
            w.ask(USER, Request::Submit(Box::new(spec))),
            Reply::Refused(_)
        ));
    }
}

#[test]
fn multiple_domain_limits_intersect_and_cannot_bypass_a_required_node() {
    let mut cfg = config(6);
    for (i, node) in cfg.nodes.iter_mut().enumerate() {
        let leaf = [1, 2, 2, 2, 3, 3][i];
        node.features = vec![
            format!("domain.rack.{}", i / 3),
            format!("domain.leaf.{leaf}"),
            "compute".into(),
        ];
    }
    let mut w = World::with(cfg);
    let request = |args: &str| {
        let mut spec = wide(Constraint::Has("compute".into()), (2, Some(2)));
        spec.res
            .set_extras(|e| e.domains = crate::domains::parse(args).unwrap());
        spec
    };
    let bounded = request("rack:1,leaf:1");
    let left = w.submit(bounded.clone());
    assert_eq!(w.nodes_of(left), [1, 2]);
    let right = w.submit(bounded.clone());
    assert_eq!(w.nodes_of(right), [4, 5]);
    let pending = w.submit(bounded.clone());
    assert_eq!(w.state(pending).0, JobState::Pending);
    let mut bad = bounded;
    bad.res.nodelist = vec!["n0".into(), "n3".into()];
    assert!(matches!(
        w.ask(USER, Request::Submit(Box::new(bad))),
        Reply::Refused(_)
    ));
    w.report(1, left, NodeEnd::Ended, 0, 0);
    w.report(2, left, NodeEnd::Ended, 0, 0);
    assert_eq!(w.nodes_of(pending), [1, 2]);
}

#[test]
fn untagged_or_ambiguously_tagged_nodes_do_not_satisfy_a_domain() {
    let mut cfg = config(3);
    cfg.nodes[1].features = vec!["domain.nvlink.a".into(), "domain.nvlink.b".into()];
    cfg.nodes[2].features = vec!["domain.nvlink.a".into()];
    let mut w = World::with(cfg);
    let mut spec = batch(1);
    spec.res
        .set_extras(|e| e.domains = crate::domains::parse("nvlink:1").unwrap());
    let id = w.submit(spec);
    assert_eq!(w.nodes_of(id), [2]);
    assert_eq!(crate::domains::parse("leaf:2,leaf:1"), None);
    assert_eq!(crate::domains::parse("rack:0"), None);
}

/// Four nodes: `n0` has a, `n1` has b, `n2` has both and `n3` has neither.
fn world() -> World {
    let mut cfg = config(4);
    let features: [&[&str]; 4] = [&["a"], &["b"], &["a", "b"], &[]];
    for (node, has) in cfg.nodes.iter_mut().zip(features) {
        node.features = has.iter().map(|f| (*f).into()).collect();
    }
    World::with(cfg)
}

fn has(name: &str) -> Constraint {
    Constraint::Has(name.into())
}

fn count(name: &str, n: u32) -> Constraint {
    Constraint::Count(Box::new(has(name)), n)
}

/// A job on so many nodes at least, all of whose CPUs it takes.
fn wide(constraint: Constraint, nodes: (u32, Option<u32>)) -> JobSpec {
    let mut spec = batch(32);
    spec.res.ntasks = None;
    spec.res.cpus_per_task = None;
    spec.res.exclusive = true;
    (spec.res.min_nodes, spec.res.max_nodes) = nodes;
    spec.res.constraint = Some(constraint);
    spec
}

fn a_and_b(a: u32, b: u32) -> Constraint {
    Constraint::All(vec![count("a", a), count("b", b)])
}

fn either() -> Constraint {
    Constraint::OneOf(vec![has("a"), has("b")])
}

impl World {
    fn nodes_of(&self, id: JobId) -> Vec<u32> {
        let alloc = self.job(id).alloc.as_ref().expect("it has a place");
        alloc.nodes.iter().map(|n| n.node.0).collect()
    }

    /// Every node of a job reports that it is over.
    fn leave(&mut self, id: JobId) {
        for node in self.nodes_of(id) {
            self.report(node, id, NodeEnd::Ended, 0, 0);
        }
    }
}

const RUNNING: (JobState, Reason) = (JobState::Running, Reason::None);

#[test]
fn each_counted_node_counts_once() {
    let mut w = world();
    let job = w.submit(wide(a_and_b(1, 1), (0, None)));
    assert_eq!(w.state(job), RUNNING);
    assert_eq!(w.nodes_of(job), [0, 1]);
    let mut w = world();
    let job = w.submit(wide(a_and_b(2, 1), (0, None)));
    assert_eq!(w.nodes_of(job), [0, 1, 2]);
}

#[test]
fn several_counts_keep_other_nodes_out_and_one_does_not() {
    let mut w = world();
    let refused = w.refuse(wide(a_and_b(1, 1), (4, Some(4))));
    assert_eq!(refused, ErrorCode::NodeConfig);
    let job = w.submit(wide(count("a", 2), (4, Some(4))));
    assert_eq!((w.state(job), w.nodes_of(job)), (RUNNING, vec![0, 1, 2, 3]));
    for (spec, code) in [
        (wide(a_and_b(2, 2), (0, None)), ErrorCode::NodeConfig),
        (wide(a_and_b(1, 1), (1, Some(1))), ErrorCode::NodeConfig),
        (wide(count("a", 3), (0, None)), ErrorCode::NodeConfig),
        (wide(count("c", 1), (0, None)), ErrorCode::Feature),
    ] {
        assert_eq!(world().refuse(spec), code);
    }
}

#[test]
fn a_counted_job_waits_for_the_nodes_it_counts() {
    let mut w = world();
    let on = |node: &str| {
        let mut spec = batch(32);
        spec.res.nodelist = vec![node.into()];
        spec
    };
    let first = w.submit(on("n2"));
    // Two nodes with a are wanted, and only n0 is free.
    let waits = w.submit(wide(count("a", 2), (0, None)));
    assert_eq!(w.state(waits), (JobState::Pending, Reason::Resources));
    // Nodes without a are free for those behind it.
    let other = w.submit(on("n3"));
    assert_eq!(w.state(other), RUNNING);
    w.leave(first);
    assert_eq!((w.state(waits), w.nodes_of(waits)), (RUNNING, vec![0, 2]));
}

#[test]
fn a_matching_or_takes_nodes_of_one_side() {
    let mut w = world();
    let both = w.submit(wide(either(), (2, Some(2))));
    // The first side that fits: n0 and n2 have a.
    assert_eq!((w.state(both), w.nodes_of(both)), (RUNNING, vec![0, 2]));
    let mut w = world();
    let mut taken = batch(32);
    taken.res.nodelist = vec!["n0".into()];
    let taken = w.submit(taken);
    let both = w.submit(wide(either(), (2, Some(2))));
    assert_eq!((w.state(both), w.nodes_of(both)), (RUNNING, vec![1, 2]));
    let next = w.submit(wide(either(), (2, Some(2))));
    assert_eq!(w.state(next), (JobState::Pending, Reason::Resources));
    w.leave(both);
    assert_eq!(w.state(next), RUNNING);
    w.leave(next);
    w.leave(taken);
    // There is no third node on either side.
    let refused = w.refuse(wide(either(), (3, Some(3))));
    assert_eq!(refused, ErrorCode::NodeConfig);
}

#[test]
fn what_is_preferred_is_taken_if_it_is_free() {
    let preferring = |features: Constraint| {
        let mut spec = batch(32);
        spec.res.set_extras(|extras| extras.prefer = Some(features));
        spec
    };
    let mut w = world();
    let first = w.submit(preferring(has("b")));
    assert_eq!(w.nodes_of(first), [1]);
    let second = w.submit(preferring(has("b")));
    assert_eq!(w.nodes_of(second), [2]);
    let third = w.submit(preferring(has("b")));
    assert_eq!((w.state(third), w.nodes_of(third)), (RUNNING, vec![0]));
    // In place of the constraint, not besides it.
    let mut w = world();
    let mut spec = preferring(has("a"));
    spec.res.constraint = Some(has("b"));
    let job = w.submit(spec);
    assert_eq!(w.nodes_of(job), [0]);
    let unknown = w.refuse(preferring(has("c")));
    assert_eq!(unknown, ErrorCode::PreferFeature);
    // What can never be had is no reason to refuse.
    let mut spec = preferring(Constraint::All(vec![has("a"), has("b")]));
    (spec.res.min_nodes, spec.res.max_nodes) = (2, Some(2));
    spec.res.ntasks = Some(2);
    let job = w.submit(spec);
    assert_eq!(w.state(job), RUNNING);
}
