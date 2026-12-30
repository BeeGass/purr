use super::*;

use super::control::{requeue_options, selections};
use super::update::{Pair, change};
use crate::facts::fixture::{self, NOW};
use crate::facts::{self, Facts, People};
use crate::nodes::fixture as node_fixture;
use purr_core::job::{Job, JobState};
use purr_core::msg::{GpuMem, GpuReport, GpuState, GpuUse, JobChange};
use purr_core::time::{Span, Time};
use purr_core::view::ClusterView;

fn owned(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| (*w).to_owned()).collect()
}

fn record(jobs: Vec<Job>, details: bool) -> Vec<String> {
    let view = fixture::view(jobs);
    let config = fixture::config();
    let people = People::of(&[(1000, "alice")]);
    let facts = Facts {
        view: &view,
        config: Some(&config),
        people: &people,
    };
    let rows = facts::rows(&view.jobs, true);
    rows.iter()
        .map(|r| show::job(r, &facts, details).join("\n   "))
        .collect()
}

#[test]
fn capacity_is_listed_once_per_job_in_text_and_json() {
    let mut asked = fixture::job(88, JobState::Pending);
    let res = &mut std::sync::Arc::make_mut(&mut asked.spec).res;
    res.min_nodes = 3;
    res.set_extras(|e| {
        e.budget.watts = 325;
        e.budget.io_mibps = 240;
        e.budget.network_mbps = 10_000;
    });
    let ordinary = fixture::job(89, JobState::Pending);
    let text = record(vec![asked.clone(), ordinary.clone()], false);
    assert!(
        text[0].contains("PowerWatts=325 IOMiBps=240 NetworkMbps=10000"),
        "{text:?}"
    );
    assert!(!text[1].contains("PowerWatts="));
    let view = fixture::view(vec![asked, ordinary]);
    let people = People::of(&[(1000, "alice")]);
    let facts = Facts {
        view: &view,
        config: None,
        people: &people,
    };
    let rows = facts::rows(&view.jobs, true);
    let json = crate::jobjson::document(&[(rows, facts)], &["scontrol", "show", "job"]);
    for field in [
        "\"power_watts\": 325",
        "\"io_mibps\": 240",
        "\"network_mbps\": 10000",
    ] {
        assert_eq!(json.matches(field).count(), 1, "{json}");
    }
}

#[test]
fn a_running_batch_job_is_described_line_by_line() {
    let mut job = fixture::job(8, JobState::Running);
    fixture::start(&mut job, 0, NOW - 90);
    let text = record(vec![job], true).remove(0);
    let expected = [
        "JobId=8 JobName=train",
        "UserId=alice(1000) GroupId=alice(1000) MCS_label=N/A",
        "JobState=RUNNING Reason=None Dependency=(null)",
        "Requeue=1 Restarts=0 BatchFlag=1 Reboot=0 ExitCode=0:0",
        "RunTime=00:01:30 TimeLimit=01:00:00 TimeMin=N/A",
        "NodeList=n1\n   BatchHost=n1\n",
        "JOB_GRES=(null)\n     Nodes=n1 CPU_IDs=0-3 Mem=8192 GRES=\n",
        "WorkDir=/home/alice/work\n   StdErr=/home/alice/work/slurm-8.out\n",
        "StdIn=/dev/null\n   StdOut=/home/alice/work/slurm-8.out",
    ];
    for part in expected {
        assert!(text.contains(part), "{part:?} in\n{text}");
    }
    let mut waiting_job = fixture::job(8, JobState::Pending);
    let due = Time::from_secs(NOW + 7200);
    std::sync::Arc::make_mut(&mut waiting_job.spec).deadline = Some(due);
    std::sync::Arc::make_mut(&mut waiting_job.spec)
        .res
        .set_extras(|e| e.time_min = Some(Span::from_mins(10)));
    let waiting = record(vec![waiting_job], true);
    assert!(waiting[0].contains("TimeMin=00:10:00"));
    assert!(waiting[0].contains(&format!("Deadline={}", crate::text::timestamp(due))));
    assert!(!waiting[0].contains("JOB_GRES"), "{waiting:?}");

    let mut with_gpu = fixture::job(9, JobState::Running);
    fixture::start(&mut with_gpu, 0, NOW - 90);
    let text = record(vec![with_gpu], true).remove(0);
    assert!(
        text.contains("JOB_GRES=gpu:1\n     Nodes=n1 CPU_IDs=0-3 Mem=8192 GRES=gpu:1(IDX:0)\n"),
        "{text}"
    );
}

