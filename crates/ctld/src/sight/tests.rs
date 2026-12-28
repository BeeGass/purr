//! Tests of what confined callers and operators may see.

use purr_core::event::{Event, NameKind};
use purr_core::ids::{JobId, PartIdx};
use purr_core::job::Tail;
use purr_core::msg::JobSel;
use purr_core::spec::{Cred, JobSpec};
use purr_core::state::State;
use purr_core::time::{Span, Time};
use purr_core::view::{HistoryFilter, JobFilter, ScopeFilter};

use super::*;

fn user(uid: u32) -> Caller {
    let cred = Cred {
        uid,
        gid: uid,
        groups: Vec::new(),
    };
    Caller::from(cred)
}

fn confined(uid: u32, scope: &str) -> Caller {
    Caller {
        scope: Some(scope.into()),
        ..user(uid)
    }
}

/// A finished job of `uid` in `scope`, with the end of its output.
fn job(uid: u32, scope: Option<&str>, key: bool) -> Arc<Job> {
    let mut st = State::default();
    let names = Event::Named(NameKind::Partition, vec!["main".into()]);
    st.apply(&names).expect("names");
    let spec = JobSpec {
        cred: user(uid).cred,
        scope: scope.map(Into::into),
        key: key.then(|| "k".into()),
        ..JobSpec::default()
    };
    let submitted = Event::Submitted {
        first: JobId(1),
        spec: Arc::new(spec),
        tasks: Vec::new(),
        parts: vec![PartIdx(0)],
        limit: Span::from_mins(1),
        priority: 1,
        at: Time::from_secs(1),
    };
    st.apply(&submitted).expect("submitted");
    let mut job = Job::clone(st.jobs.get(JobId(1)).expect("the job"));
    job.tail = Some(Arc::new(Tail {
        text: b"secret".to_vec(),
        bytes: 6,
    }));
    Arc::new(job)
}

#[test]
fn a_confined_caller_sees_their_jobs_in_their_scope_and_keyed_ones_by_id() {
    let inside = job(1000, Some("a/b"), false);
    let keyed = job(1000, Some("x"), true);
    let theirs = job(1001, Some("a"), true);
    let none = job(1000, None, false);
    let confined = Viewer::new(&confined(1000, "a"), false);
    let seen = |job: &Job| (confined.sees(job, false), confined.sees(job, true));
    assert_eq!(seen(&inside), (true, true));
    assert_eq!(seen(&keyed), (false, true));
    // Another user's scope of the same name is another one.
    assert_eq!(seen(&theirs), (false, false));
    assert_eq!(seen(&none), (false, false));
    let free = Viewer::new(&user(1000), false);
    for job in [&inside, &keyed, &theirs, &none] {
        assert!(free.sees(job, false));
    }
}

#[test]
fn tenant_tokens_never_reveal_unprotected_history_or_a_keyed_sibling() {
    let ordinary = job(1000, Some("lab"), false);
    let mut protected = job(1000, Some("lab/run"), false);
    let mut sibling = job(1000, Some("other"), true);
    for j in [&mut protected, &mut sibling] {
        Arc::make_mut(&mut Arc::make_mut(j).spec).tenant = Some("sandbox".into());
    }
    let mut caller = confined(1000, "lab");
    caller.scoped_token = true;
    let mut viewer = Viewer::new(&caller, false);
    viewer.tenant_only = true;
    for named in [true, false] {
        assert!(viewer.sees(&protected, named));
        assert!(!viewer.sees(&ordinary, named));
        assert!(!viewer.sees(&sibling, named));
    }
    assert!(!viewer.may_rerun(&ordinary));
    assert!(!viewer.may_rerun(&sibling));
}

