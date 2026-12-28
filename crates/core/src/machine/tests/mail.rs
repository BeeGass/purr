//! No program execution. World::check replays the journal after every turn.

use super::*;
use crate::mail::{CAPACITY, Kind, Outcome, Plan, TRIES, recipients};
use Kind::{ArrayTasks, Begin, Eighty, End, Fail, Half, InvalidDepend, Limit, Ninety, Requeue};

fn site() -> World {
    let mut cfg = config(1);
    cfg.params.mail_program = Some("/fixture/local-recorder".into());
    cfg.params.mail_domain = Some("site.invalid".into());
    World::with(cfg)
}

fn notify(mut spec: JobSpec, events: &str) -> JobSpec {
    spec.mail = Plan::parse(Some(events), Some("user")).unwrap();
    spec
}

fn notices(w: &World) -> Vec<Kind> {
    w.core
        .state()
        .mail
        .pending
        .values()
        .map(|d| d.kind)
        .collect()
}

#[test]
fn requests_are_explicit_bounded_and_validated_again_at_admission() {
    for address in [
        "",
        "-s",
        "--help",
        "|command",
        "path/file",
        "x@y@z",
        "x@-bad",
        "x@y..z",
        "x..y",
        "user;other",
        "user\nother",
        "a:b",
        "a,",
        "a,b,c,d,e,f,g,h,i",
    ] {
        assert!(recipients(address, None).is_err(), "{address:?}");
    }
    assert_eq!(
        recipients(
            "ops,ops@SITE.INVALID,user+ok@ext.invalid",
            Some("site.invalid")
        )
        .unwrap(),
        "ops@site.invalid,user+ok@ext.invalid"
    );
    assert_eq!(Plan::parse(None, Some("ops")), Ok(None));
    assert_eq!(Plan::parse(Some("end,NONE,begin"), None), Ok(None));
    assert_eq!(Plan::parse(Some("ARRAY_TASKS"), None), Ok(None));
    assert!(Plan::parse(Some("STAGE_OUT"), None).is_err());
    let plan = Plan::parse(Some("ALL,begin,ARRAY_TASKS"), None)
        .unwrap()
        .unwrap();
    assert_eq!(
        plan.events,
        BTreeSet::from([Begin, End, Fail, Requeue, InvalidDepend, ArrayTasks])
    );
    assert_eq!(
        World::new().refuse(notify(batch(1), "end")),
        ErrorCode::Invalid
    );
    let mut w = site();
    let mut malicious = notify(batch(1), "end");
    malicious.mail.as_mut().unwrap().recipient = Some("-b".into());
    assert_eq!(w.refuse(malicious), ErrorCode::Invalid);
    let mut implicit = batch(1);
    implicit.mail = Some(plan);
    assert_eq!(w.refuse(implicit.clone()), ErrorCode::Invalid);
    let mut caller = Caller::from(cred(USER));
    caller.name = Some("owner".into());
    let Reply::Submitted { job, .. } = w.ask_as(1, caller, Request::Submit(Box::new(implicit)))
    else {
        panic!("rejected")
    };
    assert_eq!(
        w.job(job).spec.mail.as_ref().unwrap().recipient.as_deref(),
        Some("owner@site.invalid")
    );
    assert!(
        w.said()
            .into_iter()
            .any(|e| matches!(e,Effect::Launch { info,.. } if info.spec.mail.is_none()))
    );
}

#[test]
fn key_retry_does_not_resubmit_or_retarget_and_old_jobs_stay_silent() {
    let mut w = site();
    let old = w.submit(batch(1));
    w.restart();
    w.done(old);
    assert_eq!(notices(&w), []);
    let mut spec = notify(batch(1), "ALL");
    spec.key = Some("idempotent".into());
    let id = w.submit(spec.clone());
    assert_eq!(id, w.submit(spec.clone()));
    spec.mail.as_mut().unwrap().recipient = Some("other".into());
    assert_eq!(w.refuse(spec), ErrorCode::KeyReused);
    w.restart();
    w.done(id);
    w.restart();
    assert_eq!(notices(&w), [Begin, End]);
}

