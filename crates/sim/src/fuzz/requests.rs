//! What users ask: every kind of request, job descriptions with fields pushed to the extreme,
//! and values at the edges of what they may be.

use purr_core::ids::{ConnId, JobId};
use purr_core::job::Exit;
use purr_core::machine::Caller;
use purr_core::msg::{JobChange, JobSel, Request, ReserveSpec, SignalScope};
use purr_core::outcome::{Condition, Op};
use purr_core::scope::{Limits, Race};
use purr_core::spec::{
    ArraySpec, Constraint, Cred, DepJob, DepTerm, Dependency, GresReq, JobKind, JobSpec, MemReq,
    Per, Resources, TaskRange, WarnSignal,
};
use purr_core::time::{Span, Time};

use super::{Fuzz, MEM_MB};
use crate::network;

impl Fuzz {
    fn number(&mut self) -> u32 {
        const EDGES: [u32; 14] = [
            0,
            1,
            2,
            3,
            16,
            17,
            1000,
            1001,
            1002,
            65_536,
            1 << 20,
            1 << 31,
            u32::MAX - 1,
            u32::MAX,
        ];
        if self.rng.percent(30) {
            self.rng.below(40) as u32
        } else {
            *self.rng.pick(&EDGES).unwrap_or(&0)
        }
    }

    pub(super) fn large(&mut self) -> u64 {
        const EDGES: [u64; 9] = [
            0,
            1,
            MEM_MB,
            MEM_MB + 1,
            1 << 20,
            1 << 32,
            1 << 53,
            i64::MAX as u64,
            u64::MAX,
        ];
        if self.rng.percent(30) {
            self.rng.below(60_000)
        } else {
            *self.rng.pick(&EDGES).unwrap_or(&0)
        }
    }

    pub(super) fn span(&mut self) -> Span {
        const EDGES: [i64; 9] = [
            0,
            1,
            -1,
            86_400_000,
            -86_400_000,
            i64::MAX / 1000,
            i64::MAX - 1,
            i64::MAX,
            i64::MIN,
        ];
        Span(if self.rng.percent(30) {
            self.rng.range(0, 600_000)
        } else {
            *self.rng.pick(&EDGES).unwrap_or(&0)
        })
    }

    fn time(&mut self) -> Time {
        let now = self.now.0;
        Time(match self.rng.weighted(&[20, 20, 20, 10, 10, 10, 10]) {
            0 => now,
            1 => now + self.rng.range(0, 600_000),
            2 => now - self.rng.range(0, 600_000),
            3 => 0,
            4 => i64::MIN,
            5 => i64::MAX,
            _ => now + 100 * 365 * 86_400_000,
        })
    }

    fn text(&mut self) -> String {
        const PLAIN: [&str; 20] = [
            "",
            "a",
            "job",
            "main",
            "spare",
            "lend",
            "debug",
            "nowhere",
            "n0",
            "n[0-2]",
            "n[0-4294967295]",
            "gpu",
            "shard",
            "lic",
            "alpha",
            ".",
            "..",
            "a/b",
            "é\u{1F600}\0",
            "%j",
        ];
        match self.rng.weighted(&[80, 10, 8, 2]) {
            0 => (*self.rng.pick(&PLAIN).unwrap_or(&"a")).to_owned(),
            1 => "x".repeat(*self.rng.pick(&[64, 65, 1024]).unwrap_or(&64)),
            2 => "a,".repeat(*self.rng.pick(&[2, 100]).unwrap_or(&2)),
            _ => "y".repeat(100_000),
        }
    }

    pub(super) fn scope_path(&mut self) -> String {
        let depth = *self.rng.pick(&[1, 1, 2, 2, 3, 8, 9]).unwrap_or(&1);
        let mut names = Vec::new();
        for _ in 0..depth {
            let name = match self.rng.weighted(&[45, 45, 4, 3, 3]) {
                0 => "a".to_owned(),
                1 => "b".to_owned(),
                2 => String::new(),
                3 => "x".repeat(65),
                _ => self.text(),
            };
            names.push(name);
        }
        names.join("/")
    }

