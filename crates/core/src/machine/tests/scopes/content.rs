//! The reusable result and the right to see it are checked in the same submission.

use super::*;
use crate::spec::CONTENT_LABEL;

fn pure() -> JobSpec {
    JobSpec {
        tied: true,
        labels: vec![(CONTENT_LABEL.into(), "b".repeat(64))],
        requeue: Some(false),
        ..batch(1)
    }
}

fn submit(w: &mut World, spec: JobSpec) -> (JobId, bool) {
    match w.ask(USER, Request::Submit(Box::new(spec))) {
        Reply::Submitted { job, known, .. } => (job, known),
        reply => panic!("{reply:?}"),
    }
}

#[test]
fn successful_jobs_share_only_while_their_record_is_fresh() {
    let mut cfg = config(1);
    cfg.params.min_job_age = Span::from_secs(2 * HOUR);
    let mut w = World::with(cfg);
    let id = w.submit(pure());
    assert_eq!(submit(&mut w, pure()), (id, true));
    w.done(id);
    w.restart();
    assert_eq!(submit(&mut w, pure()), (id, true));
    w.wait(HOUR);
    let (next, known) = submit(&mut w, pure());
    assert!(next > id && !known);
    w.fail(next, 3);
    w.restart();
    let (again, known) = submit(&mut w, pure());
    assert!(again > next && !known);
    w.done(again);
    assert_eq!(submit(&mut w, pure()), (again, true));
}

#[test]
fn a_digest_does_not_replace_the_effective_request() {
    let mut w = World::new();
    let id = w.submit(pure());
    let mut changed = pure();
    changed.env.0[0] = 1;
    assert_eq!(w.refuse(changed), ErrorCode::KeyReused);
    let mut changed = pure();
    changed.res.cpus_per_task = Some(6);
    assert_eq!(w.refuse(changed), ErrorCode::KeyReused);
    let mut explicit = pure();
    explicit.key = Some("b".repeat(64));
    assert_ne!(w.submit(explicit), id);
    let mut bad = pure();
    bad.labels[0].1.clear();
    assert_eq!(w.refuse(bad), ErrorCode::Invalid);
}

#[test]
fn scopes_users_and_tokens_never_cross_the_cache_boundary() {
    let mut w = World::new();
    w.open("a", Limits::default());
    w.open("b", Limits::default());
    let id = w.submit(within("a", pure()));
    w.done(id);
    let mut token = confined("b");
    token.scoped_token = true;
    let req = || Request::Submit(Box::new(within("a", pure())));
    let denied = w.ask_as(14, token.clone(), req());
    assert!(matches!(denied, Reply::Refused(e) if e.code == ErrorCode::AccessDenied));
    assert!(matches!(
        w.ask_as(15, token, Request::Watch(id)),
        Reply::Refused(_)
    ));
    let (other, known) = submit(&mut w, within("b", pure()));
    assert!(other != id && !known);
    let outside = w.submit(pure());
    assert_ne!(w.submit_as(OTHER, pure()), outside);
    assert_ne!(outside, id);
}