#[test]
fn active_runtime_skips_suspensions_restarts_and_requeues_cleanly() {
    let mut w = site();
    let spec = JobSpec {
        limit: Some(Span::from_secs(60)),
        ..batch(1)
    };
    let id = w.submit(notify(
        spec,
        "ALL,TIME_LIMIT_50,TIME_LIMIT_80,TIME_LIMIT_90,TIME_LIMIT",
    ));
    w.wait(29);
    w.ask(
        ROOT,
        Request::Suspend {
            jobs: sel(id),
            on: true,
        },
    );
    w.wait(40);
    assert_eq!(notices(&w), [Begin]);
    w.ask(
        ROOT,
        Request::Suspend {
            jobs: sel(id),
            on: false,
        },
    );
    w.wait(1);
    assert_eq!(notices(&w), [Begin, Half]);
    w.restart();
    w.wait(24);
    assert_eq!(notices(&w), [Begin, Half, Eighty, Ninety]);
    w.ask(
        USER,
        Request::Requeue {
            jobs: sel(id),
            hold: false,
            incomplete: false,
        },
    );
    w.report(0, id, NodeEnd::Ended, 0, 15);
    w.wait(60);
    w.report(0, id, NodeEnd::TimeLimit, 0, 0);
    assert_eq!(
        notices(&w),
        [
            Begin, Half, Eighty, Ninety, Requeue, Begin, Half, Eighty, Ninety, Limit, Fail
        ]
    );
}

#[test]
fn invalid_dependency_only_once_even_if_left_pending() {
    let mut w = site();
    let id = w.submit(batch(1));
    let waiting = w.submit(notify(
        after(vec![DepTerm::AfterOk(id.into())]),
        "INVALID_DEPEND,FAIL",
    ));
    w.report(0, id, NodeEnd::Ended, 7, 0);
    assert_eq!(w.state(waiting).1, Reason::DependencyNeverSatisfied);
    w.restart();
    w.wait(1);
    assert_eq!(notices(&w), [InvalidDepend]);
}

#[test]
fn array_results_survive_partial_purge_and_per_task_reports_are_individual() {
    let mut w = site();
    let base = w.submit(notify(array(3, None), "ALL"));
    w.report(0, base, NodeEnd::Ended, 7, 0);
    w.wait(1000);
    assert!(w.core.state().jobs.get(base).is_none());
    w.restart();
    w.done(JobId(base.0 + 1));
    w.done(JobId(base.0 + 2));
    assert_eq!(notices(&w), [Begin, Fail]);
    let d = w.core.state().mail.pending.last_key_value().unwrap().1;
    assert_eq!(
        (d.min_code, d.exit.code, d.array, d.task),
        (0, 7, Some(base), None)
    );
    let base = w.submit(notify(array(2, None), "BEGIN,END,ARRAY_TASKS"));
    w.done(base);
    w.done(JobId(base.0 + 1));
    assert_eq!(notices(&w), [Begin, Fail, Begin, Begin, End, End]);
    let tasks: Vec<_> = w
        .core
        .state()
        .mail
        .pending
        .values()
        .filter_map(|d| d.task)
        .collect();
    assert_eq!(tasks, [0, 1, 0, 1]);
}

