//! Every operation is replayed by World, including lazy expirations.

use super::*;
use crate::scope::Limits;
use crate::sweep::{Answer, Operation, Plan, Status, Ticket};

fn plan(last: u32) -> Plan {
    Plan {
        array: ArraySpec {
            ranges: vec![TaskRange {
                first: 0,
                last,
                step: 1,
            }],
            max_running: None,
        },
        command: [3; 32],
        lease: Span::from_secs(2),
        attempts: 2,
    }
}

fn pull(worker: u8, sequence: u32) -> Operation {
    Operation::Pull {
        worker: [worker; 16],
        sequence,
        command: [3; 32],
    }
}

fn ask(w: &mut World, run: Run, op: Operation) -> Answer {
    match w.ask(USER, Request::Sweep { run, op }) {
        Reply::Sweep(reply) => reply,
        other => panic!("{other:?}"),
    }
}

fn grant(w: &mut World, run: Run, worker: u8, seq: u32) -> Ticket {
    let Answer::Granted(ticket, _) = ask(w, run, pull(worker, seq)) else {
        panic!("no grant")
    };
    ticket
}

fn counts(w: &mut World, run: Run) -> Status {
    let Answer::Status(s) = ask(w, run, Operation::Status) else {
        panic!("no status")
    };
    assert_eq!(
        s.total,
        s.ready + s.active + s.succeeded + s.failed + s.exhausted + s.unfinished
    );
    s
}

fn refused(w: &mut World, run: Run, op: Operation, why: ErrorCode) {
    let reply = w.ask(USER, Request::Sweep { run, op });
    assert!(matches!(reply, Reply::Refused(e) if e.code == why));
}

#[test]
fn retries_recover_the_same_grant_and_exact_receipt_without_extra_events() {
    let mut w = World::new();
    let id = w.submit(batch(1));
    let run = w.job(id).run();
    let p = plan(1);
    ask(&mut w, run, Operation::Open(p.clone()));
    let a = grant(&mut w, run, 1, 1);
    let issued = w.core.state().applied;
    w.wait(1);
    assert_eq!(ask(&mut w, run, pull(1, 1)), Answer::Granted(a, Span(1000)));
    assert_eq!(ask(&mut w, run, pull(1, 2)), Answer::Stale);
    ask(&mut w, run, Operation::Open(p.clone()));
    assert_eq!(w.core.state().applied, issued);
    refused(&mut w, run, Operation::Open(plan(2)), ErrorCode::Invalid);
    w.restart();
    assert_eq!(a, grant(&mut w, run, 1, 1));
    assert_eq!(
        ask(&mut w, run, Operation::Complete(a, 0)),
        Answer::Accepted
    );
    let next = grant(&mut w, run, 1, 2);
    w.restart();
    let before = w.core.state().applied;
    assert_eq!(
        ask(&mut w, run, Operation::Complete(a, 0)),
        Answer::Accepted
    );
    refused(&mut w, run, Operation::Complete(a, 1), ErrorCode::Invalid);
    assert_eq!(ask(&mut w, run, pull(1, 1)), Answer::Stale);
    assert_eq!(w.core.state().applied, before);
    assert_eq!(
        ask(&mut w, run, Operation::Complete(next, 8)),
        Answer::Accepted
    );
    let status = counts(&mut w, run);
    assert!(status.done());
    assert_eq!((status.succeeded, status.failed, status.issued), (1, 1, 2));
    w.done(id);
    w.restart();
    assert!(counts(&mut w, run).closed);
    refused(&mut w, run, pull(1, 3), ErrorCode::JobState);
    w.wait(400);
    assert!(!w.core.state().sweeps.contains_key(&id));
}

