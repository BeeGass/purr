//! Submissions and updates on their way through the plugins: what each is asked, what its
//! answer changes, and the state machine hearing of it only once they have all agreed.

use std::ffi::OsString;

mod policy;

use purr_core::cluster::{ClusterConfig, PartitionState};
use purr_core::machine::{Caller, Core};
use purr_core::msg::{ApiError, ErrorCode, JobChange, JobSel, Reply, Request};
use purr_core::plugin::{Hook, Plugin, PluginOption};
use purr_core::spec::{Cred, JobKind, MemReq};
use purr_core::time::Span;
use purr_net::ServerMsg;
use purr_net::paths::RUN_DIR_VAR;
use purr_plugin::Value;

use super::Server;
use crate::plugins::job::{self, Submission};
use crate::plugins::{Answered, Handed, Pass, Subject, Surroundings, Users, Waiting};
use crate::requests::{Answers, within_bounds};
use crate::{admit, query};

/// The partitions of a configuration as plugins are told of them, made once.
#[derive(Default)]
pub(crate) struct Partitions(Vec<Told>, Vec<purr_core::plugin::Permit>);

struct Told {
    name: String,
    allow_gids: Vec<u32>,
    root_only: bool,
    state: PartitionState,
    members: Vec<(&'static str, Value)>,
}

fn seconds(span: Option<Span>) -> Value {
    match span {
        None => Value::Null,
        Some(span) if span.is_unlimited() => "unlimited".into(),
        Some(span) => Value::Int(span.secs()),
    }
}

impl Partitions {
    pub(crate) fn of(cluster: &ClusterConfig) -> Self {
        let cpus: std::collections::HashMap<&str, u32> = cluster
            .nodes
            .iter()
            .map(|n| (n.name.as_str(), n.cpus()))
            .collect();
        let one = |p: &purr_core::cluster::PartitionConfig| {
            let def = p.def_mem.or(cluster.params.def_mem);
            let max = p.max_mem.or(cluster.params.max_mem);
            let per = |mem: Option<MemReq>, per_cpu: bool| match mem {
                Some(MemReq::PerCpu(mb)) if per_cpu => mb.into(),
                Some(MemReq::PerNode(mb)) if !per_cpu => mb.into(),
                _ => Value::Null,
            };
            let names: Vec<&str> = p.nodes.iter().map(String::as_str).collect();
            let total: u32 = names.iter().filter_map(|n| cpus.get(n)).sum();
            let members = vec![
                ("name", Value::from(&p.name)),
                ("default", p.default.into()),
                ("nodes", purr_core::hostlist::compress(&names).into()),
                ("total_nodes", p.nodes.len().into()),
                ("total_cpus", total.into()),
                ("max_time_s", seconds(Some(p.max_time))),
                ("default_time_s", seconds(p.default_time)),
                ("min_nodes", p.min_nodes.into()),
                ("max_nodes", p.max_nodes.into()),
                ("def_mem_per_cpu_mib", per(def, true)),
                ("def_mem_per_node_mib", per(def, false)),
                ("max_mem_per_cpu_mib", per(max, true)),
                ("max_mem_per_node_mib", per(max, false)),
                ("priority_tier", u32::from(p.priority_tier).into()),
                ("priority_job_factor", u32::from(p.priority_factor).into()),
                ("exclusive", p.exclusive.into()),
            ];
            Told {
                name: p.name.clone(),
                allow_gids: p.allow_gids.clone(),
                root_only: p.root_only,
                state: p.state,
                members,
            }
        };
        Self(cluster.partitions.iter().map(one).collect(), Vec::new())
    }

