use std::sync::Arc;

use purr_core::cluster::NodeAdmin;
use purr_core::ids::GresIdx;
use purr_core::job::{Exit, JobState, Machine, Reason, Tail};
use purr_core::msg::NodeReason;
use purr_core::spec::{GresReq, Resources};

use super::*;
use crate::facts::People;
use crate::facts::fixture::{NOW, config, job, start, view};
use crate::nodes::fixture::{cluster, node as fixture_node};

/// The line of one job, among the invented nodes.
fn line(job: Job) -> String {
    let view = view(vec![job]);
    let (config, people) = (config(), People::of(&[(1000, "alice")]));
    let facts = Facts {
        view: &view,
        config: Some(&config),
        people: &people,
    };
    Json::compact(|j| super::job(j, &view.jobs[0], &facts, Some(&cluster())))
}

#[test]
fn optional_capacity_is_a_job_declaration_in_agent_json() {
    let mut requested = job(7, JobState::Pending);
    Arc::make_mut(&mut requested.spec)
        .res
        .set_extras(|e| e.budget.io_mibps = 96);
    let json = line(requested);
    assert!(json.contains("\"io_mibps\":96"), "{json}");
    assert!(!json.contains("\"network_mbps\"") && !json.contains("\"power_watts\""));
}

#[test]
fn a_running_job_is_one_line_with_what_there_is_to_say() {
    let mut running = job(7, JobState::Running);
    start(&mut running, 1, NOW - 300);
    let spec = Arc::make_mut(&mut running.spec);
    spec.scope = Some("a/b".into());
    spec.key = Some("k".into());
    spec.labels = vec![("commit".into(), "c0".into())];
    assert_eq!(
        line(running),
        concat!(
            r#"{"schema":"purr/1","job":7,"name":"train","state":"RUNNING","scope":"a/b","#,
            r#""key":"k","labels":{"commit":"c0"},"partition":"main","nodes":"n2","cpus":4,"#,
            r#""mem_mib":8192,"gpus":1,"submit":1799999400,"wait_s":300,"elapsed_s":300,"#,
            r#""limit_s":3600,"output":{"file":"/home/alice/work/slurm-7.out"}}"#,
            "\n"
        )
    );
}

#[test]
fn a_finished_job_says_how_it_ended_and_what_it_took() {
    let mut failed = job(8, JobState::Failed);
    start(&mut failed, 0, NOW - 300);
    failed.end = Some(Time::from_secs(NOW - 290));
    failed.reason = Reason::NonZeroExitCode;
    failed.exit = Exit {
        code: 101,
        signal: 0,
    };
    failed.usage.user_us = 1_500_000;
    failed.usage.sys_us = 250_000;
    failed.usage.max_rss_kb = 2_097_152;
    failed.tail = Some(Arc::new(Tail {
        text: b"a\n\x1b[2J\xff".to_vec(),
        bytes: 12,
    }));
    failed.machines = vec![Arc::new(Machine {
        cpu: "Some CPU".into(),
        gpus: Vec::new(),
        driver: String::new(),
        kernel: "6.8".into(),
    })];
    assert_eq!(
        line(failed),
        concat!(
            r#"{"schema":"purr/1","job":8,"name":"train","state":"FAILED","#,
            r#""reason":"NonZeroExitCode","partition":"main","nodes":"n1","cpus":4,"#,
            r#""mem_mib":8192,"submit":1799999400,"wait_s":300,"elapsed_s":10,"limit_s":3600,"#,
            r#""exit":{"code":101,"signal":0},"used":{"cpu_s":1.75,"mem_mib":2048},"#,
            r#""output":{"file":"/home/alice/work/slurm-8.out","bytes":12,"#,
            "\"tail\":\"a\\n\\u001b[2J\u{fffd}\"},",
            r#""machines":[{"cpu":"Some CPU","kernel":"6.8"}]}"#,
            "\n"
        )
    );
}