    pub(super) fn uid(&mut self) -> u32 {
        *self
            .rng
            .pick(&[1000, 1000, 1001, 1001, 1002, 0, 2000, u32::MAX])
            .unwrap_or(&1000)
    }

    pub(super) fn caller(&mut self) -> Caller {
        let uid = self.uid();
        let groups = if self.rng.percent(20) {
            vec![1001]
        } else {
            Vec::new()
        };
        let mut caller = Caller::from(Cred {
            uid,
            gid: uid,
            groups,
        });
        caller.guest = self.rng.percent(5);
        caller.scope = self.rng.percent(10).then(|| self.scope_path());
        // Now and then the host knows no name for the user.
        caller.name = (!self.rng.percent(3)).then(|| crate::login_name(uid));
        caller
    }

    /// A connection: usually a new one, sometimes one that is open already.
    pub(super) fn conn(&mut self) -> ConnId {
        if !self.conns.is_empty() && self.rng.percent(20) {
            let at = self.rng.below(self.conns.len() as u64) as usize;
            return self.conns[at];
        }
        self.next_conn += 1;
        let conn = ConnId(self.next_conn);
        if self.conns.len() < 200 {
            self.conns.push(conn);
        }
        conn
    }

    pub(super) fn job_id(&mut self) -> JobId {
        let next = self.core.state().next_job;
        let known = self.core.state().jobs.len() as u64;
        JobId(match self.rng.weighted(&[60, 10, 10, 10, 10]) {
            0 if known > 0 => {
                let at = self.rng.below(known) as usize;
                let job = self.core.state().jobs.iter().nth(at);
                job.map_or(1, |j| j.id.0)
            }
            1 => next,
            2 => next.wrapping_add(self.rng.below(5) as u32),
            3 => self.number(),
            _ => 0,
        })
    }

    fn task_range(&mut self) -> TaskRange {
        TaskRange {
            first: self.number(),
            last: self.number(),
            step: self.number(),
        }
    }

    fn selection(&mut self) -> JobSel {
        let job = self.job_id();
        let tasks = self.rng.percent(25).then(|| {
            let n = *self.rng.pick(&[0, 1, 2, 10, 2000]).unwrap_or(&1);
            (0..n).map(|_| self.task_range()).collect()
        });
        JobSel { job, tasks }
    }

    fn selections(&mut self) -> Vec<JobSel> {
        let n = *self
            .rng
            .pick(&[0, 1, 1, 1, 1, 2, 5, 50, 3000])
            .unwrap_or(&1);
        (0..n).map(|_| self.selection()).collect()
    }

    fn constraint(&mut self, depth: u32) -> Constraint {
        let kind = if depth >= 60 {
            0
        } else {
            self.rng.weighted(&[50, 20, 20, 10])
        };
        let wide = |fuzz: &mut Self| {
            let n = if depth == 0 {
                *fuzz.rng.pick(&[0, 1, 2, 500]).unwrap_or(&2)
            } else {
                fuzz.rng.below(3)
            };
            (0..n).map(|_| fuzz.constraint(depth + 1)).collect()
        };
        match kind {
            0 => Constraint::Has(self.text()),
            1 => Constraint::All(wide(self)),
            2 => Constraint::Any(wide(self)),
            _ => Constraint::Not(Box::new(self.constraint(depth + 1))),
        }
    }

    fn dep_job(&mut self) -> DepJob {
        DepJob {
            job: self.job_id(),
            task: self.rng.percent(20).then(|| self.number()),
        }
    }