    /// Those that a user may submit to, with their state.
    fn told(&self, core: &Core, cred: &Cred, operator: bool) -> Value {
        let may = |p: &&Told| {
            let member = |g: &u32| *g == cred.gid || cred.groups.contains(g);
            let allowed = p.allow_gids.is_empty() || p.allow_gids.iter().any(member);
            (!p.root_only || cred.uid == 0) && (allowed || operator)
        };
        let list = self.0.iter().filter(may).map(|p| {
            // What `scontrol update` has set since the configuration was read.
            let live = core.state().part(&p.name).and_then(|i| core.part_config(i));
            let state = match live.map_or(p.state, |l| l.state) {
                PartitionState::Up => "UP",
                PartitionState::Down => "DOWN",
                PartitionState::Drain => "DRAIN",
                PartitionState::Inactive => "INACTIVE",
            };
            let mut members = p.members.clone();
            members.push(("state", state.into()));
            Value::object(members)
        });
        Value::Arr(list.collect())
    }
}

/// Every option that a plugin has declared.
fn declared(cluster: &ClusterConfig) -> Vec<PluginOption> {
    let plugins = cluster.params.plugins.iter();
    plugins.flat_map(|p| p.options.clone()).collect()
}

/// The line that asks `plugin` about `waiting`.
fn question(core: &Core, partitions: &Partitions, users: &mut Users, waiting: &Waiting) -> String {
    let caller = &waiting.caller;
    let cred = &caller.cred;
    let operator = core.is_operator(caller);
    let who = [
        ("cluster", Value::from(&core.config().name)),
        ("uid", cred.uid.into()),
        ("gid", cred.gid.into()),
        ("user", users.name(cred.uid).into()),
    ];
    let partitions = ("partitions", partitions.told(core, cred, operator));
    let line = match &waiting.subject {
        Subject::Account(_) => return String::new(),
        Subject::Submit { job, test, .. } => {
            let described = job::describe(&job.spec, &job.env, &declared(core.config()));
            let script = job
                .script
                .as_deref()
                .map(purr_net::bundle::script)
                .map(String::from_utf8_lossy);
            let members = [("test", Value::from(*test))]
                .into_iter()
                .chain(who)
                // What a user can make long comes last.
                .chain([
                    ("job", described),
                    partitions,
                    ("script", script.map(|s| Value::from(s.into_owned())).into()),
                    ("env", job::environment(&job.env)),
                ]);
            purr_plugin::question(Hook::Submit, members)
        }
        Subject::Modify { changes, job, .. } => {
            let record = core.state().jobs.get(*job);
            let record = record.map(|j| {
                let user = users.name(j.spec.cred.uid);
                job::record(j, core.state(), &user)
            });
            let members = who.into_iter().chain([
                ("job", record.into()),
                ("changes", job::changes(changes)),
                partitions,
            ]);
            purr_plugin::question(Hook::Modify, members)
        }
    };
    line.to_string()
}

impl Server {
    /// Tells the plugins what the configuration says of them now.
    pub(super) fn configure_plugins(&mut self, slurm_user: Option<(u32, u32)>) {
        let config = self.core.config();
        self.partitions = Partitions::of(config);
        if config.params.plugins.iter().any(|p| p.asks(Hook::Filter)) {
            self.partitions.1 = policy::roster(&self.core);
        }
        let commands = self.options.commands.display();
        let path =
            format!("{commands}:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin");
        let env: Vec<(OsString, OsString)> = [
            ("PATH", OsString::from(path)),
            (RUN_DIR_VAR, self.options.run_dir.clone().into_os_string()),
            ("SLURM_CLUSTER_NAME", config.name.clone().into()),
        ]
        .into_iter()
        .map(|(k, v)| (k.into(), v))
        .collect();
        let gid = rustix::process::getegid().as_raw();
        let surroundings = Surroundings {
            env,
            user: slurm_user.filter(|_| self.uid == 0),
            owners: [Some(self.uid), slurm_user.map(|u| u.0)]
                .into_iter()
                .flatten()
                .collect(),
            groups: [Some(0), Some(gid), slurm_user.map(|u| u.1)]
                .into_iter()
                .flatten()
                .collect(),
        };
        let plugins = config.params.plugins.clone();
        self.plugins.configure(&plugins, surroundings, &self.poller);
    }

    /// Puts the next questions to the plugins.
    pub(super) fn pump_plugins(&mut self) {
        let (core, partitions, users) = (&self.core, &self.partitions, &mut self.users);
        let ask = |plugin: &Plugin, waiting: &mut Waiting| {
            if plugin.confined() {
                policy::question(
                    core,
                    waiting,
                    plugin.asks(Hook::Filter).then_some(partitions.1.as_slice()),
                )
            } else {
                question(core, partitions, users, waiting)
            }
        };
        self.plugins.pump(&self.poller, ask);
        for line in std::mem::take(&mut self.plugins.complaints) {
            self.log.sparingly(line);
        }
    }

