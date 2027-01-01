//! Jobs still in memory are filtered as the store filters its records.

#[path = "../../../../proof/accounting_cases.rs"]
mod lean;

use purr_core::event::{Event, NameKind};
use purr_core::ids::{PartIdx, Run};
use purr_core::job::{Exit, JobState, Reason};
use purr_core::machine::Caller;
use purr_core::msg::JobSel;
use purr_core::spec::{Cred, JobSpec, TaskRange};
use purr_core::time::Span;
use purr_store::Store;

use super::*;

/// Jobs of two users in two partitions, some of them array tasks, some over.
fn some_jobs() -> State {
    let mut st = State::default();
    let parts = vec!["main".to_owned(), "gpu".to_owned()];
    st.apply(&Event::Named(NameKind::Partition, parts)).unwrap();
    let mut next = 1;
    for i in 0..12_u32 {
        let spec = JobSpec {
            name: ["train", "eval", "sweep"][i as usize % 3].into(),
            cred: Cred {
                uid: 100 + i % 2,
                ..Cred::default()
            },
            ..JobSpec::default()
        };
        let tasks = if i % 4 == 3 {
            vec![1, 3, 5]
        } else {
            Vec::new()
        };
        let count = tasks.len().max(1) as u32;
        let event = Event::Submitted {
            first: JobId(next),
            spec: Arc::new(spec),
            tasks,
            parts: vec![PartIdx((i % 5 == 0).into())],
            limit: Span::from_mins(1),
            priority: 1,
            at: Time::from_secs(i64::from(i) * 10),
        };
        st.apply(&event).unwrap();
        for id in next..next + count {
            if id % 3 == 0 {
                continue;
            }
            let event = Event::Finished {
                run: Run {
                    job: JobId(id),
                    attempt: 0,
                },
                state: JobState::Completed,
                exit: Exit::default(),
                reason: Reason::None,
                by: None,
                at: Time::from_secs(i64::from(id) * 10),
            };
            st.apply(&event).unwrap();
        }
        next += count;
    }
    st
}

#[test]
fn accounting_contract_history_window() -> std::io::Result<()> {
    let mut state = some_jobs();
    let job = state.jobs.get_mut(JobId(3)).unwrap();
    assert_eq!(job.state, JobState::Pending);
    let names = Names::default();
    let submit = job.submit;
    let mut cases = Vec::new();
    for elapsed in [0, 1, 999, 1000, 1001] {
        let now = submit + Span(elapsed);
        for banked in [0, 1, 999, 1000] {
            for since in [None, Some(submit), Some(now)] {
                job.accrual = Some(Box::new(purr_core::accrual::Clock {
                    banked: Span(banked),
                    since,
                    waiting: Some(submit),
                }));
                let age = banked + since.map_or(0, |t| (now - t).0);
                for end in [submit - Span(1), submit, submit + Span(1), now + Span(1000)] {
                    let filter = HistoryFilter {
                        until: Some(end),
                        ..HistoryFilter::default()
                    };
                    let row = recorded(job, &filter, &names).then(|| job.accrued(now).secs());
                    assert_eq!(row, (submit < end).then_some(age / 1000));
                    let since = since.map_or_else(|| "-".into(), |t| t.0.to_string());
                    let question = format!(
                        "history-window {} {} {} {banked} {since}",
                        submit.0, end.0, now.0
                    );
                    cases.push((question, row.map_or_else(|| "-".into(), |n| n.to_string())));
                }
            }
        }
    }
    assert_eq!(cases.len(), 240);
    lean::compare(&cases)
}

#[test]
fn job_snapshots_detach_on_all_mutation_paths_and_old_arrays_remain_visible() {
    let mut state = some_jobs();
    let base = *state.arrays.keys().next().unwrap();
    let frozen = state.jobs.clone();
    assert!(frozen.same_snapshot(&state.jobs));
    state.jobs.get_mut(base).unwrap().reason = Reason::NodeDown;
    assert!(!frozen.same_snapshot(&state.jobs));
    assert_ne!(frozen.get(base).unwrap().reason, Reason::NodeDown);
    let sel = JobSel::job(base);
    assert!(small_selection(&state, &sel, 16));
    state.arrays.remove(&base);
    assert!(!small_selection(&state, &sel, 16));
    let prior = state.jobs.clone();
    let removed = state.jobs.remove(base).unwrap();
    assert!(!prior.same_snapshot(&state.jobs));
    assert!(!small_selection(&state, &sel, 16));
    let before_insert = state.jobs.clone();
    state.jobs.insert(Job::clone(&removed));
    assert!(!before_insert.same_snapshot(&state.jobs));
    assert!(before_insert.get(base).is_none());
}