#[test]
fn waiting_array_tasks_are_one_record_under_the_array_id() {
    let tasks = vec![
        fixture::task(20, 1),
        fixture::task(20, 2),
        fixture::task(20, 3),
    ];
    let text = record(tasks, false);
    assert_eq!(text.len(), 1);
    assert!(
        text[0].starts_with("JobId=20 ArrayJobId=20 ArrayTaskId=1-3 JobName="),
        "{}",
        text[0]
    );
    assert!(text[0].contains("JobState=PENDING"));
    assert!(text[0].contains("NodeList=\n"));
    assert!(text[0].contains("AllocTRES=(null)"));
}

#[test]
fn a_node_record_keeps_the_keys_scripts_read() {
    let node = node_fixture::node(0, 4);
    let people = People::default();
    let lines = show::node(
        &node,
        &ClusterView::default(),
        &["main", "debug"],
        false,
        &people,
    );
    let text = lines.join(" ");
    for part in [
        "CPUAlloc=4 CPUEfctv=16 CPUTot=16 ",
        "RealMemory=32768 AllocMem=",
        "State=MIXED ThreadsPerCore=2 ",
        "Partitions=main,debug  BootTime=",
        "CfgTRES=cpu=16,mem=32G,billing=16",
        "AllocTRES=cpu=4,",
    ] {
        assert!(text.contains(part), "{part:?} in\n{text}");
    }
    let idle = show::node(
        &node_fixture::node(0, 0),
        &ClusterView::default(),
        &[],
        false,
        &people,
    );
    assert!(idle.contains(&"AllocTRES=".to_owned()), "{idle:?}");
}

#[test]
fn what_a_node_cannot_enforce_is_an_extra_line() {
    let mut node = node_fixture::node(0, 0);
    let people = People::default();
    let mut hardware = node.hardware.as_deref().unwrap().clone();
    hardware.enforcement.memory = true;
    hardware.enforcement.cores = false;
    hardware.enforcement.cpu_time = true;
    hardware.enforcement.devices = false;
    node.hardware = Some(std::sync::Arc::new(hardware));
    let lines = show::node(&node, &ClusterView::default(), &[], false, &people);
    assert_eq!(lines.last().unwrap(), "NotEnforced=cores,devices");
}

#[test]
fn keywords_may_be_shortened_but_not_into_each_other() {
    let is = |word| keyword(COMMANDS, word);
    assert_eq!(is("sh"), Some("show"));
    assert_eq!(is("HOLD"), Some("hold"));
    assert_eq!(is("holdu"), Some("holdu"));
    assert_eq!(is("requeue"), Some("requeue"));
    assert_eq!(is("requeueh"), Some("requeuehold"));
    assert_eq!(is("res"), Some("resume"));
    assert_eq!(is("rel"), Some("release"));
    assert_eq!(is("re"), None);
    assert_eq!(is("frobnicate"), None);
    let entity = |word| keyword(ENTITIES, word);
    assert_eq!(entity("job"), Some("jobs"));
    assert_eq!(entity("JobId"), Some("jobid"));
    assert_eq!(entity("node"), Some("nodes"));
    assert_eq!(entity("part"), Some("partitions"));
    assert_eq!(entity("hostlist"), Some("hostlist"));
    assert_eq!(entity("hostlists"), Some("hostlistsorted"));
    assert_eq!(entity("s"), None);
}