    /// Called after the history commit is acknowledged. Sinks are best
    /// effort and can never hold up the completion of a job.
    pub(super) fn observe_history(&mut self, job: &purr_core::job::Job) {
        if self
            .core
            .config()
            .params
            .plugins
            .iter()
            .any(|p| p.asks(Hook::Account))
        {
            self.plugins.observe(policy::accounting(&self.core, job));
        }
    }

    /// Acts on what the plugins have answered.
    pub(super) fn plugins_answered(&mut self, answers: &mut Answers) {
        loop {
            let done = self.plugins.take_answers();
            if done.is_empty() {
                return;
            }
            for one in done {
                self.answered(one, answers);
            }
        }
    }

    /// Asks the plugins about a request, and carries it out if they all agree, or at once if
    /// none wants to hear of it. Nothing more is taken from the connection meanwhile.
    pub(crate) fn consult(&mut self, waiting: Waiting, answers: &mut Answers) {
        let (conn, bytes) = (waiting.conn, waiting.bytes);
        match self.plugins.ask(waiting) {
            Handed::Through(waiting) => self.carry_out(waiting, answers),
            Handed::Queued => {
                if let Some(peer) = self.peers.get_mut(&conn) {
                    (peer.held, peer.owed) = (true, bytes);
                    self.account(conn);
                }
            }
            Handed::Full(waiting) => self.too_many(waiting, answers),
        }
    }

    /// Checks a change to jobs as far as it can be before the plugins see it.
    pub(crate) fn consult_change(
        &mut self,
        id: u64,
        caller: Caller,
        jobs: JobSel,
        changes: Vec<JobChange>,
        answers: &mut Answers,
    ) {
        let mut request = Request::Update { jobs, changes };
        if let Err(why) = admit::request(&mut request, self.core.state()) {
            let error = ApiError::new(ErrorCode::Invalid, why);
            return self.owe(id, &ServerMsg::Reply(Reply::Refused(error)), answers);
        }
        let Request::Update { jobs, changes } = request else {
            return;
        };
        // One who may not touch the job hears so from the state machine, and nobody else.
        let picked = query::pick(self.core.state(), std::slice::from_ref(&jobs));
        let shown = picked
            .iter()
            .find(|j| j.end.is_none() && self.core.may_touch(&caller, j));
        let Some(job) = shown.map(|j| j.id) else {
            return self.change(id, caller, jobs, changes, answers);
        };
        let mut held = Vec::new();
        purr_net::encode(&(&jobs, &changes), &mut held);
        let subject = Subject::Modify { jobs, changes, job };
        let waiting = Waiting::new(id, caller, subject, held.len());
        self.consult(waiting, answers);
    }

    /// Hands a change that the plugins have agreed to, or were not asked about, to the state
    /// machine.
    fn change(
        &mut self,
        id: u64,
        caller: Caller,
        jobs: JobSel,
        changes: Vec<JobChange>,
        answers: &mut Answers,
    ) {
        let mut request = Request::Update { jobs, changes };
        match self.admit(id, &caller, &mut request) {
            Ok(()) => self.request(id, caller, request),
            Err(e) => self.owe(id, &ServerMsg::Reply(Reply::Refused(e)), answers),
        }
    }

