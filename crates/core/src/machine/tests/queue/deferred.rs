//! Compare the admission boundary with the original eager per-member registration.
use super::*;

const SIZES: [u32; 4] = [255, 256, 257, 1_000];

/// Persist the admission, but leave placement for a later turn.
fn admit(w: &mut World, spec: JobSpec) -> (JobId, Event) {
    let first = JobId(w.core.state().next_job);
    w.core.handle(
        Time(w.now),
        Input::Request {
            conn: ConnId(1),
            caller: cred(USER).into(),
            request: Request::Submit(Box::new(spec)),
        },
    );
    let out = w.core.take();
    assert_eq!(out.fatal, None);
    assert!(
        matches!(out.effects.as_slice(), [Effect::Reply(_, Reply::Submitted { job, .. })] if *job == first)
    );
    assert!(matches!(out.events.as_slice(), [Event::Submitted { .. }]));
    let event = out.events.into_iter().next().unwrap();
    w.log.push(event.clone());
    (first, event)
}

/// Reference path for the identical accepted event, with no deferred queue or batching.
fn eager(w: &mut World, first: JobId, count: u32, event: Event) {
    w.core.emit(event);
    let ids = (first.0..first.0 + count).map(JobId);
    for id in ids.clone() {
        let job = w.core.job(id).unwrap();
        w.core.count_job(&job, 1);
        w.core.index_dependency(&job);
    }
    for id in ids {
        w.core.refresh(id);
    }
    let out = w.core.take();
    assert_eq!(out.fatal, None);
    w.log.extend(out.events);
    w.effects.extend(out.effects);
}

#[test]
fn cancellation_hold_and_dependency_match_eager_registration() {
    for count in SIZES {
        for (held, waits) in [(false, false), (true, false), (false, true)] {
            let mut w = World::new();
            let mut reference = World::new();
            let parent = w.submit(batch(1));
            assert_eq!(parent, reference.submit(batch(1)));
            let mut spec = array(count, Some(3));
            spec.hold = held;
            if waits {
                spec.dependency = after(vec![DepTerm::AfterOk(parent.into())]).dependency;
            }
            let (first, admission) = admit(&mut w, spec);
            eager(&mut reference, first, count, admission);
            assert_eq!(w.core.has_unseen(), count >= 256 && !held);
            if w.core.has_unseen() {
                assert_eq!(w.core.next_deadline(), Some(Time(w.now)));
            }
            // Cancel the second task before any ordinary scheduling turn.
            let cancelled = JobId(first.0 + 1);
            for world in [&mut w, &mut reference] {
                assert_eq!(world.ask(USER, cancel(cancelled)), OK);
                assert_eq!(world.state(cancelled).0, JobState::Cancelled);
                if waits || held {
                    let reason = if held {
                        Reason::JobHeldUser
                    } else {
                        Reason::Dependency
                    };
                    assert_eq!(world.state(first), (JobState::Pending, reason));
                }
                if held {
                    world.ask(USER, Request::Release(sel(first)));
                }
                world.done(parent);
                assert_eq!(world.state(first).0, JobState::Running);
                world.done(first);
                assert_eq!(world.state(JobId(first.0 + 4)).0, JobState::Running);
            }
            assert_eq!(w.log, reference.log);
            assert_eq!(w.said(), reference.said());
            assert!(
                w.core
                    .state()
                    .jobs
                    .iter()
                    .eq(reference.core.state().jobs.iter())
            );
        }
    }
}

#[test]
fn cancelling_the_base_before_placement_cancels_every_member() {
    let mut w = World::new();
    let (first, _) = admit(&mut w, array(1_000, Some(3)));
    assert!(w.core.has_unseen());
    assert_eq!(w.ask(USER, cancel(first)), OK);
    assert!(!w.core.has_unseen());
    assert_eq!(w.launches(), []);
    assert_eq!(w.core.state().jobs.len(), 1_000);
    assert!(
        w.core
            .state()
            .jobs
            .iter()
            .all(|job| job.state == JobState::Cancelled)
    );
}

#[test]
fn restart_after_admission_preserves_the_throttle_and_all_task_ids() {
    for count in SIZES {
        let mut w = World::new();
        let (first, _) = admit(&mut w, array(count, Some(3)));
        w.restart();
        assert_eq!(w.launches().len(), 3);
        assert_eq!(w.core.state().next_job, first.0 + count);
        for task in 0..count {
            let id = JobId(first.0 + task);
            assert_eq!(w.job(id).array.unwrap().task, task);
            if task < 3 {
                assert_eq!(w.state(id).0, JobState::Running);
            } else {
                assert_eq!(w.state(id), (JobState::Pending, Reason::JobArrayTaskLimit));
            }
        }
        w.done(first);
        assert_eq!(w.launches().len(), 1);
        assert_eq!(w.state(JobId(first.0 + 3)).0, JobState::Running);
    }
}

#[test]
fn held_members_still_expire_and_sparse_tasks_keep_their_mapping() {
    let mut w = World::new();
    let mut spec = array(256, None);
    spec.hold = true;
    spec.deadline = Some(Time::from_secs(601));
    let first = w.submit(spec);
    w.wait(2);
    assert!((first.0..first.0 + 256).all(|id| w.state(JobId(id)).0 == JobState::Deadline));
    for (tasks, step) in [(vec![3], 1), (vec![3, 5, 7], 2), (vec![2, 4, 9], 1)] {
        let mut spec = array(1, None);
        spec.hold = true;
        spec.array.as_mut().unwrap().ranges = tasks
            .iter()
            .map(|&task| TaskRange {
                first: task,
                last: task,
                step: 1,
            })
            .collect();
        let base = w.submit(spec);
        let st = w.core.state();
        let meta = st.arrays.get(&base).unwrap();
        assert_eq!(meta.step, step);
        for task in 0..=10 {
            let offset = tasks.iter().position(|&t| t == task);
            assert_eq!(
                st.array_task(base, meta, task),
                offset.map(|i| JobId(base.0 + i as u32))
            );
        }
    }
}

#[test]
fn real_and_trial_submissions_reject_an_exhausted_id_range() {
    let mut cfg = config(1);
    cfg.params.first_job = u32::MAX - 255;
    let mut w = World::with(cfg);
    let trial = w.ask(USER, Request::TestSubmit(Box::new(array(256, None))));
    assert_eq!(failed(&trial), Some(ErrorCode::TooManyJobs));
    assert_eq!(w.refuse(array(256, None)), ErrorCode::TooManyJobs);
    assert_eq!(w.core.state().next_job, u32::MAX - 255);
    assert!(w.core.state().jobs.is_empty());
}
