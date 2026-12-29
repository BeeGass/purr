//! Metric races select one successful attempt of a direct member, at completion.

use super::*;
use crate::outcome::{self, Condition};
use crate::scope::Race;

fn rule(text: &str) -> Limits {
    let conditions = text
        .split(':')
        .map(|c| Condition::parse(c).unwrap())
        .collect();
    Limits {
        race: Race::FirstMatch(conditions),
        ..Limits::default()
    }
}

fn metric(job: JobId, score: &str) -> Request {
    Request::Update {
        jobs: JobSel::job(job),
        changes: vec![JobChange::Outcome(vec![("score".into(), score.into())])],
    }
}

fn finish(w: &mut World, job: JobId, fields: &str, code: u8) {
    let report = Report {
        run: w.job(job).run(),
        note: outcome::attach(None, &outcome::parse(fields)),
        exit: Exit { code, signal: 0 },
        ..Report::default()
    };
    w.input(Input::Node {
        conn: ConnId(100),
        node: NodeIdx(0),
        msg: NodeMsg::Report(Box::new(report)),
    });
}

#[test]
fn delayed_race_admission_is_bound_to_the_observed_opening_path_and_rule() {
    let mut w = World::new();
    let limits = rule("score.ge.10");
    w.open("r", limits.clone());
    w.open("other", limits.clone());
    let mut request = within("r", batch(1));
    let claim = crate::scope::Join {
        path: "r".into(),
        opened: w.view("r").unwrap().scope.opened,
        rule: limits.race,
    };
    for change in 0..4 {
        let mut wrong = claim.clone();
        match change {
            0 => wrong.path = "other".into(),
            1 => wrong.opened = wrong.opened + Span(1),
            2 => wrong.rule = Race::FirstSuccess,
            _ => wrong.rule = Race::None,
        }
        request.race_join = Some(Box::new(wrong));
        assert_eq!(w.refusal(request.clone()).code, ErrorCode::Invalid);
    }
    request.race_join = Some(Box::new(claim));
    w.restart();
    let id = w.submit(request);
    assert!(w.job(id).spec.race_join.is_none());
    assert_eq!(w.job(id).spec.scope.as_deref(), Some("r"));
}

#[test]
fn the_same_successful_attempt_must_pass_every_test_before_anyone_is_cancelled() {
    let mut w = World::new();
    w.open("r", rule("score.ge.10:stage.eq.tested"));
    w.open("r/child", Limits::default());
    let slow = w.submit_to("r", batch(1));
    let child = w.submit_to("r/child", batch(1));
    let pending = w.submit_to("r/child", batch(32));
    let other = w.submit(batch(1));
    w.said();
    finish(&mut w, child, "score=11\nstage=tested", 0);
    for (output, code) in [
        ("", 0),
        ("stage=tested", 0),
        ("score=10", 0),
        ("score=9.9\nstage=tested", 0),
        ("score=NaN\nstage=tested", 0),
        ("score=inf\nstage=tested", 0),
        ("score=11\nstage=tested", 4),
    ] {
        let id = w.submit_to("r", batch(1));
        finish(&mut w, id, output, code);
        assert_eq!(w.over("r"), None, "{output}");
    }
    let changed = w.submit_to("r", batch(1));
    assert_eq!(w.ask(USER, metric(changed, "100")), OK);
    finish(&mut w, changed, "score=0\nstage=tested", 0);
    let winner = w.submit_to("r", batch(1));
    assert_eq!(w.ask(USER, metric(winner, "1e1")), OK);
    assert_eq!(w.over("r"), None);
    assert!(
        !w.said()
            .iter()
            .any(|e| matches!(e, Effect::ToNode(_, CtlMsg::End { .. })))
    );
    finish(&mut w, winner, "stage=tested", 0);
    assert_eq!(w.over("r"), Some(End::Won(winner)));
    assert_eq!(w.over("r/child"), Some(End::Won(winner)));
    assert_eq!(w.state(pending), (JobState::Cancelled, Reason::ScopeEnded));
    assert!(w.job(slow).is_completing());
    assert_eq!(w.state(other).0, JobState::Running);
    finish(&mut w, slow, "score=20\nstage=tested", 0);
    assert_eq!(w.state(slow), (JobState::Cancelled, Reason::ScopeEnded));
    assert_eq!(w.over("r"), Some(End::Won(winner)));
    w.restart();
    assert_eq!(w.over("r"), Some(End::Won(winner)));
}

