use super::*;
use crate::work::Update;

fn site() -> World {
    let mut cfg = config(2);
    cfg.partitions[0].compact = true;
    World::with(cfg)
}

fn movable() -> JobSpec {
    JobSpec {
        save_and_yield: true,
        requeue: Some(true),
        movable: true,
        ..batch(16)
    }
}

fn pinned(node: u32, cpus: u32) -> JobSpec {
    let mut spec = batch(cpus);
    spec.res.nodelist = vec![format!("n{node}")];
    spec
}

fn node(w: &World, id: JobId) -> u32 {
    w.job(id).alloc.as_ref().unwrap().nodes[0].node.0
}

#[test]
fn no_worker_moves_without_permission_and_an_actual_destination() {
    for (enabled, opt_in, occupied) in [(false, true, 16), (true, false, 16), (true, true, 18)] {
        let mut cfg = config(2);
        cfg.partitions[0].compact = enabled;
        let mut w = World::with(cfg);
        let mover = w.submit(JobSpec {
            movable: opt_in,
            ..movable()
        });
        let first = node(&w, mover);
        w.submit(pinned(1 - first, occupied));
        let blocked = w.submit(pinned(first, 32));
        assert_eq!(w.state(blocked).0, JobState::Pending);
        assert!(w.job(mover).ending.is_none());
    }
}

#[test]
fn one_checkpoint_move_coalesces_two_partial_nodes_without_a_double_grant() {
    let mut w = site();
    let mover = w.submit(movable());
    let first = node(&w, mover);
    let other = w.submit(pinned(1 - first, 16));
    let old = w.job(mover).run();
    let head = w.submit(pinned(first, 32));
    let relocation = w.job(mover).work.as_ref().unwrap().relocation.unwrap();
    assert_eq!(relocation.destination, NodeIdx(1 - first));
    assert_eq!(relocation.target.job, head);
    assert_eq!(w.state(head).0, JobState::Pending);
    let save = || Request::Work {
        run: old,
        update: Update::Checkpoint("shared/check".into()),
    };
    assert_eq!(w.ask(USER, save()), OK);
    assert_eq!(w.state(head).0, JobState::Pending);
    w.report(first, mover, NodeEnd::Yielded, 0, 15);
    assert_eq!(w.state(head).0, JobState::Running);
    assert_eq!(node(&w, mover), 1 - first);
    assert_eq!(w.job(mover).attempt, 1);
    assert_eq!(node(&w, other), 1 - first);
    assert!(w.said().iter().any(|e| matches!(e, Effect::Launch{info,..}
        if info.run.job == mover && info.resume_from.as_deref() == Some("shared/check"))));
    w.restart();
    assert!(matches!(w.ask(USER, save()), Reply::Refused(_)));
    w.report_run(first, old, NodeEnd::Yielded, 0, 15);
    assert_eq!(w.job(mover).attempt, 1);
}

#[test]
fn unacknowledged_move_holds_the_old_checkpoint_across_restart() {
    let mut w = site();
    let mover = w.submit(movable());
    let first = node(&w, mover);
    let run = w.job(mover).run();
    assert_eq!(
        w.ask(
            USER,
            Request::Work {
                run,
                update: Update::Yield
            }
        ),
        OK
    );
    assert_eq!(
        w.ask(
            USER,
            Request::Work {
                run,
                update: Update::Checkpoint("previous".into())
            }
        ),
        OK
    );
    w.report(first, mover, NodeEnd::Yielded, 0, 15);
    let source = node(&w, mover);
    w.submit(pinned(1 - source, 16));
    w.submit(pinned(source, 32));
    assert!(w.job(mover).ending.is_some());
    w.report(source, mover, NodeEnd::Yielded, 0, 9);
    w.restart();
    assert_eq!(w.state(mover), (JobState::Pending, Reason::JobHeldUser));
    let saved = w
        .job(mover)
        .work
        .as_ref()
        .unwrap()
        .checkpoint
        .as_ref()
        .unwrap();
    assert_eq!((saved.attempt, saved.id.as_str()), (0, "previous"));
}