#[test]
fn typed_lines_keep_quoted_blanks() {
    let split = words("update  NodeName=n1 Reason=\"bad disk\" State='DRAIN' x=''");
    assert_eq!(
        split,
        owned(&[
            "update",
            "NodeName=n1",
            "Reason=bad disk",
            "State=DRAIN",
            "x="
        ])
    );
}

#[test]
fn requeue_options_accept_state_incomplete_and_reject_other_states() {
    let args = owned(&["state=Incomplete", "42"]);
    assert_eq!(requeue_options("requeue", &args), Ok((true, &args[1..])));
    let upper = owned(&["STATE=INCOMPLETE", "42"]);
    assert_eq!(
        requeue_options("requeuehold", &upper),
        Ok((true, &upper[1..]))
    );
    let bare = owned(&["incomplete", "42"]);
    assert_eq!(requeue_options("requeue", &bare), Ok((true, &bare[1..])));
    let plain = owned(&["42"]);
    assert_eq!(requeue_options("requeue", &plain), Ok((false, &plain[..])));
    let special = owned(&["state=SpecialExit", "42"]);
    assert_eq!(
        requeue_options("requeue", &special),
        Err(
            "scontrol: error: state=SpecialExit: unsupported state filter (only state=Incomplete is supported)"
                .into()
        )
    );
    let empty = owned(&["state=", "42"]);
    assert_eq!(
        requeue_options("requeue", &empty),
        Err(
            "scontrol: error: state=: unsupported state filter (only state=Incomplete is supported)"
                .into()
        )
    );
    let mixed = owned(&["state=Incomplete", "state=SpecialExit", "42"]);
    assert!(requeue_options("requeue", &mixed).is_err());
    let hold = owned(&["state=Incomplete", "42"]);
    assert_eq!(requeue_options("hold", &hold), Ok((false, &hold[..])));
}

#[test]
fn job_lists_name_jobs_tasks_and_ranges() {
    let show =
        |item| selections(item).map(|s| s.iter().map(ToString::to_string).collect::<Vec<_>>());
    assert_eq!(show("12"), Some(owned(&["12"])));
    assert_eq!(show("12_3"), Some(owned(&["12_3"])));
    assert_eq!(show("12_[1-3]"), Some(owned(&["12_[1-3]"])));
    assert_eq!(show("[10-12]"), Some(owned(&["10", "11", "12"])));
    for bad in ["x", "", "0", "[a-b]", "12_"] {
        assert_eq!(show(bad), None, "{bad:?}");
    }
}