#[test]
fn outcomes_cannot_be_preloaded_or_reported_for_another_owner_or_sibling() {
    let mut w = World::new();
    let limits = rule("score.gt.5");
    w.open("r", limits.clone());
    w.open("s", Limits::default());
    assert_eq!(
        w.ask(
            OTHER,
            Request::OpenScope {
                path: "r".into(),
                limits: Box::new(limits)
            }
        ),
        OK
    );
    let foreign = w.submit_as(OTHER, within("r", batch(1)));
    let mut forged = within("r", batch(1));
    forged.labels.push(("outcome.score".into(), "6".into()));
    assert_eq!(w.refuse(forged), ErrorCode::Invalid);
    let held = w.submit_to(
        "r",
        JobSpec {
            hold: true,
            ..batch(1)
        },
    );
    assert_eq!(
        failed(&w.ask(USER, metric(held, "6"))),
        Some(ErrorCode::JobState)
    );
    let id = w.submit_to("r", batch(1));
    for user in [ROOT, OTHER] {
        assert_eq!(
            failed(&w.ask(user, metric(id, "6"))),
            Some(ErrorCode::AccessDenied)
        );
    }
    let mut token = confined("s");
    token.scoped_token = true;
    assert_eq!(
        failed(&w.ask_as(8, token, metric(id, "6"))),
        Some(ErrorCode::AccessDenied)
    );
    assert_eq!(w.ask(USER, metric(id, "6")), OK);
    w.done(id);
    assert_eq!(w.over("r"), Some(End::Won(id)));
    assert_eq!(w.state(foreign).0, JobState::Running);
}

#[test]
fn recovery_retains_the_predicate_and_the_active_attempt_only() {
    let mut w = World::new();
    let limits = rule("score.gt.50");
    w.open("r", limits.clone());
    let seen = w.submit_to("r", batch(1));
    assert_eq!(w.ask(USER, metric(seen, "100")), OK);
    w.report(0, seen, NodeEnd::Lost, 0, 0);
    w.wait(10);
    assert_eq!(w.job(seen).attempt, 1);
    w.done(seen);
    assert_eq!(w.over("r"), None, "a lost attempt's score cannot win");
    let winner = w.submit_to("r", batch(1));
    assert_eq!(w.ask(USER, metric(winner, "100")), OK);
    w.restart();
    assert_eq!(w.view("r").unwrap().scope.limits, limits);
    assert_eq!(w.over("r"), None, "a running job cannot win");
    w.done(winner);
    assert_eq!(w.over("r"), Some(End::Won(winner)));
}

#[test]
fn reopening_cannot_silently_change_or_drop_the_winning_rule() {
    let mut w = World::new();
    let invalid = Limits {
        race: Race::FirstMatch(Vec::new()),
        ..Limits::default()
    };
    assert_eq!(failed(&w.try_open("r", invalid)), Some(ErrorCode::Invalid));
    let first = rule("score.gt.10");
    w.open("r", first.clone());
    w.open("r", first.clone());
    for conflict in [rule("score.gt.11"), Limits::default()] {
        assert_eq!(failed(&w.try_open("r", conflict)), Some(ErrorCode::Invalid));
    }
    assert_eq!(w.view("r").unwrap().scope.limits, first);
    w.open(
        "p",
        Limits {
            race: Race::FirstSuccess,
            ..Limits::default()
        },
    );
    assert_eq!(
        failed(&w.try_open("p", rule("score.gt.10"))),
        Some(ErrorCode::Invalid)
    );
}