#[test]
fn the_end_of_an_output_is_for_its_owner_and_operators() {
    let theirs = job(1001, None, false);
    let mine = job(1000, None, false);
    let me = Viewer::new(&user(1000), false);
    assert!(me.shown(&mine, true).tail.is_some());
    assert!(me.shown(&mine, false).tail.is_none(), "not in a listing");
    assert!(me.shown(&theirs, true).tail.is_none());
    let operator = Viewer::new(&user(7), true);
    assert!(operator.shown(&theirs, true).tail.is_some());

    let told = |job: &Arc<Job>, caller: &Caller, operator| {
        let event = JobEvent::Finished(Box::new(Job::clone(job)));
        let mut reply = Reply::Event(event);
        censor(&mut reply, caller, operator);
        let Reply::Event(JobEvent::Finished(job)) = reply else {
            unreachable!()
        };
        job.tail.is_some()
    };
    assert!(told(&mine, &user(1000), false));
    assert!(told(&mine, &confined(1000, "a"), false));
    assert!(!told(&theirs, &user(1000), false));
    assert!(told(&theirs, &user(7), true));
}

fn history(uids: &[u32], scope: Option<&str>, jobs: &[u32]) -> Query {
    Query::History(HistoryFilter {
        uids: uids.to_vec(),
        scope: scope.map(Into::into),
        jobs: jobs.iter().map(|&id| JobSel::job(JobId(id))).collect(),
        ..HistoryFilter::default()
    })
}

#[test]
fn a_confined_question_is_narrowed_to_the_caller_and_their_scope() {
    let caller = confined(1000, "a/b");
    let restricted = |mut query| {
        restrict(&mut query, &caller, false);
        query
    };
    let own = history(&[1000], Some("a/b"), &[]);
    assert_eq!(restricted(history(&[], None, &[])), own);
    assert_eq!(restricted(history(&[1, 1000], Some("a"), &[])), own);
    let nobody = history(&[NOBODY], Some("a/b"), &[]);
    assert_eq!(restricted(history(&[1], None, &[])), nobody);
    let elsewhere = history(&[NOBODY], Some("x"), &[]);
    assert_eq!(restricted(history(&[], Some("x"), &[])), elsewhere);
    // Jobs asked for by id are the viewer's to decide on: one with a key is shown.
    let by_id = history(&[1000], None, &[7]);
    assert_eq!(restricted(history(&[], None, &[7])), by_id);

    let scopes = |uid, within: Option<&str>| {
        Query::Scopes(ScopeFilter {
            uid,
            within: within.map(Into::into),
        })
    };
    let own = scopes(Some(1000), Some("a/b"));
    assert_eq!(restricted(scopes(None, None)), own);
    assert_eq!(restricted(scopes(Some(1000), Some("a"))), own);
    let nothing = scopes(Some(NOBODY), None);
    assert_eq!(restricted(scopes(None, Some("x"))), nothing);
    let others = scopes(Some(NOBODY), Some("a/b"));
    assert_eq!(restricted(scopes(Some(1), None)), others);
}

#[test]
fn whoever_asks_may_leave_their_number_to_the_controller() {
    let mut caller = confined(1000, "a");
    let mut query = history(&[ME], None, &[]);
    restrict(&mut query, &caller, false);
    assert_eq!(query, history(&[1000], Some("a"), &[]));
    caller.scope = None;
    let mut query = Query::Jobs(JobFilter {
        uids: vec![7, ME],
        ..JobFilter::default()
    });
    restrict(&mut query, &caller, false);
    let Query::Jobs(filter) = query else {
        unreachable!()
    };
    assert_eq!(filter.uids, [7, 1000]);
}

#[test]
fn only_an_operator_sees_the_scopes_of_others() {
    let mut caller = confined(1000, "a");
    caller.scope = None;
    let ask = |operator| {
        let filter = ScopeFilter {
            uid: Some(1),
            within: None,
        };
        let mut query = Query::Scopes(filter);
        restrict(&mut query, &caller, operator);
        let Query::Scopes(filter) = query else {
            unreachable!()
        };
        filter.uid
    };
    assert_eq!(ask(false), Some(1000));
    assert_eq!(ask(true), Some(1));
}

#[test]
fn a_narrower_scope_is_what_both_name() {
    assert_eq!(narrow(None, "a/b"), Some("a/b"));
    assert_eq!(narrow(Some("a"), "a/b"), Some("a/b"));
    assert_eq!(narrow(Some("a/b/c"), "a/b"), Some("a/b/c"));
    assert_eq!(narrow(Some("a/bc"), "a/b"), None);
    assert_eq!(narrow(Some("x"), "a/b"), None);
}
