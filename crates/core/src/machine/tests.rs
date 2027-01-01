//! Scenarios played against the state machine with a scripted node on the other side.

mod accounting;
mod budgets;
mod clients;
mod compact;
mod configure;
mod constraints;
mod credits;
mod deadline;
mod equipment;
mod exit_policy;
mod federation;
mod flexible;
mod gpu_mode;
mod group;
mod guests;
mod jobs;
#[path = "../../../../proof/accounting_cases.rs"]
mod lean;
mod licenses;
mod mail;
mod nodes;
mod oci;
mod outcomes;
mod pairing;
mod phases;
mod policy;
mod preempt;
mod pressure;
mod queue;
mod reboot;
mod requests;
mod reserve;
mod reserve_histories;
mod scope_histories;
mod scopes;
mod service;
mod soak;
mod sockets;
mod specialization;
mod sweep;
mod undo;
mod work;

use super::*;
use crate::cluster::{CountConfig, DeviceConfig, NodeAdmin, PartitionState};
use crate::event::Event;
use crate::ids::Run;
use crate::job::{EndCause, Exit, NodeEnd};
use crate::msg::{
    ErrorCode, FoundGpu, Hardware, JobChange, JobSel, NodeTarget, Report, SignalScope,
};
use crate::sched::Change;
use crate::spec::{
    ArraySpec, DepJob, DepTerm, Dependency, GresReq, JobKind, JobSpec, MemReq, Per, Resources,
    TaskRange,
};

pub(super) const USER: u32 = 1000;
const OTHER: u32 = 1001;
pub(super) const ROOT: u32 = 0;

fn cred(uid: u32) -> Cred {
    Cred {
        uid,
        gid: uid,
        groups: Vec::new(),
    }
}

pub(super) fn config(nodes: u32) -> ClusterConfig {
    let names: Vec<String> = (0..nodes).map(|i| format!("n{i}")).collect();
    ClusterConfig {
        name: "test".into(),
        nodes: names
            .iter()
            .map(|n| NodeConfig::simple(n, 16, 2, 49_152))
            .collect(),
        partitions: vec![PartitionConfig::simple("main", names)],
        ..ClusterConfig::default()
    }
}

/// The controller with a record of everything it said.
pub(super) struct World {
    pub(super) core: Core,
    now: i64,
    /// Everything since the last look.
    effects: Vec<Effect>,
    /// The whole log, to compare a replay with the live state.
    log: Vec<Event>,
    initial: State,
    /// What the nodes say they are.
    hardware: Hardware,
}

fn hardware() -> Hardware {
    Hardware {
        sockets: 1,
        cores_per_socket: 16,
        threads_per_core: 2,
        mem_mb: 64_000,
        ..Hardware::default()
    }
}

impl World {
    pub(super) fn with(cfg: ClusterConfig) -> Self {
        let mut w = Self {
            core: Core::new(cfg, State::default(), Time(0)),
            now: 0,
            effects: Vec::new(),
            log: Vec::new(),
            initial: State::default(),
            hardware: hardware(),
        };
        w.flush();
        for i in 0..w.core.config().nodes.len() as u32 {
            w.hello(i, &[], Vec::new());
        }
        w.effects.clear();
        w
    }

    fn new() -> Self {
        Self::with(config(1))
    }

    fn input(&mut self, input: Input) {
        self.core.handle(Time(self.now), input);
        self.flush();
    }

    fn flush(&mut self) {
        self.core.settle(Time(self.now));
        let out = self.core.take();
        assert_eq!(out.fatal, None);
        self.log.extend(out.events);
        self.effects.extend(out.effects);
        self.check();
    }