    fn dependency(&mut self) -> Dependency {
        let n = *self.rng.pick(&[0, 1, 1, 2, 3, 500]).unwrap_or(&1);
        let terms = (0..n)
            .map(|_| match self.rng.weighted(&[20, 20, 20, 20, 10, 10, 10]) {
                0 => DepTerm::After(self.dep_job(), self.span()),
                1 => DepTerm::AfterAny(self.dep_job()),
                2 => DepTerm::AfterOk(self.dep_job()),
                3 => DepTerm::AfterNotOk(self.dep_job()),
                4 => DepTerm::AfterCorr(self.dep_job()),
                5 => DepTerm::AfterIf(self.dep_job(), self.conditions()),
                _ => DepTerm::Singleton,
            })
            .collect();
        Dependency {
            all: self.rng.percent(60),
            terms,
        }
    }

    fn gres(&mut self) -> GresReq {
        let kind = match self.rng.weighted(&[30, 30, 30, 10]) {
            0 => "gpu".into(),
            1 => "shard".into(),
            2 => "lic".into(),
            _ => self.text(),
        };
        GresReq {
            kind,
            model: self.rng.percent(10).then(|| self.text()),
            count: if self.rng.percent(70) {
                self.rng.below(3) as u32
            } else {
                self.number()
            },
            per: *self
                .rng
                .pick(&[Per::Node, Per::Task, Per::Job])
                .unwrap_or(&Per::Node),
        }
    }

    fn mem(&mut self) -> MemReq {
        let amount = self.large();
        match self.rng.weighted(&[40, 30, 20, 10]) {
            0 => MemReq::PerNode(amount),
            1 => MemReq::PerCpu(amount),
            2 => MemReq::PerGpu(amount),
            _ => MemReq::WholeNode,
        }
    }

    /// A job a user could well submit.
    fn plain_spec(&mut self, caller: &Caller) -> JobSpec {
        let kind = *self
            .rng
            .pick(&[JobKind::Batch, JobKind::Batch, JobKind::Run, JobKind::Alloc])
            .unwrap_or(&JobKind::Batch);
        let partitions = *self
            .rng
            .pick(&[
                &[][..],
                &[],
                &["main"],
                &["debug", "main"],
                &["spare"],
                &["spare", "main"],
                &["lend"],
                &["agents"],
                &["small"],
            ])
            .unwrap_or(&&[][..]);
        let nodes = 1 + self.rng.weighted(&[85, 10, 5]) as u32;
        let res = Resources {
            min_nodes: nodes,
            max_nodes: Some(nodes),
            ntasks: Some(nodes),
            cpus_per_task: Some(1 + self.rng.below(4) as u32),
            mem: self
                .rng
                .percent(50)
                .then(|| MemReq::PerNode(100 + self.rng.below(8_000))),
            gres: if self.rng.percent(25) {
                vec![self.gres()]
            } else {
                Vec::new()
            },
            reservation: self.rng.percent(10).then(|| self.reservation_name()),
            ..Resources::default()
        };
        let mut res = res;
        let licenses = self.rng.percent(15).then(|| self.licenses());
        res.set_extras(|extras| extras.licenses = licenses);
        res.set_extras(|extras| network::placement(&mut self.rng, extras));
        let array = (kind == JobKind::Batch && self.rng.percent(10)).then(|| ArraySpec {
            ranges: vec![TaskRange {
                first: 0,
                last: self.rng.below(5) as u32,
                step: 1,
            }],
            max_running: self.rng.percent(30).then(|| self.rng.below(3) as u32),
        });
        let dependency = self.rng.percent(10).then(|| Dependency {
            all: true,
            terms: vec![DepTerm::AfterAny(DepJob::from(self.job_id()))],
        });
        JobSpec {
            kind,
            name: (*self.rng.pick(&["a", "b", "job"]).unwrap_or(&"a")).to_owned(),
            cred: caller.cred.clone(),
            partitions: partitions.iter().map(|p| (*p).to_owned()).collect(),
            res,
            limit: self
                .rng
                .percent(70)
                .then(|| Span::from_secs(self.rng.range(1, 600))),
            array,
            dependency,
            hold: self.rng.percent(5),
            scope: self.rng.percent(30).then(|| self.scope_path()),
            key: self
                .rng
                .percent(15)
                .then(|| (*self.rng.pick(&["k1", "k2", "k3"]).unwrap_or(&"k1")).to_owned()),
            tied: kind == JobKind::Batch && self.rng.percent(10),
            ..JobSpec::default()
        }
    }

