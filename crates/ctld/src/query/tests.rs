//! Jobs still in memory are filtered as the store filters its records.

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