#[test]
fn a_waiting_job_has_no_place_and_has_waited_until_now() {
    let waiting = line(job(2, JobState::Pending));
    assert!(waiting.contains(r#""partition":"main","cpus":4,"mem_mib":8192,"submit""#));
    assert!(
        waiting.contains(r#""wait_s":600,"limit_s":3600,"output""#),
        "{waiting}"
    );
}

#[test]
fn a_reason_is_one_word_and_what_there_is_to_add_stands_beside_it() {
    let told = |reason, note: Option<&str>| {
        let mut waiting = job(2, JobState::Pending);
        (waiting.reason, waiting.note) = (reason, note.map(str::to_owned));
        let line = line(waiting);
        let (_, rest) = line.split_once(r#""state":"PENDING","#).unwrap();
        rest.split_once(r#""partition""#).unwrap().0.to_owned()
    };
    assert_eq!(told(Reason::Priority, None), r#""reason":"Priority","#);
    let away = Some("ReqNodeNotAvail, UnavailableNodes:n[1-2]");
    let expected = r#""reason":"ReqNodeNotAvail","detail":"UnavailableNodes:n[1-2]","#;
    assert_eq!(told(Reason::ReqNodeNotAvail, away), expected);
    let broken = Some("cannot execute x: No such file or directory");
    let expected =
        r#""reason":"NonZeroExitCode","detail":"cannot execute x: No such file or directory","#;
    assert_eq!(told(Reason::NonZeroExitCode, broken), expected);
}

#[test]
fn a_share_of_a_gpu_counts_as_that_part_of_it() {
    let mut sharing = job(9, JobState::Running);
    start(&mut sharing, 1, NOW - 60);
    let alloc = Arc::make_mut(sharing.alloc.as_mut().unwrap());
    let device = &mut alloc.nodes[0].devices[0];
    (device.kind, device.units) = (GresIdx(1), 24);
    assert!(line(sharing).contains(r#""gpus":0.25,"#));
    // While it waits, from what it asks for.
    let mut waiting = job(10, JobState::Pending);
    let shards = GresReq {
        kind: "shard".into(),
        model: None,
        count: 48,
        per: Per::Node,
    };
    Arc::make_mut(&mut waiting.spec).res = Resources {
        gres: vec![shards],
        ..Resources::default()
    };
    assert!(line(waiting).contains(r#""gpus":0.5,"#));
}

#[test]
fn a_node_says_what_is_free() {
    let view = cluster();
    let node = |node: NodeView| Json::compact(|j| super::node(j, &node, &view, &["main"]));
    assert_eq!(
        node(fixture_node(0, 4)),
        concat!(
            r#"{"schema":"purr/1","node":"n1","state":"MIXED","partitions":["main"],"#,
            r#""cpus":16,"cpus_free":12,"mem_mib":32768,"mem_free_mib":28672}"#,
            "\n"
        )
    );
    let mut shared = fixture_node(1, 0);
    shared.alloc_devices = vec![24];
    assert!(node(shared.clone()).ends_with("\"gpus\":1,\"gpus_free\":0.75}\n"));
    // Nothing is to be had of a drained node.
    shared.status.admin = NodeAdmin::Drain;
    shared.status.reason = Some(NodeReason {
        text: "fan".into(),
        uid: 0,
        at: Time::from_secs(NOW),
        silent: false,
    });
    let drained = node(shared);
    assert!(
        drained.contains(r#""state":"MIXED+DRAIN","reason":"fan""#),
        "{drained}"
    );
    assert!(
        drained
            .contains(r#""cpus_free":0,"mem_mib":32768,"mem_free_mib":0,"gpus":1,"gpus_free":0}"#)
    );
}

#[test]
fn numbers_are_short() {
    let cases = [
        (3.2, "3.2"),
        (0.02, "0.02"),
        (7.0, "7"),
        (100.0, "100"),
        (0.0, "0"),
    ];
    for (value, text) in cases {
        assert_eq!(number(value), text);
    }
    assert_eq!(seconds(1500), "1.5");
}

#[test]
fn agent_mode_is_asked_for_with_anything_but_nothing_and_zero() {
    assert!(asks("1") && asks("yes"));
    assert!(!asks("") && !asks("0"));
}

#[test]
fn what_a_command_said_becomes_one_error() {
    let error = |said| {
        let error = Error::said(said, None);
        (error.code, error.message, error.detail)
    };
    let getopt = "sbatch: unrecognized option '--x'\nTry \"sbatch --help\" for more information\n";
    let unknown = "unrecognized option '--x'".to_owned();
    assert_eq!(error(getopt), ("INVALID", unknown, None));
    let several = "squeue: warning: odd\nsqueue: error: Invalid user: x\n\nsqueue: fatal: more\n";
    let expected = (
        "INVALID",
        "Invalid user: x".to_owned(),
        Some("more".to_owned()),
    );
    assert_eq!(error(several), expected);
    let missing = "slurm_load_jobs error: Invalid job id specified\n";
    let expected = (
        "INVALID_JOB_ID",
        "Invalid job id specified".to_owned(),
        None,
    );
    assert_eq!(error(missing), expected);
    let gone = "slurm_load_jobs error: Unable to contact slurm controller (connect failure)\n";
    assert_eq!(error(gone).0, "UNREACHABLE");
    assert_eq!(error("").1, "The command failed");

    // A refusal keeps its code however the command words it.
    let why = ApiError::new(ErrorCode::ScopeEnded, "somebody ended it");
    let said = "slurm_load_jobs error: The scope is over\nsomebody ended it\n";
    assert_eq!(Error::said(said, Some(&why)).code, "SCOPE_ENDED");
    // One that had nothing to do with the failure does not.
    assert_eq!(Error::said(missing, Some(&why)).code, "INVALID_JOB_ID");
}

#[test]
fn remedies_are_options_of_sbatch() {
    let gres = |kind: &str, model: Option<&str>, count, per| GresReq {
        kind: kind.into(),
        model: model.map(Into::into),
        count,
        per,
    };
    let spec = JobSpec {
        res: Resources {
            gres: vec![
                gres("gpu", Some("a100"), 4, Per::Node),
                gres("shard", None, 8, Per::Node),
                gres("gpu", None, 2, Per::Task),
            ],
            ..Resources::default()
        },
        ..JobSpec::default()
    };
    let suggest = |remedy: Remedy| {
        let why = ApiError::from(ErrorCode::Gres).or(remedy);
        let error = Error::refused(&why, Some(&spec));
        Json::compact(|j| error.member(j))
    };
    let tried = |remedy: Remedy| {
        let text = suggest(remedy);
        let (_, rest) = text.split_once(r#""try":{"#).unwrap();
        rest.trim_end().trim_end_matches('}').to_owned()
    };
    let changed = |change| tried(Remedy::Change(change));
    assert_eq!(
        changed(Change::Gres(0, 2)),
        r#""--gres":"gpu:a100:2,shard:8""#
    );
    assert_eq!(changed(Change::Gres(2, 1)), r#""--gpus-per-task":"1""#);
    let limit = Change::Limit(Span::from_secs(90 * 60 + 59));
    assert_eq!(changed(limit), r#""--time":"01:30:00""#);
    // Less than a minute cannot be asked for.
    let short = suggest(Remedy::Change(Change::Limit(Span::from_secs(59))));
    assert!(!short.contains("try"), "{short}");
    assert_eq!(
        changed(Change::Memory(MemReq::PerCpu(512))),
        r#""--mem-per-cpu":"512M""#
    );
    assert_eq!(changed(Change::CpusPerTask(8)), r#""--cpus-per-task":"8""#);
    assert_eq!(changed(Change::Shared), r#""--exclusive":false"#);
    let partitions = Remedy::Partitions(vec!["a".into(), "b".into()]);
    assert_eq!(tried(partitions), r#""--partition":"a,b""#);
    let later = suggest(Remedy::Later(Span(1500)));
    assert!(later.ends_with(",\"retry_after_s\":2}}\n"), "{later}");
}
