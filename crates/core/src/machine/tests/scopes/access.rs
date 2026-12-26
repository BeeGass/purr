//! Who gets where: names of scopes, confinement to one, and what partitions insist on.

use super::*;

#[test]
fn names_of_scopes_have_a_form() {
    let mut w = World::new();
    let long = "x".repeat(65);
    for path in [
        "",
        "/",
        "a/",
        "/a",
        "a//b",
        "a b",
        "a\nb",
        "ä",
        &long,
        "1/2/3/4/5/6/7/8/9",
    ] {
        let reply = w.try_open(path, Limits::default());
        assert_eq!(failed(&reply), Some(ErrorCode::Invalid), "{path:?}");
    }
    let odd = Limits {
        partitions: vec!["nowhere".into()],
        ..Limits::default()
    };
    assert_eq!(
        failed(&w.try_open("a", odd)),
        Some(ErrorCode::InvalidPartition)
    );
    // What only begins alike is something else.
    w.open("ab", Limits::default());
    w.open("a.b", Limits::default());
    w.open("a", Limits::default());
    let id = w.submit_to("ab", batch(1));
    assert_eq!(w.ask(USER, Request::EndScope("a".into())), OK);
    assert_eq!((w.over("ab"), w.over("a.b")), (None, None));
    assert_eq!(w.state(id).0, JobState::Running);
}

#[test]
fn whoever_is_confined_to_a_scope_reaches_nothing_else() {
    let mut cfg = config(1);
    cfg.params.operators = vec![USER];
    let mut w = World::with(cfg);
    w.open("a", Limits::default());
    w.open("ab", Limits::default());
    let (inside, beside, outside) = (
        w.submit_to("a", batch(1)),
        w.submit_to("ab", batch(1)),
        w.submit(batch(1)),
    );
    let foreign = w.submit_as(OTHER, batch(1));
    let open = Request::OpenScope {
        path: "a".into(),
        limits: Box::default(),
    };
    assert_eq!(w.ask(OTHER, open), OK);
    let namesake = w.submit_as(OTHER, within("a", batch(1)));
    let ask = |w: &mut World, request| w.ask_as(3, confined("a"), request);
    for id in [beside, outside, foreign, namesake] {
        assert_eq!(
            failed(&ask(&mut w, cancel(id))),
            Some(ErrorCode::AccessDenied)
        );
        let watch = ask(&mut w, Request::Watch(id));
        assert_eq!(failed(&watch), Some(ErrorCode::InvalidJobId));
    }
    // It has no more rights than any user, although this one is an operator.
    let drain = Request::UpdateNode {
        nodes: vec!["n0".into()],
        state: Some(NodeTarget::Drain),
        reason: Some("mine".into()),
    };
    assert_eq!(failed(&ask(&mut w, drain)), Some(ErrorCode::AccessDenied));
    let submit = |spec| Request::Submit(Box::new(spec));
    let reply = ask(&mut w, submit(within("ab", batch(1))));
    assert_eq!(failed(&reply), Some(ErrorCode::AccessDenied));
    let open = |path: &str| Request::OpenScope {
        path: path.into(),
        limits: Box::default(),
    };
    // It could end its scope, wait and open it again without limits.
    for path in ["a", "b"] {
        assert_eq!(
            failed(&ask(&mut w, open(path))),
            Some(ErrorCode::AccessDenied)
        );
    }
    assert_eq!(ask(&mut w, open("a/b")), OK);
    // What it submits belongs there, whether it says so or not.
    for (spec, path) in [(batch(1), "a"), (within("a/b", batch(1)), "a/b")] {
        let Reply::Submitted { job, .. } = ask(&mut w, submit(spec)) else {
            panic!("refused");
        };
        assert_eq!(w.job(job).spec.scope.as_deref(), Some(path));
        assert_eq!(ask(&mut w, cancel(job)), OK);
    }
    assert_eq!(ask(&mut w, cancel(inside)), OK);
}

#[test]
fn a_partition_can_insist_on_scopes_and_a_scope_on_partitions() {
    let mut cfg = config(1);
    let mut strict = PartitionConfig::simple("agents", cfg.partitions[0].nodes.clone());
    strict.require_scope = true;
    strict.default = false;
    cfg.partitions.push(strict);
    let mut w = World::with(cfg);
    let to = |part: &str, spec| JobSpec {
        partitions: vec![part.into()],
        ..spec
    };
    assert_eq!(w.refuse(to("agents", batch(1))), ErrorCode::ScopeRequired);
    w.open(
        "a",
        Limits {
            partitions: vec!["agents".into()],
            ..Limits::default()
        },
    );
    w.open("a/b", Limits::default());
    w.submit_to("a/b", to("agents", batch(1)));
    let refused = w.refusal(within("a/b", batch(1)));
    assert_eq!(refused.code, ErrorCode::PartitionAccess);
    let others = Remedy::Partitions(vec!["agents".into()]);
    assert_eq!(refused.remedies, [others]);
}

#[test]
fn a_job_cannot_be_moved_to_where_its_scope_may_not_go() {
    let mut cfg = config(1);
    for (name, strict) in [("agents", true), ("other", false)] {
        let mut part = PartitionConfig::simple(name, cfg.partitions[0].nodes.clone());
        (part.require_scope, part.default) = (strict, false);
        cfg.partitions.push(part);
    }
    let mut w = World::with(cfg);
    w.open(
        "a",
        Limits {
            partitions: vec!["agents".into(), "other".into()],
            ..Limits::default()
        },
    );
    let hold = |part: &str| JobSpec {
        partitions: vec![part.into()],
        hold: true,
        ..batch(1)
    };
    let (scoped, free) = (w.submit_to("a", hold("other")), w.submit(hold("other")));
    let mut to = |job, part: &str| {
        let changes = vec![JobChange::Partitions(vec![part.into()])];
        let jobs = JobSel::job(job);
        failed(&w.ask(USER, Request::Update { jobs, changes }))
    };
    assert_eq!(to(scoped, "main"), Some(ErrorCode::PartitionAccess));
    assert_eq!(to(scoped, "agents"), None);
    assert_eq!(to(free, "agents"), Some(ErrorCode::ScopeRequired));
    assert_eq!(to(free, "main"), None);
}