    /// A replay of the log must give the live state, except for what is derived.
    fn check(&self) {
        let mut st = self.initial.clone();
        for e in &self.log {
            st.apply(e).unwrap();
        }
        let live = self.core.state();
        assert_eq!(st.jobs.len(), live.jobs.len());
        for (a, b) in st.jobs.iter().zip(live.jobs.iter()) {
            let mut a = Job::clone(a);
            a.reason = b.reason;
            assert_eq!(&a, &**b);
        }
        assert_eq!(st.outcomes, live.outcomes);
        assert_eq!(st.reboots, live.reboots);
        assert_eq!(st.backing, live.backing);
        assert_eq!(st.cancelled_at, live.cancelled_at);
        assert_eq!(st.sweeps, live.sweeps);
        assert_eq!(st.sizing, live.sizing);
        assert_eq!(st.nodes, live.nodes);
        assert_eq!((&st.scopes, &st.keys), (&live.scopes, &live.keys));
        assert_eq!(st.reservations, live.reservations);
        assert_eq!(st.services, live.services);
        assert_eq!(st.accounts, live.accounts);
        assert_eq!(st.usage, live.usage);
        assert_eq!(st.credits, live.credits);
        assert_eq!(st.gpu_profiles, live.gpu_profiles);
        assert_eq!(st.power_profiles, live.power_profiles);
        assert_eq!(st.federation, live.federation);
        assert_eq!(st.mail, live.mail);
        assert_eq!(st.crontabs, live.crontabs);
        assert_eq!(st.triggers, live.triggers);
        assert_eq!(st.node_spans, live.node_spans);
        assert_eq!(st.part_overrides, live.part_overrides);
    }

    fn wait(&mut self, secs: i64) {
        // Step from deadline to deadline, as the controller would.
        let end = self.now + secs * 1000;
        while let Some(t) = self.core.next_deadline().filter(|t| t.0 <= end) {
            self.now = self.now.max(t.0);
            self.flush();
        }
        self.now = end;
        self.flush();
    }

    fn hello(&mut self, node: u32, running: &[Run], finished: Vec<Report>) {
        self.hello_as(node, running, finished, [1; 16], 100 + u64::from(node));
    }

    fn hello_as(
        &mut self,
        node: u32,
        running: &[Run],
        finished: Vec<Report>,
        epoch: [u8; 16],
        conn: u64,
    ) {
        let hardware = self.hardware.clone();
        self.input(Input::Hello {
            conn: ConnId(conn),
            hello: Box::new(NodeHello {
                name: format!("n{node}"),
                version: String::new(),
                epoch,
                hardware,
                running: running.to_vec(),
                finished,
            }),
        });
    }

    /// Another controller takes over, and the first node comes back to it.
    fn restart(&mut self) {
        let state = self.core.state().clone();
        let cfg = self.core.config().clone();
        self.core = Core::new(cfg, state.clone(), Time(self.now));
        (self.initial, self.log) = (state, Vec::new());
        self.flush();
        let jobs: Vec<JobId> = self.core.jobs_on(NodeIdx(0)).collect();
        let runs: Vec<Run> = jobs.iter().map(|id| self.job(*id).run()).collect();
        self.effects.clear();
        self.hello(0, &runs, Vec::new());
    }

    fn lose(&mut self, node: u32) {
        self.input(Input::NodeLost {
            conn: ConnId(100 + u64::from(node)),
            node: NodeIdx(node),
        });
    }

    pub(super) fn ask(&mut self, uid: u32, request: Request) -> Reply {
        self.ask_on(1, uid, request)
    }

    fn ask_on(&mut self, conn: u64, uid: u32, request: Request) -> Reply {
        self.ask_as(conn, cred(uid).into(), request)
    }

    fn ask_as(&mut self, conn: u64, caller: Caller, request: Request) -> Reply {
        let from = self.effects.len();
        self.input(Input::Request {
            conn: ConnId(conn),
            caller,
            request,
        });
        self.effects[from..]
            .iter()
            .find_map(|e| match e {
                Effect::Reply(c, r) if c.0 == conn => Some(r.clone()),
                _ => None, // exhaustive-ok: guarded Effect::Reply match
            })
            .expect("every request is answered")
    }

    pub(super) fn submit(&mut self, spec: JobSpec) -> JobId {
        self.submit_as(USER, spec)
    }

    fn submit_as(&mut self, uid: u32, spec: JobSpec) -> JobId {
        match self.ask(uid, Request::Submit(Box::new(spec))) {
            Reply::Submitted { job, .. } => job,
            other => panic!("not accepted: {other:?}"),
        }
    }

    fn refuse(&mut self, spec: JobSpec) -> ErrorCode {
        match self.ask(USER, Request::Submit(Box::new(spec))) {
            Reply::Refused(e) => e.code,
            other => panic!("accepted: {other:?}"),
        }
    }

    pub(super) fn job(&self, id: JobId) -> &Job {
        self.core.state().jobs.get(id).expect("job exists")
    }

    pub(super) fn state(&self, id: JobId) -> (JobState, Reason) {
        (self.job(id).state, self.job(id).reason)
    }

    /// The node reports the end of a run.
    fn report(&mut self, node: u32, job: JobId, end: NodeEnd, code: u8, signal: u8) {
        let run = self.job(job).run();
        self.report_run(node, run, end, code, signal);
    }