    /// Pushes one field to the extreme.
    fn push(&mut self, spec: &mut JobSpec) {
        match self.rng.below(25) {
            24 => spec.res.reservation = Some(self.text()),
            0 => spec.res.min_nodes = self.number(),
            1 => spec.res.max_nodes = Some(self.number()),
            2 => spec.res.ntasks = Some(self.number()),
            3 => spec.res.ntasks_per_node = Some(self.number()),
            4 => spec.res.cpus_per_task = Some(self.number()),
            5 => spec.res.mem = Some(self.mem()),
            6 => {
                let n = *self.rng.pick(&[1, 2, 3, 1000]).unwrap_or(&1);
                spec.res.gres = (0..n).map(|_| self.gres()).collect();
            }
            7 => spec.res.constraint = Some(self.constraint(0)),
            8 => {
                let n = *self.rng.pick(&[1, 3, 1000]).unwrap_or(&1);
                spec.res.nodelist = (0..n).map(|_| self.text()).collect();
            }
            9 => {
                let n = *self.rng.pick(&[1, 3, 1000]).unwrap_or(&1);
                spec.res.exclude = (0..n).map(|_| self.text()).collect();
            }
            10 => {
                let n = *self.rng.pick(&[0, 1, 7, 1000]).unwrap_or(&1);
                spec.partitions = (0..n).map(|_| self.text()).collect();
            }
            11 => spec.limit = Some(self.span()),
            12 => spec.begin = Some(self.time()),
            13 => {
                spec.nice = *self.rng.pick(&[i32::MIN, -1, 0, 1, i32::MAX]).unwrap_or(&0);
            }
            14 => {
                let n = *self.rng.pick(&[0, 1, 2, 2000]).unwrap_or(&1);
                spec.array = Some(ArraySpec {
                    ranges: (0..n).map(|_| self.task_range()).collect(),
                    max_running: self.rng.percent(50).then(|| self.number()),
                });
            }
            15 => spec.dependency = Some(self.dependency()),
            16 => spec.name = self.text(),
            17 => spec.scope = Some(self.scope_path()),
            18 => spec.key = Some(self.text()),
            19 => {
                let n = *self.rng.pick(&[1, 100, 3000]).unwrap_or(&1);
                spec.labels = (0..n).map(|_| (self.text(), String::new())).collect();
            }
            20 => {
                spec.warn = Some(WarnSignal {
                    signal: self.number() as i32,
                    before: self.span(),
                    batch_only: self.rng.percent(50),
                });
            }
            21 => spec.tail = self.number(),
            22 => spec.umask = self.number(),
            _ => {
                spec.res.exclusive = true;
                spec.res.one_thread_per_core = self.rng.percent(50);
            }
        }
    }

    fn spec(&mut self, caller: &Caller) -> Box<JobSpec> {
        let mut spec = self.plain_spec(caller);
        for _ in 0..self.rng.weighted(&[50, 30, 15, 5]) {
            self.push(&mut spec);
        }
        Box::new(spec)
    }

    fn conditions(&mut self) -> Vec<Condition> {
        // More than are taken, and not so many that copying them is all a step does.
        let n = *self.rng.pick(&[0, 1, 1, 2, 40]).unwrap_or(&1);
        (0..n)
            .map(|_| {
                let ops = [Op::Lt, Op::Le, Op::Gt, Op::Ge, Op::Eq, Op::Ne];
                Condition {
                    key: self.text(),
                    op: *self.rng.pick(&ops).unwrap_or(&Op::Eq),
                    value: self.text(),
                }
            })
            .collect()
    }