    /// The plugins have agreed: keeps the files of a submission and hands the request on.
    fn carry_out(&mut self, mut waiting: Waiting, answers: &mut Answers) {
        // Trusted rewrites determine the workload identity. Policies must
        // see the chosen memory request, including an automatic reduction.
        if waiting.pass == Pass::BeforeSizing
            && let Subject::Submit { job, .. } = &mut waiting.subject
        {
            let prepared =
                super::sizing::prepare(&self.core, &self.store, &waiting.caller, job, super::now())
                    .and_then(|note| {
                        let script = job.script.as_deref();
                        let size = within_bounds(&self.core, &mut job.spec, script, &job.env)?;
                        Ok((note, size + job.env.len() + script.map_or(0, <[u8]>::len)))
                    });
            let (note, bytes) = match prepared {
                Ok(p) => p,
                Err(why) => {
                    return self.turn_down(
                        &waiting,
                        ApiError::new(ErrorCode::Invalid, why),
                        answers,
                    );
                }
            };
            if let Some(note) = note
                && self
                    .peers
                    .get(&waiting.conn)
                    .is_some_and(|p| p.protocol >= 3)
            {
                self.send(waiting.conn, &ServerMsg::Note(note));
            }
            if !self.peers.contains_key(&waiting.conn) {
                return;
            }
            waiting.resized(bytes);
            waiting.pass = Pass::AfterSizing;
            return self.consult(waiting, answers);
        }
        if let Some(expected) = waiting.checked.as_deref()
            && policy::projected(&self.core, &waiting).as_ref() != Some(expected)
        {
            let error = ApiError::new(
                ErrorCode::Rejected,
                "job changed while policy was deciding, retry",
            );
            return self.turn_down(&waiting, error, answers);
        }
        let Waiting {
            conn,
            caller,
            subject,
            group,
            bytes,
            ..
        } = waiting;
        if let Some(mut group) = group {
            let Subject::Submit { job, .. } = subject else {
                return;
            };
            group.checked.push(job);
            if let Some((job, size)) = group.pending.pop_front() {
                group.sibling_bytes = bytes - size;
                let subject = Subject::Submit {
                    job,
                    test: false,
                    strict: true,
                };
                let mut next = Waiting::new(conn, caller, subject, bytes);
                next.group = Some(group);
                return self.consult(next, answers);
            }
            self.let_go(conn);
            if !self.peers.contains_key(&conn) {
                return;
            }
            // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=group.checked bounded by Group::MAX (32) checked on admission
            let mut specs = Vec::with_capacity(group.checked.len());
            for checked in group.checked {
                match self.keep_submission(&caller, checked, false, true) {
                    Ok(spec) => specs.push(*spec),
                    Err(e) => return self.owe(conn, &ServerMsg::Reply(Reply::Refused(e)), answers),
                }
            }
            return self.request(conn, caller, Request::Group(specs));
        }
        self.let_go(conn);
        if !self.peers.contains_key(&conn) {
            return;
        }
        match subject {
            Subject::Account(_) => {}
            Subject::Submit { job, test, strict } => {
                match self.keep_submission(&caller, job, test, strict) {
                    Ok(spec) => {
                        let request = if test {
                            Request::TestSubmit(spec)
                        } else {
                            Request::Submit(spec)
                        };
                        self.request(conn, caller, request);
                    }
                    Err(e) => self.owe(conn, &ServerMsg::Reply(Reply::Refused(e)), answers),
                }
            }
            Subject::Modify { jobs, changes, .. } => {
                self.change(conn, caller, jobs, changes, answers);
            }
        }
    }

    /// Takes in again what a connection that was held has said meanwhile.
    fn let_go(&mut self, conn: u64) {
        if let Some(peer) = self.peers.get_mut(&conn)
            && std::mem::replace(&mut peer.held, false)
        {
            peer.owed = 0;
            self.resume.push(conn);
            self.account(conn);
        }
    }

    fn turn_down(&mut self, waiting: &Waiting, error: ApiError, answers: &mut Answers) {
        let reply = match &waiting.subject {
            Subject::Account(_) => return,
            Subject::Submit { .. } => Reply::Refused(error),
            Subject::Modify { jobs, .. } => Reply::Failed(vec![(jobs.clone(), error)]),
        };
        self.let_go(waiting.conn);
        self.owe(waiting.conn, &ServerMsg::Reply(reply), answers);
    }

    fn too_many(&mut self, waiting: Waiting, answers: &mut Answers) {
        let why = "too many submissions wait for the plugins";
        let error = ApiError::new(ErrorCode::TooManyJobs, why);
        self.turn_down(&waiting, error, answers);
    }