    fn report_run(&mut self, node: u32, run: Run, end: NodeEnd, code: u8, signal: u8) {
        self.input(Input::Node {
            conn: ConnId(100 + u64::from(node)),
            node: NodeIdx(node),
            msg: NodeMsg::Report(Box::new(Report {
                run,
                end,
                exit: Exit { code, signal },
                ..Report::default()
            })),
        });
    }

    fn done(&mut self, job: JobId) {
        self.report(0, job, NodeEnd::Ended, 0, 0);
    }

    /// Effects since the last call, without log lines.
    pub(super) fn said(&mut self) -> Vec<Effect> {
        let all = std::mem::take(&mut self.effects);
        all.into_iter()
            .filter(|e| !matches!(e, Effect::Log(_)))
            .collect()
    }

    fn launches(&mut self) -> Vec<(u32, Run)> {
        self.said()
            .iter()
            .filter_map(|e| match e {
                Effect::Launch { node, info, .. } => Some((node.0, info.run)),
                Effect::Reply(..)
                | Effect::Accept(..)
                | Effect::Refuse(..)
                | Effect::ToNode(..)
                | Effect::History(_)
                | Effect::Prolog(_)
                | Effect::Epilog(_)
                | Effect::Log(_)
                | Effect::Trigger(_)
                | Effect::NodeHistory(_) => None,
            })
            .collect()
    }
}

fn batch(cpus: u32) -> JobSpec {
    JobSpec {
        name: "job".into(),
        limit: Some(Span::from_secs(600)),
        res: Resources {
            ntasks: Some(1),
            cpus_per_task: Some(cpus),
            mem: Some(MemReq::PerNode(1024)),
            ..Resources::default()
        },
        ..JobSpec::default()
    }
}

fn srun(cpus: u32) -> JobSpec {
    JobSpec {
        kind: JobKind::Run,
        ..batch(cpus)
    }
}

fn killed(spec: JobSpec) -> JobSpec {
    JobSpec {
        kill_on_invalid_dep: Some(true),
        ..spec
    }
}

fn after(terms: Vec<DepTerm>) -> JobSpec {
    JobSpec {
        dependency: Some(Dependency { all: true, terms }),
        ..batch(1)
    }
}

fn array(tasks: u32, max_running: Option<u32>) -> JobSpec {
    let range = TaskRange {
        first: 0,
        last: tasks - 1,
        step: 1,
    };
    JobSpec {
        array: Some(ArraySpec {
            ranges: vec![range],
            max_running,
        }),
        ..batch(2)
    }
}

fn sel(job: JobId) -> Vec<JobSel> {
    vec![JobSel::job(job)]
}

fn cancel(job: JobId) -> Request {
    Request::Cancel {
        jobs: sel(job),
        signal: None,
        scope: SignalScope::Steps,
    }
}

const OK: Reply = Reply::Failed(Vec::new());

pub(super) fn failed(reply: &Reply) -> Option<ErrorCode> {
    match reply {
        Reply::Failed(list) => list.first().map(|(_, e)| e.code),
        Reply::Refused(e) => Some(e.code),
        Reply::Submitted { .. }
        | Reply::Estimate { .. }
        | Reply::Reserved(_)
        | Reply::Event(_)
        | Reply::Accounted(_)
        | Reply::Undone { .. }
        | Reply::Service(_)
        | Reply::Sweep(_)
        | Reply::Dispatch(_)
        | Reply::Federation(_)
        | Reply::Artifact(..)
        | Reply::TriggerSet(_) => None,
    }
}

impl World {
    /// The controller gets another configuration, by reading it again or by a restart.
    fn reconfigure(mut self, cfg: ClusterConfig, restart: bool) -> Self {
        if !restart {
            self.input(Input::Configured(Box::new(cfg)));
            return self;
        }
        let state = self.core.state().clone();
        let running = state.jobs.iter().filter(|j| j.holds_resources());
        let running: Vec<Run> = running.map(|j| j.run()).collect();
        let mut again = Self {
            core: Core::new(cfg, state.clone(), Time(self.now)),
            now: self.now,
            effects: Vec::new(),
            log: Vec::new(),
            initial: state,
            hardware: self.hardware,
        };
        again.hello(0, &running, Vec::new());
        again
    }

    fn admin(&self) -> NodeAdmin {
        self.core.node_status(NodeIdx(0)).admin
    }
}