#[test]
fn durable_claims_bound_uncertain_delivery_and_reject_stale_receipts() {
    let mut w = site();
    let id = w.submit(notify(batch(1), "END"));
    w.done(id);
    let mut prev = None;
    for i in 1..=TRIES {
        let (through, claim) = w.core.claim_mail(Time(w.now)).unwrap();
        assert!(through > claim.id);
        assert_eq!(claim.attempt, i);
        assert!(w.core.claim_mail(Time(w.now)).is_none());
        w.flush();
        w.restart();
        assert_eq!(w.core.state().mail.claimed, Some(claim));
        if let Some(old) = prev {
            assert!(!w.core.settle_mail(Time(w.now), old, Outcome::Accepted));
            assert_eq!(old.id, claim.id);
        }
        assert!(w.core.settle_mail(Time(w.now), claim, Outcome::Unknown));
        assert!(w.core.claim_mail(Time(w.now)).is_none());
        w.wait(if i == 1 { 1 } else { 5 });
        prev = Some(claim);
    }
    let mail = &w.core.state().mail;
    assert!(mail.pending.is_empty());
    assert_eq!((mail.failed, mail.accepted, mail.uncertain), (1, 0, 3));
    let id = w.submit(notify(batch(1), "BEGIN"));
    let (_, claim) = w.core.claim_mail(Time(w.now)).unwrap();
    assert!(w.core.settle_mail(Time(w.now), claim, Outcome::Accepted));
    w.done(id);
    w.restart();
    assert_eq!(w.core.state().mail.accepted, 1);
    assert_eq!(notices(&w), []);
}

#[test]
fn overflow_never_replaces_an_existing_message_or_changes_the_job() {
    let mut w = site();
    let id = w.submit(notify(batch(1), "BEGIN,END"));
    let mut state = w.core.state().clone();
    let out = Arc::make_mut(&mut state.mail);
    let first = out.pending.first_key_value().unwrap().1.clone();
    for i in 1..CAPACITY {
        let mut pending = first.clone();
        pending.id += i as u64 + 100;
        out.pending.insert(pending.id, pending);
    }
    w.initial = state.clone();
    w.log.clear();
    w.core = Core::new(w.core.config().clone(), state, Time(w.now));
    w.flush();
    w.restart();
    w.done(id);
    assert_eq!(w.job(id).state, JobState::Completed);
    let out = &w.core.state().mail;
    assert_eq!((out.pending.len(), out.dropped), (CAPACITY, 1));
    assert_eq!(out.pending.get(&first.id), Some(&first));
}

#[test]
fn v4_submission_has_no_plan_and_cannot_generate_mail() {
    let spec = notify(batch(1), "ALL");
    let bytes = crate::format::reply_as(4, || postcard::to_allocvec(&spec)).unwrap();
    let old: JobSpec = crate::format::read_as(4, || postcard::from_bytes(&bytes)).unwrap();
    assert_eq!(old, batch(1));
    let mut w = site();
    let id = w.submit(old);
    w.done(id);
    assert_eq!(notices(&w), []);
}

#[test]
fn shortening_a_limit_catches_up_and_extending_does_not_repeat_a_threshold() {
    let mut w = site();
    let id = w.submit(notify(batch(1), "TIME_LIMIT_50,TIME_LIMIT_80"));
    let limit = |seconds| Request::Update {
        jobs: JobSel::job(id),
        changes: vec![JobChange::Limit(Span::from_secs(seconds))],
    };
    w.wait(35);
    assert_eq!(w.ask(USER, limit(60)), OK);
    assert_eq!(notices(&w), [Half]);
    assert_eq!(w.ask(ROOT, limit(120)), OK);
    w.wait(60);
    assert_eq!(notices(&w), [Half]);
    w.wait(1);
    assert_eq!(notices(&w), [Half, Eighty]);
}

#[test]
fn undo_reopens_an_array_and_snapshots_preserve_claims_and_counts() {
    let mut w = site();
    let blocking = w.submit(batch(32));
    let base = w.submit(notify(array(3, None), "ALL"));
    w.ask(USER, cancel(base));
    assert_eq!(notices(&w), [Fail]);
    w.ask(USER, Request::Undo(sel(base)));
    w.done(blocking);
    w.done(base);
    let (_, claim) = w.core.claim_mail(Time(w.now)).unwrap();
    w.flush();
    let bytes = postcard::to_allocvec(w.core.state()).unwrap();
    let recovered: State = postcard::from_bytes(&bytes).unwrap();
    assert_eq!(recovered.mail, w.core.state().mail);
    assert_eq!(recovered.mail.claimed, Some(claim));
    w.restart();
    w.done(JobId(base.0 + 1));
    w.done(JobId(base.0 + 2));
    assert_eq!(notices(&w), [Fail, Begin, End]);
}