    /// Licences as typed, sensible or not.
    fn licenses(&mut self) -> String {
        if self.rng.percent(10) {
            return self.text();
        }
        let items: Vec<String> = (0..=self.rng.below(3))
            .map(|_| {
                let name = *self
                    .rng
                    .pick(&["tool", "disk", "nosuch", ""])
                    .unwrap_or(&"tool");
                match self.rng.below(3) {
                    0 => name.to_owned(),
                    1 => format!("{name}:{}", self.rng.below(6)),
                    _ => format!("{name}:{}", self.number()),
                }
            })
            .collect();
        let between = *self.rng.pick(&[",", ";", "|"]).unwrap_or(&",");
        items.join(between)
    }

    fn change(&mut self) -> JobChange {
        match self.rng.below(15) {
            13 => {
                let wait = self.rng.percent(50).then(|| self.span());
                JobChange::Switches(self.rng.percent(80).then(|| (self.number(), wait)))
            }
            12 => JobChange::Licenses(self.rng.percent(80).then(|| self.licenses())),
            14 => {
                let n = *self.rng.pick(&[0, 1, 2, 3, 40]).unwrap_or(&1);
                JobChange::Outcome((0..n).map(|_| (self.text(), self.text())).collect())
            }
            11 => JobChange::Reservation(self.rng.percent(80).then(|| self.reservation_name())),
            0 => JobChange::Limit(self.span()),
            1 => JobChange::Priority(self.number()),
            2 => JobChange::Nice(*self.rng.pick(&[i32::MIN, -1, 0, i32::MAX]).unwrap_or(&0)),
            3 => JobChange::Name(self.text()),
            4 => JobChange::Comment(self.rng.percent(80).then(|| self.text())),
            5 => JobChange::Begin(self.time()),
            6 => JobChange::Dependency(self.rng.percent(80).then(|| self.dependency())),
            7 => {
                let n = *self.rng.pick(&[0, 1, 2, 100]).unwrap_or(&1);
                JobChange::Partitions((0..n).map(|_| self.text()).collect())
            }
            8 => JobChange::Partitions(vec!["main".into(), "spare".into()]),
            9 => JobChange::Requeue(self.rng.percent(50)),
            _ => JobChange::Throttle(self.number()),
        }
    }

    fn limits(&mut self) -> Limits {
        let some = |fuzz: &mut Self| fuzz.rng.percent(30);
        Limits {
            gpu: some(self).then(|| self.span()),
            cpu: some(self).then(|| self.span()),
            jobs: some(self).then(|| self.number()),
            rate: some(self).then(|| self.number()),
            failures: some(self).then(|| self.number()),
            lease: some(self).then(|| self.span()),
            race: match self.rng.below(10) {
                0 => Race::FirstMatch(self.conditions()),
                1 | 2 => Race::FirstSuccess,
                _ => Race::None,
            },
            partitions: if some(self) {
                vec![self.text(), "main".into()]
            } else {
                Vec::new()
            },
        }
    }

    /// A name that reservations have, or had, or never could.
    fn reservation_name(&mut self) -> String {
        let known: Vec<String> = self.core.state().reservations.keys().cloned().collect();
        match self.rng.weighted(&[50, 40, 10]) {
            0 if !known.is_empty() => self.rng.pick(&known).cloned().unwrap_or_default(),
            0 | 1 => (*self.rng.pick(&["r0", "r1", "r2"]).unwrap_or(&"r0")).to_owned(),
            _ => self.text(),
        }
    }

