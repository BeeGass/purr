//! What people ask for: job descriptions, changes and requests, mostly about jobs that exist
//! and are theirs.

use purr_core::budget::Demand;
use purr_core::cluster::PartitionState;
use purr_core::ids::JobId;
use purr_core::job::{Exit, JobState};
use purr_core::msg::{JobChange, JobSel, NodeTarget, Request, SignalScope};
use purr_core::outcome::{Condition, Op};
use purr_core::spec::{
    ArraySpec, Constraint, DepJob, DepTerm, Dependency, GresReq, JobKind, JobSpec, MemReq, Per,
    Resources, TaskRange,
};
use purr_core::time::Span;

use super::{ROOT, USERS};
use crate::network;
use crate::world::World;

impl World<'_> {
    /// A job id that exists, mostly.
    pub(in crate::world) fn some_job(&mut self) -> JobId {
        let known = self.disk.state.next_job.max(2);
        if self.rng.percent(50) {
            // Favour recent jobs, which are the ones still alive.
            let back = self.rng.below(12) as u32;
            return JobId(known.saturating_sub(1 + back).max(1));
        }
        JobId(1 + self.rng.below(u64::from(known) + 2) as u32)
    }

    /// Jobs in some state, so that requests often apply.
    fn job_in(&mut self, wanted: &[JobState]) -> JobId {
        let found: Vec<JobId> = (self.disk.state.jobs.iter())
            .filter(|j| wanted.contains(&j.state))
            .map(|j| j.id)
            .collect();
        match self.rng.pick(&found) {
            Some(id) if self.rng.percent(80) => *id,
            _ => self.some_job(),
        }
    }

    fn selection(&mut self, job: JobId) -> JobSel {
        let tasks = self.rng.percent(10).then(|| {
            let first = self.rng.below(3) as u32;
            vec![TaskRange {
                first,
                last: first + self.rng.below(3) as u32,
                step: 1,
            }]
        });
        JobSel { job, tasks }
    }

    /// The owner of a job most of the time, somebody else or an operator otherwise.
    fn who(&mut self, job: JobId) -> u32 {
        let owner = self.disk.state.jobs.get(job).map(|j| j.spec.cred.uid);
        match self.rng.weighted(&[75, 15, 10]) {
            0 => owner.unwrap_or(USERS[0]),
            1 => ROOT,
            _ => *self.rng.pick(&USERS).unwrap_or(&USERS[0]),
        }
    }

    pub(super) fn request(&mut self) -> (u32, Request) {
        use JobState::{Cancelled, Completed, Failed, Pending, Running, Suspended};
        let alive = [Pending, Running, Suspended];
        match self.rng.weighted(&[20, 7, 8, 9, 9, 18, 9, 4, 3, 3, 2, 8]) {
            // What was cancelled, or what was cancelled last.
            11 => {
                let job = self.job_in(&[Cancelled]);
                let uid = self.who(job);
                let jobs = if self.rng.percent(30) {
                    Vec::new()
                } else {
                    vec![self.selection(job)]
                };
                (uid, Request::Undo(jobs))
            }
            0 => {
                let job = self.job_in(&alive);
                let uid = self.who(job);
                let signal = *self
                    .rng
                    .pick(&[None, None, None, Some(9), Some(10), Some(15)])
                    .unwrap_or(&None);
                let scope = *self
                    .rng
                    .pick(&[SignalScope::Steps, SignalScope::Full, SignalScope::Batch])
                    .unwrap_or(&SignalScope::Steps);
                let jobs = vec![self.selection(job)];
                (
                    uid,
                    Request::Cancel {
                        jobs,
                        signal,
                        scope,
                    },
                )
            }
            1 => {
                let job = self.job_in(&alive);
                let uid = self.who(job);
                let jobs = vec![self.selection(job)];
                let as_user = self.rng.percent(50);
                (uid, Request::Hold { jobs, as_user })
            }
            2 => {
                let job = self.job_in(&[Pending]);
                let uid = self.who(job);
                (uid, Request::Release(vec![self.selection(job)]))
            }
            3 => {
                let job = self.job_in(&[Running, Suspended, Completed, Failed]);
                let uid = self.who(job);
                let jobs = vec![self.selection(job)];
                let hold = self.rng.percent(25);
                let incomplete = self.rng.percent(25);
                (
                    uid,
                    Request::Requeue {
                        jobs,
                        hold,
                        incomplete,
                    },
                )
            }
            4 => {
                let on = self.rng.percent(55);
                let state = if on { Running } else { Suspended };
                let job = self.job_in(&[state]);
                let jobs = vec![self.selection(job)];
                (ROOT, Request::Suspend { jobs, on })
            }
            5 => {
                let job = self.job_in(&alive);
                let uid = self.who(job);
                let jobs = self.selection(job);
                let changes = vec![self.change(job)];
                (uid, Request::Update { jobs, changes })
            }
            6 => {
                let n = self.rng.below(self.nodes.len() as u64 + 1) as usize;
                let state = *self
                    .rng
                    .pick(&[
                        Some(NodeTarget::Drain),
                        Some(NodeTarget::Down),
                        Some(NodeTarget::Resume),
                        Some(NodeTarget::Resume),
                        None,
                    ])
                    .unwrap_or(&None);
                let reason = self.rng.percent(90).then(|| "because".to_owned());
                let nodes = vec![format!("n{n}")];
                (
                    ROOT,
                    Request::UpdateNode {
                        nodes,
                        state,
                        reason,
                    },
                )
            }
            7 => {
                let name = if self.setup.guests && self.rng.percent(30) {
                    *self.rng.pick(&["spare", "lend"]).unwrap_or(&"spare")
                } else if self.rng.percent(80) {
                    "main"
                } else {
                    "debug"
                };
                let state = *self
                    .rng
                    .pick(&[
                        PartitionState::Up,
                        PartitionState::Up,
                        PartitionState::Up,
                        PartitionState::Down,
                        PartitionState::Drain,
                        PartitionState::Inactive,
                    ])
                    .unwrap_or(&PartitionState::Up);
                let name = name.to_owned();
                (ROOT, Request::UpdatePartition { name, state })
            }
            8 => {
                let job = self.job_in(&alive);
                let uid = self.who(job);
                (uid, Request::Reattach(job))
            }
            9 => {
                let job = self.job_in(&alive);
                let uid = self.who(job);
                let exit = Exit::default();
                self.released.entry(job).or_default().push(exit);
                (uid, Request::Relinquish { job, exit })
            }
            _ => {
                let spec = self.spec(JobKind::Batch);
                (USERS[0], Request::TestSubmit(Box::new(spec)))
            }
        }
    }

    fn change(&mut self, job: JobId) -> JobChange {
        if self.setup.reservations && self.rng.percent(12) {
            return self.reservation_change();
        }
        if self.setup.accounting && self.rng.percent(12) {
            return self.bill_anew();
        }
        if self.setup.networked && self.rng.percent(6) {
            let wait = Some(Span(self.rng.range(0, 60_000)));
            let most = 1 + self.rng.below(2) as u32;
            return JobChange::Switches(self.rng.percent(80).then_some((most, wait)));
        }
        if !self.setup.licenses.is_empty() && self.rng.percent(10) {
            let request = self.license_request(100);
            return JobChange::Licenses(request.filter(|_| self.rng.percent(85)));
        }
        match self.rng.weighted(&[25, 8, 6, 14, 3, 6, 8, 8, 6, 10, 14]) {
            0 => JobChange::Limit(Span(self.rng.range(1, 1_200) * 1000)),
            1 => JobChange::Priority(self.rng.below(2_000_000) as u32),
            2 => JobChange::Nice(self.rng.range(-100, 100) as i32),
            3 => JobChange::Name(self.name()),
            4 => JobChange::Comment(Some("noted".into())),
            5 => JobChange::Begin(self.now + Span(self.rng.range(0, 60_000))),
            6 => JobChange::Dependency(self.dependency(job)),
            7 => JobChange::Partitions(self.partitions()),
            8 => JobChange::Requeue(self.rng.percent(50)),
            10 => JobChange::Outcome(vec![self.found()]),
            _ => JobChange::Throttle(self.rng.below(4) as u32),
        }
    }

    /// Some licences, as a user writes them: sometimes too many or one that there is not.
    fn license_request(&mut self, percent: u64) -> Option<String> {
        if self.setup.licenses.is_empty() || !self.rng.percent(percent) {
            return None;
        }
        let names: Vec<String> = self.setup.licenses.iter().map(|l| l.0.clone()).collect();
        let items: Vec<String> = (0..=self.rng.weighted(&[7, 3]))
            .map(|_| {
                let name = match self.rng.pick(&names) {
                    Some(name) if self.rng.percent(97) => name.clone(),
                    _ => "nosuch".into(),
                };
                let count = self.rng.weighted(&[1, 12, 4, 1]);
                format!("{name}:{count}")
            })
            .collect();
        let between = if self.rng.percent(25) { "|" } else { "," };
        Some(items.join(between))
    }

    fn name(&mut self) -> String {
        (*self.rng.pick(&["a", "b", "job"]).unwrap_or(&"job")).to_owned()
    }

    fn partitions(&mut self) -> Vec<String> {
        if self.setup.scopes && self.rng.percent(20) {
            return vec!["agents".to_owned()];
        }
        // "kept" is there only in some histories that have reservations.
        if self.setup.reservations && self.rng.percent(10) {
            let list: &[&str] = match self.rng.below(3) {
                0 => &["kept"],
                1 => &["kept", "main"],
                _ => &["main", "debug"],
            };
            return list.iter().map(|p| (*p).to_owned()).collect();
        }
        if self.setup.guests && self.rng.percent(55) {
            let list: &[&str] = match self.rng.weighted(&[55, 30, 10, 5]) {
                0 => &["spare"],
                1 => &["lend"],
                2 => &["main"],
                _ => &["spare", "main"],
            };
            return list.iter().map(|p| (*p).to_owned()).collect();
        }
        let list: &[&str] = match self.rng.weighted(&[75, 12, 10, 3]) {
            0 => &[],
            1 => &["debug"],
            2 => &["debug", "main"],
            _ => &["nowhere"],
        };
        list.iter().map(|p| (*p).to_owned()).collect()
    }

    /// Conditions on jobs older than `than`.
    fn dependency(&mut self, than: JobId) -> Option<Dependency> {
        if self.rng.percent(10) {
            return None;
        }
        let terms = (0..=self.rng.below(2))
            .map(|_| {
                let back = 1 + self.rng.below(5) as u32;
                let t = DepJob {
                    job: JobId(than.0.saturating_sub(back).max(1)),
                    task: self.rng.percent(10).then(|| self.rng.below(3) as u32),
                };
                match self.rng.below(7) {
                    0 => DepTerm::After(t, Span(self.rng.range(0, 10_000))),
                    1 => DepTerm::AfterAny(t),
                    2 => DepTerm::AfterOk(t),
                    3 => DepTerm::AfterNotOk(t),
                    4 => DepTerm::AfterCorr(t),
                    5 => DepTerm::AfterIf(t, vec![self.condition()]),
                    _ => DepTerm::Singleton,
                }
            })
            .collect();
        Some(Dependency {
            all: self.rng.percent(75),
            terms,
        })
    }

    /// A name a job may record a value for, and one of the values.
    fn found(&mut self) -> (String, String) {
        let key = *self.rng.pick(&["loss", "acc"]).unwrap_or(&"loss");
        let value = *self.rng.pick(&["0", "1", "2", ""]).unwrap_or(&"1");
        (key.to_owned(), value.to_owned())
    }

    /// Something to ask of an outcome.
    pub(in crate::world) fn condition(&mut self) -> Condition {
        let ops = [Op::Lt, Op::Le, Op::Gt, Op::Ge, Op::Eq, Op::Ne];
        let op = *self.rng.pick(&ops).unwrap_or(&Op::Eq);
        let key = *self.rng.pick(&["loss", "acc"]).unwrap_or(&"loss");
        Condition {
            key: key.to_owned(),
            op,
            value: "1".to_owned(),
        }
    }

    /// Features a job may ask its nodes for. Some ask for what no node has together.
    fn constraint(&mut self) -> Constraint {
        let has = |name: &str| Constraint::Has(name.into());
        let not = |name: &str| Constraint::Not(Box::new(has(name)));
        let count = |name: &str, n: u32| Constraint::Count(Box::new(has(name)), n);
        match self.rng.below(9) {
            0 => has("alpha"),
            1 => has("beta"),
            2 => not("alpha"),
            3 => Constraint::All(vec![has("alpha"), has("beta")]),
            4 => Constraint::Any(vec![has("beta"), not("alpha")]),
            5 => count("alpha", 1),
            6 => count("beta", 1 + self.rng.below(2) as u32),
            7 => Constraint::All(vec![count("alpha", 1), count("beta", 1)]),
            _ => Constraint::OneOf(vec![has("alpha"), has("beta")]),
        }
    }

    /// What a user types.
    pub(in crate::world) fn spec(&mut self, kind: JobKind) -> JobSpec {
        let nodes = self.nodes.len() as u32;
        let min_nodes = 1 + self.rng.weighted(&[85, 12, 3]) as u32;
        let min_nodes = min_nodes.min(nodes + 1);
        let ntasks = if self.rng.percent(80) {
            min_nodes
        } else {
            min_nodes + self.rng.below(4) as u32
        };
        let cpus = *self
            .rng
            .pick(&[1, 1, 1, 2, 2, 4, 8, 16, 32, 33])
            .unwrap_or(&1);
        let mem = match self.rng.weighted(&[40, 40, 20]) {
            0 => None,
            1 => Some(MemReq::PerNode(self.rng.range(100, 40_000) as u64)),
            _ => Some(MemReq::PerCpu(self.rng.range(100, 3_000) as u64)),
        };
        let mut gres = Vec::new();
        if self.rng.percent(30) {
            let (kind, count) = match self.rng.weighted(&[35, 50, 15]) {
                0 => ("gpu", 1 + self.rng.below(2) as u32),
                1 => ("shard", self.rng.range(1, 96) as u32),
                _ => ("lic", 1 + self.rng.below(2) as u32),
            };
            gres.push(GresReq {
                kind: kind.into(),
                model: None,
                count,
                per: Per::Node,
            });
        }
        let exclusive = self.rng.percent(3);
        let one_thread = self.rng.percent(5);
        let pick_node = |w: &mut Self| {
            let n = w.rng.below(u64::from(nodes));
            vec![format!("n{n}")]
        };
        let nodelist = if self.rng.percent(3) {
            pick_node(self)
        } else {
            Vec::new()
        };
        let exclude = if self.rng.percent(3) {
            pick_node(self)
        } else {
            Vec::new()
        };
        let constraint = self.rng.percent(6).then(|| self.constraint());
        let reservation =
            (self.setup.reservations && self.rng.percent(25)).then(|| self.some_reservation());
        let res = Resources {
            min_nodes,
            max_nodes: self.rng.percent(80).then_some(min_nodes),
            ntasks: Some(ntasks),
            ntasks_per_node: None,
            cpus_per_task: Some(cpus),
            one_thread_per_core: one_thread,
            mem,
            gres,
            exclusive,
            constraint,
            nodelist,
            exclude,
            reservation,
            extras: None,
        };
        let mut res = res;
        if !self.config.params.budgets.is_empty() && self.rng.percent(45) {
            let rates = Demand {
                watts: 50 * self.rng.below(10) as u32,
                io_mibps: 10 * self.rng.below(8) as u32,
                network_mbps: 50 * self.rng.below(7) as u32,
                metadata_ops: 20 * self.rng.below(16) as u32,
                nvme_mib: 256 * self.rng.below(12) as u32,
            };
            res.set_extras(|e| e.budget = rates);
        }
        let licenses = self.license_request(30);
        let prefer = self.rng.percent(5).then(|| self.constraint());
        res.set_extras(|extras| (extras.licenses, extras.prefer) = (licenses, prefer));
        res.set_extras(|extras| network::placement(&mut self.rng, extras));
        let array = (kind == JobKind::Batch && self.rng.percent(12)).then(|| {
            let first = self.rng.below(2) as u32;
            let step = 1 + self.rng.below(2) as u32;
            let last = first + step * self.rng.below(4) as u32;
            let max_running = self.rng.percent(40).then(|| 1 + self.rng.below(3) as u32);
            ArraySpec {
                ranges: vec![TaskRange { first, last, step }],
                max_running,
            }
        });
        let next = JobId(self.disk.state.next_job);
        let dependency = self
            .rng
            .percent(18)
            .then(|| self.dependency(next))
            .flatten();
        let partitions = self.partitions();
        let limit = match self.rng.weighted(&[20, 75, 5]) {
            _ if partitions == ["lend"] && self.rng.percent(50) => Some(Span::from_mins(20)),
            0 => None,
            1 => Some(Span(self.rng.range(1, 600) * 1000)),
            _ => Some(Span(self.rng.range(1, 5) * 60_000)),
        };
        let mut spec = JobSpec {
            kind,
            name: self.name(),
            partitions,
            res,
            limit,
            array,
            dependency,
            begin: self
                .rng
                .percent(5)
                .then(|| self.now + Span(self.rng.range(0, 60_000))),
            hold: self.rng.percent(5),
            nice: *self.rng.pick(&[0, 0, 0, 0, 100, -100]).unwrap_or(&0),
            requeue: *self
                .rng
                .pick(&[None, None, None, None, Some(true), Some(false)])
                .unwrap_or(&None),
            kill_on_invalid_dep: *self
                .rng
                .pick(&[None, None, Some(true), Some(false)])
                .unwrap_or(&None),
            ..JobSpec::default()
        };
        spec.tasks.kill_on_bad_exit = self.rng.percent(50);
        if self.setup.accounting {
            self.bill_to(&mut spec);
        }
        spec
    }
}