#[test]
fn update_values_become_changes() {
    let now = Time::from_secs(NOW);
    let hour = Span::from_mins(60);
    let made = |word: &str| {
        let (key, value) = word.split_once('=').unwrap();
        let pair = Pair {
            key: key.to_ascii_lowercase(),
            value,
            word,
        };
        change(&pair, hour, now)
    };
    let limit = |minutes| Ok(JobChange::Limit(Span::from_mins(minutes)));
    assert_eq!(made("TimeLimit=30"), limit(30));
    assert_eq!(made("TimeLimit=+30"), limit(90));
    assert_eq!(made("TimeLimit+=30"), limit(90));
    assert_eq!(made("TimeLimit+=0s"), limit(60));
    assert_eq!(made("TimeLimit-=.5h"), limit(30));
    assert_eq!(made("TimeLimit=-15"), limit(45));
    assert_eq!(made("TimeLimit-=600"), limit(0));
    assert_eq!(made("TimeLimit=-1"), Ok(JobChange::Limit(Span::UNLIMITED)));
    assert_eq!(made("Deadline=0"), Ok(JobChange::Deadline(None)));
    assert_eq!(
        made("Deadline=now+2hours"),
        Ok(JobChange::Deadline(Some(now + Span::from_mins(120))))
    );
    assert!(made("Deadline=bad").is_err());
    assert_eq!(made("Priority=7"), Ok(JobChange::Priority(7)));
    assert_eq!(made("Nice=-5"), Ok(JobChange::Nice(-5)));
    assert_eq!(made("Name=a b"), Ok(JobChange::Name("a b".into())));
    assert_eq!(made("Comment="), Ok(JobChange::Comment(None)));
    assert_eq!(made("Dependency=0"), Ok(JobChange::Dependency(None)));
    assert_eq!(made("Requeue=0"), Ok(JobChange::Requeue(false)));
    assert_eq!(made("ArrayTaskThrottle=4"), Ok(JobChange::Throttle(4)));
    assert_eq!(
        made("Partition=a,b"),
        Ok(JobChange::Partitions(owned(&["a", "b"])))
    );
    assert_eq!(made("QOS=high"), Ok(JobChange::Qos("high".into())));
    assert_eq!(
        made("NumNodes=2"),
        Ok(JobChange::NumNodes {
            min: 2,
            max: Some(2),
        })
    );
    assert_eq!(
        made("Nodes=1-3"),
        Ok(JobChange::NumNodes {
            min: 1,
            max: Some(3),
        })
    );
    assert_eq!(
        made("NumNodes=0"),
        Ok(JobChange::NumNodes {
            min: 0,
            max: Some(0),
        })
    );
    assert_eq!(
        made("NumNodes=ALL"),
        Ok(JobChange::NumNodes {
            min: u32::MAX,
            max: Some(u32::MAX),
        })
    );
    assert!(made("NumNodes=3-2").is_err());
    assert!(made("NumNodes=abc").is_err());
    assert_eq!(
        made("Account=sci"),
        Ok(JobChange::Account {
            name: "sci".into(),
            assoc: 0,
        })
    );
    assert_eq!(
        made("WCKey=w"),
        Err("Update of this parameter is not supported: WCKey=w\nRequest aborted".into())
    );
    assert!(made("Priority=high").is_err());
}

#[test]
fn a_partition_record_has_slurms_lines() {
    let view = ClusterView {
        name: "test".into(),
        nodes: vec![node_fixture::node(0, 0)],
        partitions: fixture::config().partitions,
        ..Default::default()
    };
    let people = People::default();
    let lines = show::partition(&view.partitions[0], &view, &people);
    assert_eq!(lines[0], "PartitionName=main");
    assert!(
        lines.contains(&"DefMemPerCPU=1024 MaxMemPerNode=UNLIMITED".to_owned()),
        "{lines:?}"
    );
    assert!(
        lines.contains(&"State=UP TotalCPUs=16 TotalNodes=1 SelectTypeParameters=NONE".to_owned()),
        "{lines:?}"
    );
}

#[test]
fn undo_window_is_shown_only_if_the_controller_set_one() {
    let mut config = fixture::config();
    let at = Time::from_secs(NOW);
    assert!(!show::config(&config, "head", at, at).contains("UndoWindow"));
    for secs in [0, 30] {
        config.params.undo_window = Some(Span::from_secs(secs));
        let text = show::config(&config, "head", at, at);
        assert!(text.contains(&format!("UndoWindow              = {secs} sec\n")));
    }
}

#[test]
fn the_configuration_is_listed_under_slurms_names() {
    let config = fixture::config();
    let at = Time::from_secs(NOW);
    let text = show::config(&config, "head", at, at);
    assert!(text.starts_with("Configuration data as of "), "{text}");
    assert!(
        text.contains("\nClusterName             = test\n"),
        "{text}"
    );
    assert!(
        text.contains("\nJobAcctGatherType       = jobacct_gather/linux\n"),
        "{text}"
    );
    assert!(
        text.ends_with("\nSlurmctld(primary) at head is UP\n"),
        "{text}"
    );
}