#[test]
fn a_redistributed_lease_rejects_its_old_holder_and_cannot_spin_forever() {
    let mut w = World::new();
    let id = w.submit(batch(1));
    let run = w.job(id).run();
    let mut p = plan(1);
    p.array.max_running = Some(1);
    ask(&mut w, run, Operation::Open(p));
    let first = grant(&mut w, run, 1, 1);
    assert!(matches!(ask(&mut w, run, pull(2, 1)), Answer::Wait(_)));
    w.wait(2);
    w.restart();
    let second = grant(&mut w, run, 2, 1);
    assert_eq!(second.task, first.task);
    assert_eq!(second.generation, first.generation + 1);
    assert_eq!(
        ask(&mut w, run, Operation::Complete(first, 0)),
        Answer::Stale
    );
    assert_eq!(
        ask(
            &mut w,
            run,
            Operation::Complete(
                Ticket {
                    worker: first.worker,
                    ..second
                },
                0
            )
        ),
        Answer::Stale
    );
    w.wait(2);
    assert_eq!(
        ask(&mut w, run, Operation::Complete(second, 0)),
        Answer::Stale
    );
    let other = grant(&mut w, run, 1, 2);
    assert_ne!(first.task, other.task);
    assert_eq!(
        ask(&mut w, run, Operation::Complete(other, 0)),
        Answer::Accepted
    );
    let status = counts(&mut w, run);
    assert_eq!(
        (status.expired, status.exhausted, status.succeeded),
        (2, 1, 1)
    );
    assert!(status.done());
}

#[test]
fn requeue_retains_receipts_and_fences_the_previous_allocation() {
    let mut w = World::new();
    let id = w.submit(batch(1));
    let old = w.job(id).run();
    ask(&mut w, old, Operation::Open(plan(1)));
    let ok = grant(&mut w, old, 1, 1);
    let lost = grant(&mut w, old, 2, 1);
    assert_eq!(
        ask(&mut w, old, Operation::Complete(ok, 0)),
        Answer::Accepted
    );
    w.report(0, id, NodeEnd::Lost, 0, 0);
    w.wait(10);
    let new = w.job(id).run();
    assert_ne!(new, old);
    refused(
        &mut w,
        old,
        Operation::Complete(lost, 0),
        ErrorCode::JobState,
    );
    ask(&mut w, new, Operation::Open(plan(1)));
    let replacement = grant(&mut w, new, 3, 1);
    assert_eq!(replacement.task, lost.task);
    assert_eq!(replacement.generation, 2);
    assert_eq!(
        ask(&mut w, new, Operation::Complete(lost, 0)),
        Answer::Stale
    );
    assert_eq!(
        ask(&mut w, new, Operation::Complete(replacement, 0)),
        Answer::Accepted
    );
    assert_eq!(counts(&mut w, new).succeeded, 2);
}

#[test]
fn only_the_owner_inside_the_right_scope_can_use_a_live_queue() {
    let mut w = World::new();
    for path in ["a", "b"] {
        assert_eq!(
            w.ask(
                USER,
                Request::OpenScope {
                    path: path.into(),
                    limits: Box::new(Limits::default())
                }
            ),
            OK
        );
    }
    let id = w.submit(JobSpec {
        scope: Some("a".into()),
        ..batch(1)
    });
    let run = w.job(id).run();
    ask(&mut w, run, Operation::Open(plan(2)));
    let ticket = grant(&mut w, run, 1, 1);
    let sibling = Caller {
        scoped_token: true,
        scope: Some("b".into()),
        ..cred(USER).into()
    };
    for who in [Caller::from(cred(OTHER)), cred(ROOT).into(), sibling] {
        for op in [
            Operation::Status,
            Operation::Open(plan(2)),
            pull(2, 1),
            Operation::Complete(ticket, 0),
        ] {
            let reply = w.ask_as(10, who.clone(), Request::Sweep { run, op });
            assert!(matches!(reply, Reply::Refused(e) if e.code == ErrorCode::AccessDenied));
        }
    }
    w.ask(USER, cancel(id));
    refused(
        &mut w,
        run,
        Operation::Complete(ticket, 0),
        ErrorCode::JobState,
    );
    w.report(0, id, NodeEnd::Ended, 0, 15);
    let summary = counts(&mut w, run);
    assert!(summary.closed);
    assert_eq!((summary.unfinished, summary.succeeded), (3, 0));
}