    /// What a plugin has said about a request that waits.
    fn answered(&mut self, done: Answered, answers: &mut Answers) {
        let Answered {
            plugin,
            allow_failure,
            mut waiting,
            result,
        } = done;
        if matches!(waiting.subject, Subject::Account(_)) {
            if !result.is_ok_and(|a| a.refuse.is_none()) {
                self.log.sparingly(format!(
                    "plugin {plugin}: accounting record was not acknowledged"
                ));
            }
            return;
        }
        if !self.peers.contains_key(&waiting.conn) {
            return;
        }
        // A token or its scope may have ended while the program was deciding.
        if let Some(why) = self.lapsed_of(waiting.conn) {
            return self.turn_down(&waiting, why, answers);
        }
        let failed = |why: String| ApiError::new(ErrorCode::Rejected, why);
        let broken = || format!("the {plugin} plugin failed; the controller's log says how");
        let answer = match result {
            Ok(answer) => answer,
            Err(why) => {
                self.log.sparingly(format_args!("plugin {plugin}: {why}"));
                if !allow_failure {
                    return self.turn_down(&waiting, failed(broken()), answers);
                }
                return self.pass_on(waiting, answers);
            }
        };
        if self
            .peers
            .get(&waiting.conn)
            .is_some_and(|p| p.protocol >= 3)
        {
            for line in answer.lines() {
                self.send(waiting.conn, &ServerMsg::Note(line.to_owned()));
            }
        }
        if let Some(why) = answer.refuse {
            return self.turn_down(&waiting, failed(why), answers);
        }
        if let Subject::Submit { job, .. } = &mut waiting.subject
            && job.spec.res.policy_nodes().is_some()
        {
            let script = job.script.as_deref();
            let size = within_bounds(&self.core, &mut job.spec, script, &job.env);
            let Ok(bytes) = size else {
                return self.turn_down(
                    &waiting,
                    failed("filtered request exceeds the admission limits".into()),
                    answers,
                );
            };
            let bytes = bytes + job.env.len() + script.map_or(0, <[u8]>::len);
            waiting.resized(bytes);
            if let Some(peer) = self.peers.get_mut(&waiting.conn) {
                peer.owed = waiting.bytes;
            }
            self.account(waiting.conn);
            if !self.peers.contains_key(&waiting.conn) {
                return;
            }
        }
        if !answer.set.is_empty() || !answer.env.is_empty() {
            match self.changed(&waiting.subject, &answer.set, &answer.env) {
                Ok((subject, bytes)) => {
                    waiting.subject = subject;
                    waiting.resized(bytes);
                    if let Some(peer) = self.peers.get_mut(&waiting.conn) {
                        peer.owed = waiting.bytes;
                    }
                    self.account(waiting.conn);
                    if !self.peers.contains_key(&waiting.conn) {
                        return;
                    }
                }
                Err(why) => {
                    let what = format_args!("plugin {plugin} answered what cannot be: {why}");
                    self.log.sparingly(what);
                    if !allow_failure {
                        return self.turn_down(&waiting, failed(broken()), answers);
                    }
                }
            }
        }
        self.pass_on(waiting, answers);
    }

    fn pass_on(&mut self, waiting: Waiting, answers: &mut Answers) {
        match self.plugins.advance(waiting) {
            Handed::Through(waiting) => self.carry_out(waiting, answers),
            Handed::Queued => {}
            Handed::Full(waiting) => self.too_many(waiting, answers),
        }
    }

    /// A request with the changes of an answer, checked like one of a user.
    fn changed(
        &self,
        subject: &Subject,
        set: &[(String, Value)],
        env: &[(String, Option<String>)],
    ) -> Result<(Subject, usize), String> {
        match subject {
            Subject::Account(_) => Err("accounting records are read-only".into()),
            Subject::Submit { job, test, strict } => {
                let mut job: Submission = job.clone();
                job::change(&mut job, set)?;
                job::change_environment(&mut job.env, env);
                let script = job.script.as_deref();
                let bytes = within_bounds(&self.core, &mut job.spec, script, &job.env)?
                    + script.map_or(0, <[u8]>::len)
                    + job.env.len();
                if job.spec.kind == JobKind::Batch && job.script.is_none() {
                    return Err("a batch job needs a script".to_owned());
                }
                Ok((
                    Subject::Submit {
                        job,
                        test: *test,
                        strict: *strict,
                    },
                    bytes,
                ))
            }
            Subject::Modify { jobs, changes, job } => {
                let mut changes = changes.clone();
                job::rechange(&mut changes, set)?;
                let mut request = Request::Update {
                    jobs: jobs.clone(),
                    changes,
                };
                admit::request(&mut request, self.core.state())?;
                let Request::Update { jobs, changes } = request else {
                    return Err("not a change".to_owned());
                };
                let mut record = Vec::new();
                purr_net::encode(&(&jobs, &changes), &mut record);
                Ok((
                    Subject::Modify {
                        jobs,
                        changes,
                        job: *job,
                    },
                    record.len(),
                ))
            }
        }
    }

    /// Forgets what waits for a connection that is gone.
    pub(super) fn forget_waiting(&mut self, conn: u64) {
        self.plugins.forget(conn);
    }
}
