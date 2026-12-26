//! Tests of what the query commands say about a job.

use super::fixture::{NOW, config, job, start, task, view};
use super::*;
use purr_core::spec::Per;
use purr_core::spec::{Dependency, GresReq};
use purr_core::time::Span;

#[test]
fn the_command_is_the_script_with_its_arguments() {
    let mut batch = job(1, JobState::Running);
    let spec = Arc::make_mut(&mut batch.spec);
    spec.argv = Vec::new();
    spec.script_path = String::new();
    assert_eq!(command(&batch), None, "--wrap and standard input");
    let spec = Arc::make_mut(&mut batch.spec);
    spec.argv = vec!["cargo".into(), "test".into()];
    assert_eq!(command(&batch).as_deref(), Some("cargo test"), "agent run");
    let spec = Arc::make_mut(&mut batch.spec);
    spec.argv = vec!["/data/input".into()];
    spec.script_path = "/w/train.sh".into();
    assert_eq!(command(&batch).as_deref(), Some("/w/train.sh /data/input"));
    Arc::make_mut(&mut batch.spec).kind = JobKind::Run;
    assert_eq!(command(&batch).as_deref(), Some("/data/input"));
}

#[test]
fn allocations_and_requests_become_tres_strings() {
    let mut running = job(1, JobState::Running);
    start(&mut running, 0, NOW - 60);
    let mut waiting = job(2, JobState::Pending);
    let res = &mut Arc::make_mut(&mut waiting.spec).res;
    res.mem = None;
    res.gres = vec![GresReq {
        kind: "shard".into(),
        model: None,
        count: 8,
        per: Per::Node,
    }];
    let view = view(vec![running, waiting]);
    let (config, people) = (config(), People::default());
    let facts = Facts {
        view: &view,
        config: Some(&config),
        people: &people,
    };
    let [a, b] = &view.jobs[..] else { panic!() };
    assert_eq!(
        facts.requested(a).listing(true, true),
        "cpu=4,mem=8G,node=1,billing=4,gres/gpu=1"
    );
    assert_eq!(
        facts.requested(b).listing(true, true),
        "cpu=4,mem=4G,node=1,billing=4,gres/shard=8"
    );
    assert_eq!(
        facts.requested(b).sorted(false, |m| format!("{m}M")),
        "cpu=4,gres/shard=8,mem=4096M,node=1"
    );
    assert_eq!(facts.min_memory(b), (true, 1024));
}

#[test]
fn waiting_tasks_of_an_array_share_a_row() {
    let mut jobs: Vec<Job> = (0..6).map(|i| task(10, i)).collect();
    jobs[0].state = JobState::Running;
    jobs[2].attempt = 1;
    jobs[4].reason = Reason::JobArrayTaskLimit;
    let mut view = view(jobs);
    view.throttles = vec![(JobId(10), 2)];
    let people = People::default();
    let facts = Facts {
        view: &view,
        config: None,
        people: &people,
    };
    let rows = rows(&view.jobs, true);
    let ids: Vec<String> = rows.iter().map(|r| facts.id_text(r, 63)).collect();
    assert_eq!(ids, ["10_0", "10_[1,3-5%2]", "10_2"]);
    let reasons = &rows[1].folded.as_ref().unwrap().1;
    assert_eq!(reasons, &["None", "JobArrayTaskLimit"]);
    assert_eq!(super::rows(&view.jobs, false).len(), 6);
}

#[test]
fn only_unmet_dependencies_are_shown() {
    let mut done = job(1, JobState::Completed);
    done.start = Some(done.submit);
    let failed = job(2, JobState::Failed);
    let mut waiting = job(4, JobState::Pending);
    waiting.reason = Reason::Dependency;
    Arc::make_mut(&mut waiting.spec).dependency = Some(Dependency {
        all: true,
        terms: vec![
            DepTerm::AfterOk(JobId(1).into()),
            DepTerm::AfterOk(JobId(2).into()),
            DepTerm::After(JobId(9).into(), Span::from_mins(5)),
            DepTerm::Singleton,
        ],
    });
    let view = view(vec![done, failed, waiting]);
    let people = People::default();
    let facts = Facts {
        view: &view,
        config: None,
        people: &people,
    };
    assert_eq!(
        facts.dependency(&view.jobs[2]),
        "afterok:2(failed),after:9+5(unfulfilled),singleton(unfulfilled)"
    );
    assert_eq!(facts.eligible(&view.jobs[2]), None);
    assert_eq!(facts.dependency(&view.jobs[0]), "");
}

#[test]
fn output_patterns_take_the_fields_of_the_job() {
    let mut array = task(20, 3);
    start(&mut array, 1, NOW);
    let view = view(vec![array]);
    let people = People::of(&[(1000, "alice")]);
    let facts = Facts {
        view: &view,
        config: None,
        people: &people,
    };
    let job = &view.jobs[0];
    let pattern = "%x-%4j_%A_%a-%u@%N.%%.%q.%";
    assert_eq!(
        facts.expand(job, pattern),
        "train-0023_20_3-alice@n2.%.%q.%"
    );
    assert_eq!(facts.expand(job, r"a\%j"), "a%j");
    assert_eq!(
        stream_pattern(job, Stream::Out),
        "/home/alice/work/slurm-%A_%a.out"
    );
    assert_eq!(
        stream_pattern(job, Stream::Err),
        stream_pattern(job, Stream::Out)
    );
    assert_eq!(stream_pattern(job, Stream::In), "/dev/null");
}