#[test]
fn gpus_show_on_their_jobs_and_nodes() {
    let state = GpuState {
        mem_mb: 40_960,
        used_mb: 8192,
        owners: 30,
        guests: 0,
        quiet: false,
        temp: 61,
        slowed: true,
        clock_mhz: 0,
    };
    let mut job = fixture::job(7, JobState::Running);
    fixture::start(&mut job, 1, NOW - 90);
    let mut node = node_fixture::node(1, 4);
    node.gpus = Some(Box::new(GpuReport {
        devices: vec![Some(state)],
        runs: vec![GpuUse {
            run: job.run(),
            memory: vec![GpuMem {
                device: 0,
                used_mb: 2048,
                peak_mb: 4096,
            }],
            busy: 25,
            idle: Span::from_secs(0),
            frozen: false,
        }],
    }));
    let people = People::default();
    let lines = show::node(&node, &ClusterView::default(), &[], false, &people);
    let line = "GpuIndex=0 GpuBusy=30% GpuGuestBusy=0% GpuMem=8G/40G GpuTemp=61C GpuSlowed=Yes";
    assert!(lines.contains(&line.to_owned()), "{lines:?}");
    let cluster = ClusterView {
        nodes: vec![node],
        ..Default::default()
    };
    assert_eq!(
        show::gpu_line(&job, &cluster).as_deref(),
        Some("GpuBusy=25% GpuMem=2G GpuMemPeak=4G GpuIdle=00:00:00")
    );
    assert_eq!(
        show::gpu_line(&fixture::job(9, JobState::Pending), &cluster),
        None
    );
}

#[test]
fn a_partition_shows_what_purr_conf_adds_to_it() {
    let mut partition = fixture::config().partitions.remove(0);
    let view = ClusterView::default();
    let people = People::default();
    let plain = show::partition(&partition, &view, &people);
    assert!(
        plain.iter().any(|l| l.contains(" GraceTime=0 ")),
        "{plain:?}"
    );
    assert!(plain.last().unwrap().starts_with("TRES="));
    partition.sharing.grace = Span::from_secs(45);
    partition.sharing.spare = true;
    partition.sharing.idle_end = Some(Span::from_mins(120));
    let lines = show::partition(&partition, &view, &people);
    assert!(
        lines.iter().any(|l| l.contains(" GraceTime=45 ")),
        "{lines:?}"
    );
    assert_eq!(lines.last().unwrap(), "Spare=YES IdleGpuEnd=02:00:00");
}

#[test]
fn reservations_show_in_the_records_of_jobs_nodes_and_partitions() {
    let mut job = fixture::job(3, JobState::Pending);
    std::sync::Arc::make_mut(&mut job.spec).res.reservation = Some("course".into());
    let text = record(vec![job], false).remove(0);
    assert!(
        text.contains("\n   Reservation=course\n   OverSubscribe="),
        "{text}"
    );
    let mut view = node_fixture::cluster();
    view.reservations.push(purr_core::reserve::Reservation {
        name: "course".into(),
        period: purr_core::reserve::Period {
            from: view.now,
            until: view.now + Span::from_mins(60),
            every: None,
        },
        nodes: vec!["n2".into()],
        maintenance: true,
        ..Default::default()
    });
    let people = People::default();
    let lines = show::node(&view.nodes[1], &view, &[], false, &people);
    let text = lines.join("\n");
    assert!(text.contains("State=IDLE+MAINTENANCE+RESERVED "), "{text}");
    assert!(
        lines.contains(&"ReservationName=course".to_owned()),
        "{text}"
    );
    let other = show::node(&view.nodes[0], &view, &[], false, &people);
    assert!(!other.join(" ").contains("Reservation"), "{other:?}");
    let mut partition = fixture::config().partitions.remove(0);
    let line = |p: &_| show::partition(p, &view, &people).join(" ");
    assert!(line(&partition).contains(" ReqResv=NO "));
    partition.require_reservation = true;
    assert!(line(&partition).contains(" ReqResv=YES "));
}

#[test]
fn daemons_and_aliases_entities_resolve_without_collision() {
    assert_eq!(keyword(ENTITIES, "daemons"), Some("daemons"));
    assert_eq!(keyword(ENTITIES, "da"), Some("daemons"));
    assert_eq!(keyword(ENTITIES, "aliases"), Some("aliases"));
    assert_eq!(keyword(ENTITIES, "al"), Some("aliases"));
    assert_eq!(keyword(ENTITIES, "assoc_mgr"), Some("assoc_mgr"));
}
