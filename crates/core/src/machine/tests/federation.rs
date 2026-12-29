//! Pin stability, cancellation and execution receipts on independent logs.

use super::*;
use crate::federation::{Action, Dispatch, Policy, Route};

fn site(name: &str) -> World {
    let mut cfg = config(1);
    cfg.name = name.to_owned();
    cfg.params.federation = Some(Policy {
        name: "lab".into(),
        home: "alpha".into(),
        sites: vec!["alpha".into(), "beta".into()],
    });
    World::with(cfg)
}

fn route() -> Route {
    Route {
        federation: "lab".into(),
        home: "alpha".into(),
        site: "beta".into(),
        owner: String::new(),
        key: "run1".into(),
        digest: [7; 32],
        dataset: None,
        fabric: None,
        staged: false,
    }
}

fn user() -> Caller {
    Caller {
        name: Some("alice".into()),
        ..cred(USER).into()
    }
}

fn ask(w: &mut World, action: Action) -> Reply {
    w.ask_as(1, user(), Request::Federation(Box::new(action)))
}

fn issue(w: &mut World, action: Action) -> Dispatch {
    let Reply::Dispatch(grant) = ask(w, action) else {
        panic!("missing approval")
    };
    *grant
}

fn work(grant: Dispatch) -> JobSpec {
    JobSpec {
        dispatch: Some(Box::new(grant)),
        requeue: Some(false),
        ..batch(1)
    }
}

fn send(w: &mut World, spec: JobSpec) -> Reply {
    w.ask_as(1, user(), Request::Submit(Box::new(spec)))
}

#[test]
fn a_receipt_survives_purge_and_no_second_site_or_attempt_is_allowed() {
    let mut alpha = site("alpha");
    let mut beta = site("beta");
    let grant = issue(&mut alpha, Action::Pin(route()));
    let mut alternate = route();
    alternate.site = "alpha".into();
    assert!(
        matches!(ask(&mut alpha,Action::Pin(alternate)),Reply::Refused(e) if e.code == ErrorCode::KeyReused)
    );
    assert!(matches!(
        send(&mut alpha, work(grant.clone())),
        Reply::Refused(_)
    ));
    let Reply::Submitted {
        job, known: false, ..
    } = send(&mut beta, work(grant.clone()))
    else {
        panic!("new job")
    };
    alpha.restart();
    beta.restart();
    assert!(matches!(
        send(&mut beta, work(grant.clone())),
        Reply::Submitted { known: true, .. }
    ));
    beta.done(job);
    let retry = Request::Requeue {
        jobs: sel(job),
        hold: false,
        incomplete: false,
    };
    assert_eq!(
        failed(&beta.ask(USER, retry)),
        Some(ErrorCode::NotRequeueable)
    );
    beta.wait(900);
    alpha.wait(900);
    assert!(beta.core.state().jobs.get(job).is_none());
    assert!(
        matches!(send(&mut beta, work(grant)), Reply::Refused(_)),
        "expired permit"
    );
    beta.restart();
    let fresh = issue(&mut alpha, Action::Pin(route()));
    assert!(
        matches!(send(&mut beta,work(fresh)),Reply::Submitted{job:seen,known:true,..} if seen==job)
    );
    assert_eq!(beta.core.state().next_job, job.0 + 1);
    let Reply::Federation(records) = ask(&mut beta, Action::Queue) else {
        panic!("missing receipt")
    };
    assert_eq!(records[0].state, Some(JobState::Completed));
}

#[test]
fn a_cancellation_can_beat_an_in_flight_dispatch_and_survives_restart() {
    let mut alpha = site("alpha");
    let mut beta = site("beta");
    let old = issue(&mut alpha, Action::Pin(route()));
    let policy = alpha.core.config().params.federation.as_ref();
    let book = &alpha.core.state().federation;
    assert!(book.current(&old));
    assert!(book.compatible(policy, "alpha"));
    assert!(!book.compatible(None, "alpha"));
    assert!(!book.compatible(policy, "beta"));
    let stop = issue(
        &mut alpha,
        Action::Permit {
            key: "run1".into(),
            cancel: true,
        },
    );
    assert!(!alpha.core.state().federation.current(&old));
    assert!(alpha.core.state().federation.current(&stop));
    assert!(matches!(
        ask(&mut beta, Action::Fence(stop.clone())),
        Reply::Federation(_)
    ));
    beta.restart();
    assert!(matches!(
        ask(&mut beta, Action::Fence(stop)),
        Reply::Federation(_)
    ));
    assert!(matches!(send(&mut beta, work(old)), Reply::Refused(_)));
    assert_eq!(beta.core.state().jobs.len(), 0);
    assert!(matches!(
        ask(&mut alpha, Action::Pin(route())),
        Reply::Refused(_)
    ));
}

#[test]
fn keys_and_permissions_follow_the_authenticated_login() {
    let mut a = site("alpha");
    let mut b = site("beta");
    let signed = issue(&mut a, Action::Pin(route()));
    let mut other = user();
    other.name = Some("bob".into());
    other.cred = cred(OTHER);
    let lookup = Request::Federation(Box::new(Action::Show("run1".into())));
    assert!(
        matches!(a.ask_as(2,other.clone(),lookup.clone()),Reply::Federation(rows) if rows.is_empty())
    );
    assert!(matches!(
        b.ask_as(
            2,
            other.clone(),
            Request::Submit(Box::new(work(signed.clone())))
        ),
        Reply::Refused(_)
    ));
    other.name = Some("alice".into());
    assert!(
        matches!(a.ask_as(3, other, lookup.clone()), Reply::Refused(_)),
        "renamed user"
    );
    let mut scoped = user();
    scoped.scoped_token = true;
    assert!(matches!(a.ask_as(4, scoped, lookup), Reply::Refused(_)));
    let mut array_job = work(signed.clone());
    array_job.array = array(2, None).array;
    assert!(matches!(send(&mut b, array_job), Reply::Refused(_)));
    let mut interactive = work(signed.clone());
    interactive.kind = JobKind::Run;
    assert!(matches!(send(&mut b, interactive), Reply::Refused(_)));
    let mut missing = work(signed);
    missing.dispatch.as_mut().unwrap().route.fabric = Some("fast".into());
    assert!(matches!(send(&mut b, missing), Reply::Refused(_)));
}
