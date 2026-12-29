//! What jobs record about their results, and the jobs that wait for it.

use super::*;
use crate::outcome::{self, Condition};

fn entries(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

fn update(job: JobId, list: &[(&str, &str)]) -> Request {
    Request::Update {
        jobs: JobSel::job(job),
        changes: vec![JobChange::Outcome(entries(list))],
    }
}

fn found(w: &World, job: JobId) -> Vec<(String, String)> {
    outcome::of(&w.job(job).spec.labels)
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

fn after_if(job: JobId, conditions: &[&str]) -> JobSpec {
    let conditions = conditions
        .iter()
        .map(|c| Condition::parse(c).expect("a condition"))
        .collect();
    after(vec![DepTerm::AfterIf(job.into(), conditions)])
}

/// The end of a job whose file said this.
fn done_with(w: &mut World, job: JobId, list: &[(&str, &str)]) {
    let run = w.job(job).run();
    w.input(Input::Node {
        conn: ConnId(100),
        node: NodeIdx(0),
        msg: NodeMsg::Report(Box::new(Report {
            run,
            note: outcome::attach(None, &entries(list)),
            ..Report::default()
        })),
    });
}

#[test]
fn publication_is_immutable_and_scoped_to_the_current_live_attempt() {
    use crate::artifact::Artifact;
    let mut w = World::new();
    let owner = Caller::from(cred(USER));
    let other = Caller::from(cred(OTHER));
    let id = w.submit(batch(1));
    let mut receipt = Artifact {
        run: w.job(id).run(),
        name: "data".into(),
        sha256: "f".repeat(64),
        bytes: 10,
        rows: 2,
        blob: crate::ids::BlobId([4; 16]),
    };
    assert!(w.core.check_artifact(&other, &receipt).is_err());
    let permitted = w.submit(after_if(id, &["artifact.data.rows.eq.2"]));
    let stale = w.submit(after_if(id, &["artifact.data.rows.eq.3"]));
    w.core.publish_artifact(Time(0), &owner, &receipt).unwrap();
    w.flush();
    assert!(w.core.check_artifact(&owner, &receipt).unwrap());
    assert!(w.core.artifact(&owner, id, "data").is_err());
    receipt.rows += 1;
    assert!(w.core.publish_artifact(Time(0), &owner, &receipt).is_err());
    w.restart();
    assert!(
        matches!(w.ask(USER,update(id,&[("artifact.data.rows","3")])),Reply::Failed(ref errors) if !errors.is_empty())
    );
    done_with(&mut w, id, &[("artifact.data.rows", "3")]);
    assert_eq!(w.state(permitted).0, JobState::Running);
    assert_ne!(w.state(stale).0, JobState::Running);
    assert_eq!(w.core.artifact(&owner, id, "data").unwrap().rows, 2);
    assert!(w.core.artifact(&other, id, "data").is_err());
    assert_eq!(
        w.ask(
            USER,
            Request::Requeue {
                jobs: sel(id),
                hold: false,
                incomplete: false
            }
        ),
        OK
    );
    assert!(w.core.check_artifact(&owner, &receipt).is_err());
    assert_eq!(w.job(id).work.as_ref().unwrap().artifacts, []);
}

#[test]
fn forged_artifact_outcomes_cannot_release_a_dependent_job() {
    let mut w = World::new();
    let mut forged = batch(1);
    forged
        .labels
        .push(("outcome.artifact.data.rows".into(), "57".into()));
    assert_eq!(w.refuse(forged), ErrorCode::Invalid);
    let id = w.submit(batch(1));
    let next = w.submit(after_if(id, &["artifact.data.rows.eq.57"]));
    done_with(&mut w, id, &[("artifact.data.rows", "57")]);
    assert_ne!(w.state(next).0, JobState::Running);
}

#[test]
fn a_job_records_what_it_found_while_it_runs_and_when_it_ends() {
    let mut w = World::new();
    let id = w.submit(batch(1));
    assert_eq!(
        w.ask(USER, update(id, &[("loss", "0.5"), ("acc", "0.9")])),
        OK
    );
    assert_eq!(w.ask(USER, update(id, &[("loss", "0.4")])), OK);
    done_with(&mut w, id, &[("acc", "0.95"), ("steps", "10")]);
    assert_eq!(w.state(id).0, JobState::Completed);
    assert_eq!(
        found(&w, id),
        entries(&[("loss", "0.4"), ("acc", "0.95"), ("steps", "10")])
    );
    // What the report's note carried is not taken for a note of the job.
    assert_eq!(w.job(id).note, None);
    // Once the job is over, what was found stands.
    let late = w.ask(USER, update(id, &[("loss", "1")]));
    assert_eq!(failed(&late), Some(ErrorCode::AlreadyDone));
    // Somebody else may not speak for it.
    let other = w.submit(batch(1));
    let theirs = w.ask(OTHER, update(other, &[("loss", "1")]));
    assert_eq!(failed(&theirs), Some(ErrorCode::AccessDenied));
    let many: Vec<(String, String)> = (0..=outcome::MOST)
        .map(|i| (format!("k{i}"), "1".to_owned()))
        .collect();
    let many: Vec<(&str, &str)> = many.iter().map(|(k, v)| (&**k, &**v)).collect();
    let refused = w.ask(USER, update(other, &many));
    assert_eq!(failed(&refused), Some(ErrorCode::Invalid));
}

#[test]
fn a_job_waits_for_what_another_finds() {
    let mut w = World::new();
    let train = w.submit(batch(1));
    let good = w.submit(after_if(train, &["loss.lt.0.5", "stage.eq.done"]));
    let bad = w.submit(killed(after_if(train, &["loss.gt.0.5"])));
    let silent = w.submit(killed(after_if(train, &["acc.ge.0"])));
    for id in [good, bad, silent] {
        assert_eq!(w.state(id), (JobState::Pending, Reason::Dependency));
    }
    done_with(&mut w, train, &[("loss", "0.3"), ("stage", "done")]);
    assert_eq!(w.state(good).0, JobState::Running);
    for id in [bad, silent] {
        assert_eq!(
            w.state(id),
            (JobState::Cancelled, Reason::DependencyNeverSatisfied)
        );
    }
    // Asked after the fact, the same answer comes at once.
    let now = w.submit(after_if(train, &["loss.le.0.3"]));
    assert_eq!(w.state(now).0, JobState::Running);
}

#[test]
fn a_job_that_failed_has_found_nothing_that_counts() {
    let mut w = World::new();
    let train = w.submit(batch(1));
    let after_it = w.submit(after_if(train, &["loss.lt.1"]));
    w.ask(USER, update(train, &[("loss", "0.1")]));
    w.report(0, train, NodeEnd::Ended, 1, 0);
    assert_eq!(
        w.state(after_it),
        (JobState::Pending, Reason::DependencyNeverSatisfied)
    );
}

#[test]
fn what_is_asked_for_is_kept_until_it_has_been() {
    let mut cfg = config(1);
    cfg.params.min_job_age = Span::from_secs(2);
    let mut w = World::with(cfg);
    let train = w.submit(batch(1));
    let holds = w.submit(JobSpec {
        hold: true,
        ..after_if(train, &["loss.lt.1"])
    });
    let silent = w.submit(batch(1));
    done_with(&mut w, train, &[("loss", "0.1")]);
    w.done(silent);
    w.wait(600);
    assert!(w.core.state().jobs.get(train).is_some(), "still asked for");
    assert!(w.core.state().jobs.get(silent).is_none());
    // Somebody asking later for a job that is gone is told so.
    let late = w.ask(
        USER,
        Request::Submit(Box::new(after_if(silent, &["a.eq.1"]))),
    );
    assert!(
        matches!(&late, Reply::Refused(e) if e.code == ErrorCode::Dependency),
        "{late:?}"
    );
    assert_eq!(w.ask(USER, Request::Release(sel(holds))), OK);
    assert_eq!(w.state(holds).0, JobState::Running);
    w.wait(600);
    assert!(w.core.state().jobs.get(train).is_none());
}

#[test]
fn another_attempt_starts_without_what_the_last_one_found() {
    let mut w = World::new();
    let id = w.submit(batch(1));
    w.ask(USER, update(id, &[("loss", "9")]));
    w.ask(
        USER,
        Request::Requeue {
            jobs: sel(id),
            hold: false,
            incomplete: false,
        },
    );
    w.report(0, id, NodeEnd::Ended, 0, 15);
    assert_eq!(w.job(id).attempt, 1);
    assert_eq!(found(&w, id), Vec::new());
}