    fn reserve_spec(&mut self) -> ReserveSpec {
        let some = |fuzz: &mut Self| fuzz.rng.percent(50);
        let users = |fuzz: &mut Self| {
            let n = *fuzz.rng.pick(&[0, 1, 2, 3000]).unwrap_or(&1);
            (0..n).map(|_| fuzz.uid()).collect::<Vec<u32>>()
        };
        let nodes = |fuzz: &mut Self| {
            let n = *fuzz.rng.pick(&[0, 1, 2, 3, 1000]).unwrap_or(&1);
            let names = (0..n).map(|_| match fuzz.rng.below(5) {
                0 => fuzz.text(),
                i => format!("n{}", i - 1),
            });
            names.collect::<Vec<String>>()
        };
        ReserveSpec {
            name: (self.rng.percent(90)).then(|| self.reservation_name()),
            update: self.rng.percent(30),
            start: some(self).then(|| self.time()),
            end: (self.rng.percent(25)).then(|| self.time()),
            duration: some(self).then(|| self.span()),
            nodes: some(self).then(|| nodes(self)),
            count: (self.rng.percent(20)).then(|| self.number()),
            partition: (self.rng.percent(10)).then(|| self.text()),
            uids: (self.rng.percent(60)).then(|| users(self)),
            gids: (self.rng.percent(20)).then(|| users(self)),
            maintenance: some(self).then(|| some(self)),
            every: (self.rng.percent(30)).then(|| (self.rng.percent(80)).then(|| self.span())),
            licenses: self.rng.percent(20).then(|| {
                let name = *self
                    .rng
                    .pick(&["tool", "disk", "nosuch"])
                    .unwrap_or(&"tool");
                vec![(name.to_owned(), self.number())]
            }),
            ignore_jobs: some(self),
            overlap: some(self),
            ..ReserveSpec::default()
        }
    }

    pub(super) fn random_request(&mut self, caller: &Caller) -> Request {
        match self
            .rng
            .weighted(&[35, 4, 10, 4, 4, 4, 4, 10, 1, 1, 4, 2, 3, 8, 2, 2, 8, 3, 6])
        {
            18 => Request::Undo(if self.rng.percent(30) {
                Vec::new()
            } else {
                self.selections()
            }),
            0 => Request::Submit(self.spec(caller)),
            1 => Request::TestSubmit(self.spec(caller)),
            2 => Request::Cancel {
                jobs: self.selections(),
                signal: self.rng.percent(20).then(|| self.number() as i32),
                scope: match self.rng.below(4) {
                    0 => SignalScope::Steps,
                    1 => SignalScope::Batch,
                    2 => SignalScope::Full,
                    _ => SignalScope::Step(self.number()),
                },
            },
            3 => Request::Hold {
                jobs: self.selections(),
                as_user: self.rng.percent(70),
            },
            4 => Request::Release(self.selections()),
            5 => Request::Requeue {
                jobs: self.selections(),
                hold: self.rng.percent(30),
                incomplete: self.rng.percent(30),
            },
            6 => Request::Suspend {
                jobs: self.selections(),
                on: self.rng.percent(50),
            },
            7 => Request::Update {
                jobs: self.selection(),
                changes: {
                    let n = *self.rng.pick(&[0, 1, 1, 2, 5, 1000]).unwrap_or(&1);
                    (0..n).map(|_| self.change()).collect()
                },
            },
            8 => Request::UpdateNode {
                nodes: vec![self.text()],
                state: None,
                reason: Some(self.text()),
            },
            9 => Request::UpdatePartition {
                name: self.text(),
                state: purr_core::cluster::PartitionState::Down,
            },
            10 => Request::Watch(self.job_id()),
            11 => Request::Reattach(self.job_id()),
            12 => Request::Relinquish {
                job: self.job_id(),
                exit: Exit {
                    code: self.number() as u8,
                    signal: self.number() as u8,
                },
            },
            13 => Request::OpenScope {
                path: self.scope_path(),
                limits: Box::new(self.limits()),
            },
            14 => Request::EndScope(self.scope_path()),
            15 => Request::ResumeScope(self.scope_path()),
            16 => Request::Reserve(Box::new(self.reserve_spec())),
            _ => Request::Unreserve(self.reservation_name()),
        }
    }
}