#[test]
fn a_cluster_snapshot_counts_only_active_ranks_and_filters_each_viewers_gpu_rows() {
    use purr_core::cluster::{ClusterConfig, NodeConfig};
    use purr_core::job::{Alloc, NodeAlloc};
    use purr_core::msg::{GpuReport, GpuUse};

    let mut index = State::default();
    index
        .apply(&Event::Named(
            NameKind::Node,
            vec!["gone".into(), "a".into(), "b".into()],
        ))
        .unwrap();
    let cfg = ClusterConfig {
        nodes: vec![
            NodeConfig::simple("a", 4, 1, 4096),
            NodeConfig::simple("b", 4, 1, 4096),
        ],
        ..ClusterConfig::default()
    };
    let core = Core::new(cfg, index, Time(10));
    let mut raw = inventory(&core, Time(10));
    assert_eq!(raw.nodes[0].node, NodeIdx(1));
    let mut state = some_jobs();
    let job = state.jobs.get_mut(JobId(1)).unwrap();
    let owner = job.spec.cred.clone();
    Arc::make_mut(&mut job.spec).scope = Some("private".into());
    job.state = JobState::Running;
    job.end = None;
    job.active.insert(1);
    job.alloc = Some(Arc::new(Alloc {
        nodes: [1, 2]
            .into_iter()
            .map(|id| NodeAlloc {
                node: NodeIdx(id),
                cpus: 2,
                mem_mb: 2048,
                ..NodeAlloc::default()
            })
            .collect(),
        licenses: vec![("tool".into(), 2)],
        ..Alloc::default()
    }));
    raw.licenses.push(LicenseView {
        name: "tool".into(),
        total: 3,
        ..LicenseView::default()
    });
    raw.nodes[1].gpus = Some(Box::new(GpuReport {
        devices: vec![],
        runs: [1, 2]
            .into_iter()
            .map(|id| GpuUse {
                run: Run {
                    job: JobId(id),
                    attempt: 0,
                },
                memory: vec![],
                busy: 20,
                idle: Span(0),
                frozen: false,
            })
            .collect(),
    }));
    for (scope, visible) in [
        (Some("private".into()), 1),
        (Some("other".into()), 0),
        (None, 2),
    ] {
        let caller = Caller {
            scope,
            ..Caller::from(owner.clone())
        };
        let mut response = raw.clone();
        cluster(&mut response, &state.jobs, &Viewer::new(&caller, false));
        assert_eq!(response.nodes[0].jobs, 0);
        assert_eq!(response.nodes[0].alloc_cpus, 0);
        assert_eq!(response.nodes[1].jobs, 1);
        assert_eq!(response.nodes[1].alloc_cpus, 2);
        assert_eq!(response.nodes[1].alloc_mem_mb, 2048);
        assert_eq!(response.licenses[0].used, 2);
        assert_eq!(response.nodes[1].gpus.as_ref().unwrap().runs.len(), visible);
    }
}

fn filters() -> Vec<HistoryFilter> {
    let at = |secs| Some(Time::from_secs(secs));
    let tasks = |first, last| {
        Some(vec![TaskRange {
            first,
            last,
            step: 1,
        }])
    };
    let f = HistoryFilter::default;
    let jobs = |job, tasks| HistoryFilter {
        jobs: vec![JobSel {
            job: JobId(job),
            tasks,
        }],
        ..f()
    };
    let mut all = vec![
        f(),
        HistoryFilter {
            uids: vec![101],
            ..f()
        },
        HistoryFilter {
            names: vec!["eval".into(), "sweep".into()],
            ..f()
        },
        HistoryFilter {
            partitions: vec!["gpu".into()],
            ..f()
        },
        jobs(4, None),
        jobs(5, None),
        jobs(4, tasks(2, 3)),
        jobs(1, tasks(1, 9)),
    ];
    for secs in [0, 10, 40, 50, 110, 200, 500] {
        all.push(HistoryFilter {
            since: at(secs),
            ..f()
        });
        all.push(HistoryFilter {
            until: at(secs),
            ..f()
        });
    }
    all
}

/// Jobs still in memory must be picked by the same rules as the stored records.
#[test]
fn memory_is_filtered_as_the_store_filters_its_records() {
    let st = some_jobs();
    let names = Names {
        partitions: Arc::new(st.part_names.clone()),
        ..Names::default()
    };
    let dir = tempfile::tempdir().unwrap();
    let options = purr_store::Options::default();
    let (mut store, _) = Store::open(dir.path(), options, || {}).unwrap();
    for job in st.jobs.iter() {
        store.append_history(job);
    }
    let ticket = store.commit();
    while store.durable() < ticket {
        std::thread::yield_now();
    }
    let history = store.history();
    for filter in filters() {
        let stored: Vec<JobId> = history
            .query(&filter, &names)
            .unwrap()
            .iter()
            .map(|j| j.id)
            .collect();
        let memory: Vec<JobId> = st
            .jobs
            .iter()
            .filter(|j| recorded(j, &filter, &names))
            .map(|j| j.id)
            .collect();
        assert_eq!(memory, stored, "{filter:?}");
    }
}

#[test]
fn a_guest_is_told_who_the_users_are() {
    let mut st = State::default();
    let submitted = Event::Submitted {
        first: JobId(1),
        spec: Arc::new(JobSpec::default()),
        tasks: Vec::new(),
        parts: Vec::new(),
        limit: Span::from_mins(1),
        priority: 1,
        at: Time(0),
    };
    st.apply(&submitted).unwrap();
    let told = |guest| {
        let caller = Caller {
            guest,
            ..Cred::default().into()
        };
        users(st.jobs.iter(), &Viewer::new(&caller, false))
    };
    assert_eq!(told(true), [(0, "root".to_owned())]);
    assert_eq!(told(false), []);
}
