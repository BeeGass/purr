//! What clients send: who they are, submissions, requests and questions.

use std::sync::Arc;
use std::time::Instant;

use purr_core::cluster::ClusterConfig;
use purr_core::ids::{BlobId, ConnId, JobId, NodeIdx};
use purr_core::machine::{Caller, Input};
use purr_core::msg::{ApiError, CtlMsg, ErrorCode, PROTOCOL, Reply, Request};
use purr_core::news::NewsFilter;
use purr_core::sched::Explanation;
use purr_core::spec::{JobKind, JobSpec};
use purr_core::time::Time;
use purr_core::view::{Answer, Query, StatsView};
use purr_net::tunnel::address;
use purr_net::{ClientMsg, Hello, Role, ServerMsg};

use crate::absent::Nodes;
use crate::admit;
use crate::query::{self, Context};
use crate::quota::{self, Size};
use crate::reader::{Question, Work};
use crate::report;
use crate::server::{Is, Server, now};
use crate::sight::{self, Viewer};

/// Largest batch script and environment.
const MAX_FILE: usize = 4 << 20;

/// Largest description of a job, which stays in memory as long as the job does.
const MAX_SPEC: usize = 1 << 20;

/// Selectors up to this number are looked up at once, unless they name more jobs than this;
/// the rest is left to the readers.
const INLINE: usize = 16;
const INLINE_JOBS: usize = 256;

/// Connections that may follow the cluster for one user.
const FOLLOWERS: usize = 64;

/// What a question that waits for a reader is noted with, besides 16 times its own length.
const QUESTION: usize = 64 << 10;

/// Answers the state machine does not give: each connection and its frame.
pub(crate) type Answers = Vec<(u64, Vec<u8>)>;

/// Questions to answer once the batch is over, with the length each came with.
pub(crate) type Asked = Vec<(u64, Query, Caller, usize)>;

pub(crate) fn refused(code: ErrorCode, why: &str) -> ServerMsg {
    let mut error = ApiError::from(code);
    error.detail = (!why.is_empty()).then(|| why.to_owned());
    ServerMsg::Reply(Reply::Refused(error))
}

fn kind_of(request: &Request) -> &'static str {
    match request {
        Request::Submit(_) | Request::TestSubmit(_) => "submit",
        Request::Cancel { .. } => "cancel",
        Request::Hold { .. } => "hold",
        Request::Release(_) => "release",
        Request::Requeue { .. } => "requeue",
        Request::Suspend { .. } => "suspend",
        Request::Update { .. } => "update job",
        Request::UpdateNode { .. } => "update node",
        Request::UpdatePartition { .. } => "update partition",
        Request::Watch(_) => "watch",
        Request::Reattach(_) => "reattach",
        Request::Relinquish { .. } => "relinquish",
        Request::OpenScope { .. } => "open scope",
        Request::EndScope(_) => "end scope",
        Request::ResumeScope(_) => "resume scope",
        Request::Reserve(_) => "reserve",
        Request::Unreserve(_) => "delete reservation",
        Request::Account { .. } => "accounts",
    }
}

/// The rights the configuration gives beyond root: the controller's own user and `SlurmUser`.
pub(crate) fn operators(
    mut cluster: ClusterConfig,
    own: u32,
    slurm_user: Option<u32>,
) -> ClusterConfig {
    let list = &mut cluster.params.operators;
    list.extend([Some(own), slurm_user].into_iter().flatten());
    list.sort_unstable();
    list.dedup();
    cluster
}

/// Whether a user of another cluster, matched by name to one of this one, may not be served:
/// root, and whoever has an operator's rights here, for their jobs would have them.
fn barred(uid: u32, own: u32, operators: &[u32]) -> bool {
    uid == 0 || (uid != own && operators.contains(&uid))
}

impl Server {
    /// The login name of a user, which accounts go by.
    fn login_name(&mut self, uid: u32) -> Option<Arc<str>> {
        if let Some(name) = self.names.get(&uid) {
            return Some(Arc::clone(name));
        }
        let name: Arc<str> = purr_sys::user::by_uid(uid)?.name.into();
        self.names.insert(uid, Arc::clone(&name));
        Some(name)
    }

    /// The first frame of a connection says what it is for.
    pub(crate) fn greet(&mut self, id: u64, hello: Hello) {
        let Some(uid) = self.peers.get(&id).map(|p| p.end.cred().uid) else {
            return;
        };
        let name = self.login_name(uid);
        let Some(peer) = self.peers.get_mut(&id) else {
            return;
        };
        let (cred, guest) = (peer.end.cred().clone(), peer.end.is_guest());
        // A guest is served as the user it was matched with, and never as an operator.
        let operators = &self.core.config().params.operators;
        let barred = guest && barred(cred.uid, self.uid, operators);
        let served = (self.uid == 0 || cred.uid == self.uid) && !barred;
        let node = !guest && (cred.uid == 0 || cred.uid == self.uid);
        let current = hello.protocol == PROTOCOL;
        let caller = Caller {
            guest,
            name,
            ..cred.clone().into()
        };
        peer.role = match hello.role {
            // Said in a form that every version understands.
            Role::Holder(job) => return self.holder(id, caller, served, job),
            // Its name, which every version begins with, says whose jobs not to give up.
            Role::Node if node && !current => Is::Outdated,
            Role::Node if node => Is::Arriving,
            Role::Node => {
                let why = "only root or the controller's user may run a node daemon";
                self.send(id, &CtlMsg::Refused(why.into()));
                return self.close(id);
            }
            _ if !current => return self.wrong_version(id),
            Role::Client if served => Is::Client(caller),
            Role::Client => Is::Foreign,
            Role::Step if served && cred.uid != u32::MAX => Is::Step(cred),
            Role::Step => {
                let why = format!("asks for a node as user {}, who may not", cred.uid);
                return self.drop_peer(id, Some(why));
            }
        };
    }

    /// Tells a client of another version so.
    pub(crate) fn wrong_version(&mut self, id: u64) {
        let answer = ServerMsg::WrongVersion {
            protocol: PROTOCOL,
            version: env!("CARGO_PKG_VERSION").into(),
        };
        self.send(id, &answer);
        self.close(id);
    }

    /// A node daemon of another version gets no work, but its jobs are not given up while
    /// the hosts of a cluster are upgraded one after the other.
    pub(crate) fn outdated(&mut self, id: u64, name: String) {
        self.handle(Input::Outdated(name), "node registration");
        let version = env!("CARGO_PKG_VERSION");
        let why = format!("the controller is purr {version} with protocol {PROTOCOL}");
        self.send(id, &CtlMsg::Refused(why));
        self.close(id);
    }

    /// The client of an interactive job, which only wants to say that it is there.
    fn holder(&mut self, id: u64, caller: Caller, served: bool, job: JobId) {
        if !served {
            return self.hold_answer(id, false);
        }
        if let Some(peer) = self.peers.get_mut(&id) {
            peer.role = Is::Holder(false);
        }
        let request = Request::Reattach(job);
        self.request(id, caller, request);
    }

    /// What a holder hears: whether its job is there, and `false` once it is over.
    pub(crate) fn hold_answer(&mut self, id: u64, alive: bool) {
        self.send(id, &alive);
        if !alive {
            self.close(id);
        }
    }

    /// Passes a client on to the daemon of a node of this cluster.
    pub(crate) fn relay(&mut self, id: u64, name: &str) {
        let node = self.core.config().nodes.iter().find(|n| n.name == name);
        let Some(node) = node else {
            // The name is the client's: cut short, and quoted so that it cannot start a line.
            let shown: String = name.chars().take(64).collect();
            let why = format!("asks for node {shown:?}, which is not configured");
            return self.drop_peer(id, Some(why));
        };
        // The address comes from the configuration, never from the client.
        let (address, node) = (address(&node.addr, node.port), node.name.clone());
        if self.options.tunnel.is_none() {
            let why = "asks for another host, which needs a cluster key".into();
            return self.drop_peer(id, Some(why));
        }
        let Some((cred, end)) = self.take_step(id) else {
            return;
        };
        let (stream, received, _) = end.into_parts();
        if let Some(tunnel) = &self.options.tunnel {
            tunnel.adopt(stream, received, cred, address, &node);
        }
    }

    pub(crate) fn client(
        &mut self,
        id: u64,
        message: ClientMsg,
        length: usize,
        asked: &mut Asked,
        answers: &mut Answers,
    ) {
        let Some(peer) = self.peers.get_mut(&id) else {
            return;
        };
        // One that does more than hold a scope open is not sent away when it ends.
        peer.visiting &= matches!(message, ClientMsg::Enter { .. });
        let caller = match &peer.role {
            Is::Client(caller) => caller.clone(),
            Is::Refused(why) => {
                let why = (**why).clone();
                return self.turn_away(id, &message, why, answers);
            }
            _ => {
                let why = "this controller serves only its own user";
                let why = ApiError::new(ErrorCode::WrongUser, why);
                return self.turn_away(id, &message, why, answers);
            }
        };
        match message {
            ClientMsg::Submit {
                spec,
                script,
                env,
                test,
                strict,
            } => {
                if caller.cred.uid == u32::MAX || caller.cred.gid == u32::MAX {
                    let answer = refused(ErrorCode::WrongUser, "this cluster has no such user");
                    return self.owe(id, &answer, answers);
                }
                if strict && let Some(why) = self.core.never_starts(&caller, (*spec).clone()) {
                    return self.owe(id, &ServerMsg::Reply(Reply::Refused(why)), answers);
                }
                match self.prepare(&caller, spec, script, env, test) {
                    Ok(spec) => {
                        let request = if test {
                            Request::TestSubmit(spec)
                        } else {
                            Request::Submit(spec)
                        };
                        self.request(id, caller, request);
                    }
                    Err(e) => self.owe(id, &ServerMsg::Reply(Reply::Refused(e)), answers),
                }
            }
            ClientMsg::Request(Request::Submit(_) | Request::TestSubmit(_)) => {
                let why = "jobs are submitted with their script and environment";
                self.owe(id, &refused(ErrorCode::Invalid, why), answers);
            }
            ClientMsg::Request(mut request) => match self.admit(id, &caller, &mut request) {
                Ok(()) => self.request(id, caller, request),
                Err(e) => self.owe(id, &ServerMsg::Reply(Reply::Refused(e)), answers),
            },
            ClientMsg::Query(query) => {
                if let Err(why) = admit::query(&query, self.core.state()) {
                    return self.owe(id, &refused(ErrorCode::Invalid, &why), answers);
                }
                if let Some(peer) = self.peers.get_mut(&id) {
                    peer.held = true;
                    asked.push((id, query, caller, length));
                }
            }
            ClientMsg::Reconfigure | ClientMsg::Shutdown | ClientMsg::ResetStats
                if !self.core.is_operator(&caller) =>
            {
                let why = ErrorCode::AccessDenied.into();
                self.turn_away(id, &message, why, answers);
            }
            ClientMsg::Reconfigure => {
                let result = self.reload();
                self.owe(id, &ServerMsg::Done(result), answers);
            }
            ClientMsg::ResetStats => {
                let (sched, log) = (self.core.scheduler().stats(), self.store.stats());
                self.counters.reset(now(), sched, log);
                self.owe(id, &ServerMsg::Done(Ok(())), answers);
            }
            ClientMsg::Enter { scope, job } => self.enter(id, caller, scope, job, answers),
            ClientMsg::Shutdown => {
                let uid = caller.cred.uid;
                self.log
                    .line(format_args!("user {uid} asked the controller to stop"));
                self.owe(id, &ServerMsg::Done(Ok(())), answers);
                self.begin_stop();
            }
        }
    }

    /// Answers a message that is not carried out: a command with the words of the error,
    /// anything else with the error itself.
    fn turn_away(&mut self, id: u64, message: &ClientMsg, why: ApiError, answers: &mut Answers) {
        let answer = match message {
            ClientMsg::Reconfigure | ClientMsg::Shutdown | ClientMsg::ResetStats => {
                ServerMsg::Done(Err(why.to_string()))
            }
            _ => ServerMsg::Reply(Reply::Refused(why)),
        };
        self.owe(id, &answer, answers);
    }

    /// Confines a connection to a scope, where its user then counts as being. If that is
    /// refused, so is everything it says afterwards: it may already have sent what was meant
    /// to be carried out in the scope and nowhere else.
    fn enter(
        &mut self,
        id: u64,
        caller: Caller,
        scope: String,
        job: Option<JobId>,
        answers: &mut Answers,
    ) {
        // What it followed before, it followed with more to see.
        self.feed.leave(id);
        let checked = admit::scope_path(&scope)
            .map_err(|why| ApiError::new(ErrorCode::Invalid, why))
            .and_then(|()| self.core.may_enter(&caller, &scope));
        let Some(peer) = self.peers.get_mut(&id) else {
            return;
        };
        if let Err(why) = checked {
            peer.role = Is::Refused(Box::new(why.clone()));
            return self.owe(id, &ServerMsg::Reply(Reply::Refused(why)), answers);
        }
        let uid = caller.cred.uid;
        peer.role = Is::Client(Caller {
            scope: Some(scope.clone()),
            ..caller
        });
        // Whoever it is, it is now bounded like any other user: what is in a scope is a
        // program that can run away.
        (peer.trusted, peer.confined, peer.visiting) = (false, true, true);
        let (conn, path) = (ConnId(id), scope);
        let input = Input::Entered {
            conn,
            uid,
            path,
            job,
        };
        self.handle(input, "enter scope");
        self.owe(id, &ServerMsg::Done(Ok(())), answers);
    }

    fn request(&mut self, id: u64, caller: Caller, request: Request) {
        let kind = kind_of(&request);
        let input = Input::Request {
            conn: ConnId(id),
            caller,
            request,
        };
        self.handle(input, kind);
    }

    /// Checks a change before the state machine sees it.
    fn admit(&mut self, id: u64, caller: &Caller, request: &mut Request) -> Result<(), ApiError> {
        let cost = admit::request(request, self.core.state());
        let cost = cost.map_err(|why| ApiError::new(ErrorCode::Invalid, why))?;
        // Finding the jobs is work, of which a user gets only so much in a turn.
        if let Some(peer) = self.peers.get(&id).filter(|p| !p.trusted) {
            self.shares.took(peer.user, cost >> 16);
        }
        // What a change adds to a description is kept in every job it is applied to.
        if let Request::Update { jobs, changes } = request
            && !self.core.is_operator(caller)
        {
            let uid = caller.cred.uid;
            let picked = query::pick(self.core.state(), std::slice::from_ref(jobs));
            let own = picked.iter().filter(|j| j.spec.cred.uid == uid).count();
            let mut encoded = Vec::new();
            purr_net::encode(changes, &mut encoded);
            let more = Size {
                descriptions: (encoded.len() * own) as u64,
                files: 0,
            };
            self.take_up(uid, more)?;
        }
        Ok(())
    }

    /// Notes what a user is about to add to what their jobs take up, unless it is too much.
    fn take_up(&mut self, uid: u32, more: Size) -> Result<(), ApiError> {
        let (state, store) = (self.core.state(), &self.store);
        let count = || {
            let theirs = state.jobs.iter().filter(|j| j.spec.cred.uid == uid);
            quota::count(theirs, |blob| store.blob_len(blob).unwrap_or(0))
        };
        let added = self.quota.add(uid, more, count);
        added.map_err(|why| ApiError::new(ErrorCode::TooManyJobs, why))
    }

    /// Checks a submission and stores its script and environment.
    fn prepare(
        &mut self,
        caller: &Caller,
        mut spec: Box<JobSpec>,
        script: Option<Vec<u8>>,
        env: Vec<u8>,
        test: bool,
    ) -> Result<Box<JobSpec>, ApiError> {
        let invalid = |why: &str| Err(ApiError::new(ErrorCode::Invalid, why));
        if script.as_ref().is_some_and(|s| s.len() > MAX_FILE) {
            return invalid("the batch script is larger than 4 MiB");
        }
        if env.len() > MAX_FILE {
            return invalid("the environment is larger than 4 MiB");
        }
        // Whoever the client says it is, the state machine writes who it is.
        spec.cred = caller.cred.clone();
        let most = self.core.config().params.max_array as usize + 1;
        let tasks = spec.array.as_ref().and_then(|a| a.tasks(most));
        let tasks = tasks.map_or(1, |t| t.len().max(1));
        if let Err(why) = admit::job(&mut spec, &env, tasks) {
            return invalid(&why);
        }
        let mut encoded = Vec::new();
        purr_net::encode(&spec, &mut encoded);
        if encoded.len() > MAX_SPEC {
            return invalid("the job description is larger than 1 MiB");
        }
        if spec.kind == JobKind::Batch && script.is_none() {
            return invalid("a batch job needs a script");
        }
        // Only the controller says where these are.
        (spec.script, spec.env) = (None, BlobId::default());
        if !test {
            if !self.core.is_operator(caller) {
                let files = script.as_ref().map_or(0, Vec::len) + env.len();
                // What is kept of the output counts as what is kept of the description.
                let kept = encoded.len() + spec.tail as usize;
                let more = Size {
                    descriptions: (kept * tasks) as u64,
                    files: files as u64,
                };
                self.take_up(caller.cred.uid, more)?;
            }
            spec.script = script.map(|s| self.store.put_blob(&s));
            spec.env = self.store.put_blob(&env);
            self.stored = true;
        }
        Ok(spec)
    }

    /// Answers a question from the state as it is now. `length` is that of the question.
    pub(crate) fn answer(
        &mut self,
        id: u64,
        query: Query,
        length: usize,
        caller: &Caller,
        answers: &mut Answers,
    ) {
        let started = Instant::now();
        let now = now();
        let operator = self.core.is_operator(caller);
        let viewer = Viewer::new(caller, operator);
        let mut query = query;
        sight::restrict(&mut query, caller, operator);
        let (answer, kind) = match query {
            // To look up the names of users, which a guest is told, may take long.
            Query::Jobs(filter)
                if !filter.jobs.is_empty() && filter.jobs.len() <= INLINE && !viewer.guest =>
            {
                let picked = query::pick(self.core.state(), &filter.jobs);
                // Whole arrays make a listing of their own.
                if picked.len() > INLINE_JOBS {
                    let question = Question::Jobs(filter);
                    return self.ask_reader(id, question, viewer, now, length);
                }
                let mut arrays: Vec<JobId> =
                    picked.iter().filter_map(|j| Some(j.array?.base)).collect();
                arrays.dedup();
                let context = self.context(now, arrays.into_iter());
                let view = query::jobs(context, picked.iter(), &filter, &viewer);
                (ServerMsg::Answer(Answer::Jobs(view)), "query jobs")
            }
            Query::Jobs(filter) => {
                return self.ask_reader(id, Question::Jobs(filter), viewer, now, length);
            }
            Query::History(filter) => {
                let history = self.store.history();
                let question = Question::History(filter, history);
                return self.ask_reader(id, question, viewer, now, length);
            }
            Query::Report(filter) => {
                let snapshot = Box::new(self.report_snapshot(now));
                let question = Question::Report(filter, self.store.history(), snapshot);
                return self.ask_reader(id, question, viewer, now, length);
            }
            Query::Cluster => {
                let view = query::cluster(&self.core, now, &viewer);
                (ServerMsg::Answer(Answer::Cluster(view)), "query cluster")
            }
            Query::Config => {
                let config = Box::new(self.core.config().clone());
                (ServerMsg::Answer(Answer::Config(config)), "query config")
            }
            Query::Scopes(filter) => {
                let scopes = self.core.scopes(&filter);
                (
                    ServerMsg::Answer(Answer::Scopes(now, scopes)),
                    "query scopes",
                )
            }
            Query::Stats => {
                let stats = Box::new(self.stats(now));
                (ServerMsg::Answer(Answer::Stats(stats)), "query stats")
            }
            Query::Accounts => {
                let view = Box::new(self.core.accounts_view());
                (ServerMsg::Answer(Answer::Accounts(view)), "query accounts")
            }
            Query::Priorities => {
                let view = Box::new(self.core.priorities(|job| viewer.sees(job, false)));
                (
                    ServerMsg::Answer(Answer::Priorities(view)),
                    "query priorities",
                )
            }
            Query::Accounting => {
                let active = Answer::Accounting(self.core.accounting_active());
                (ServerMsg::Answer(active), "query accounting")
            }
            Query::Script(job) => (self.script(job, &viewer, caller), "query script"),
            Query::News(filter) => return self.follow(id, filter, answers),
            Query::Explain(job) => {
                let why = Answer::Explained(self.explain(job, &viewer, now));
                (ServerMsg::Answer(why), "query explain")
            }
            Query::Ping => {
                let pong = Answer::Pong {
                    cluster: self.core.config().name.clone(),
                    version: env!("CARGO_PKG_VERSION").into(),
                    host: rustix::system::uname()
                        .nodename()
                        .to_string_lossy()
                        .into_owned(),
                    started: self.core.started(),
                };
                (ServerMsg::Answer(pong), "ping")
            }
        };
        self.counters.request(kind, started.elapsed());
        self.owe(id, &answer, answers);
    }

    fn follow(&mut self, id: u64, filter: NewsFilter, answers: &mut Answers) {
        let Some(peer) = self.peers.get(&id) else {
            return;
        };
        let most = (!peer.trusted).then_some(FOLLOWERS);
        if !self.feed.follow(id, peer.user, filter, most) {
            let why = format!("no more than {FOLLOWERS} connections can follow for one user");
            self.owe(id, &refused(ErrorCode::Invalid, &why), answers);
        }
    }

    fn ask_reader(
        &mut self,
        id: u64,
        question: Question,
        viewer: Viewer,
        now: Time,
        length: usize,
    ) {
        // A question waits its turn with what is needed to answer it, and one user can only
        // have so much of that waiting.
        let Some(peer) = self.peers.get_mut(&id) else {
            return;
        };
        let user = peer.user;
        peer.owed = QUESTION + 16 * length;
        self.account(id);
        if !self.peers.contains_key(&id) {
            return;
        }
        let arrays = self.core.state().arrays.keys().copied();
        let work = Work {
            conn: id,
            user,
            ticket: self.committed,
            context: self.context(now, arrays),
            jobs: self.core.state().jobs.clone(),
            question,
            viewer,
        };
        self.readers.ask(work);
    }

    /// What an answer about jobs needs; `arrays` are those whose task limit it may show.
    fn context(&self, now: Time, arrays: impl Iterator<Item = JobId>) -> Context {
        let meta = &self.core.state().arrays;
        Context {
            now,
            layout: self.layout.clone(),
            nodes: Nodes::of(&self.core),
            planned: self.core.scheduler().planned().to_vec(),
            throttles: arrays
                .filter_map(|id| Some((id, meta.get(&id)?.max_running?)))
                .collect(),
        }
    }

    /// What a report needs of the state besides the jobs.
    fn report_snapshot(&self, now: Time) -> report::Snapshot {
        let nodes = (0..self.core.state().node_names.len())
            .map(|i| self.core.node_config(NodeIdx(i as u32)).cloned())
            .collect();
        report::Snapshot {
            now,
            names: self.layout.names.clone(),
            nodes,
            reservations: self.core.state().reservations.values().cloned().collect(),
        }
    }

    /// Why a job waits, as far as the asker may see it.
    fn explain(&self, id: JobId, viewer: &Viewer, now: Time) -> Vec<Explanation> {
        let jobs = &self.core.state().jobs;
        let seen = |id: JobId, named| jobs.get(id).is_some_and(|j| viewer.sees(j, named));
        if !seen(id, true) {
            return Vec::new();
        }
        let mut why = self.core.explain(id, now);
        for part in &mut why {
            part.after.retain(|&id| seen(id, false));
        }
        why
    }

    fn script(&self, job: JobId, viewer: &Viewer, caller: &Caller) -> ServerMsg {
        let job = self.core.state().jobs.get(job);
        let Some(job) = job.filter(|job| viewer.sees(job, true)) else {
            return ServerMsg::Answer(Answer::Script(None));
        };
        if caller.cred.uid != job.spec.cred.uid && !self.core.is_operator(caller) {
            return refused(ErrorCode::AccessDenied, "");
        }
        match job.spec.script.map(|id| self.store.blob(id)).transpose() {
            Ok(script) => ServerMsg::Answer(Answer::Script(script)),
            Err(e) => refused(
                ErrorCode::Internal,
                &format!("the script cannot be read: {e}"),
            ),
        }
    }

    fn stats(&self, now: Time) -> StatsView {
        use purr_core::job::JobState;
        let jobs = &self.core.state().jobs;
        let count = |state| jobs.iter().filter(|j| j.state == state).count() as u64;
        let scheduler = self.core.scheduler();
        StatsView {
            now,
            started: self.counters.since.unwrap_or(self.core.started()),
            sched: self.counters.sched_since(scheduler.stats()),
            sched_us: self.counters.sched_us,
            queued: scheduler.queued() as u64,
            submitted: self.counters.submitted,
            started_jobs: self.counters.started,
            finished: self.counters.finished,
            pending: count(JobState::Pending),
            running: count(JobState::Running),
            requests: self.counters.requests(),
            log: self.counters.log_since(self.store.stats()),
            rss_kb: rss_kb(),
        }
    }
}

fn rss_kb() -> u64 {
    let statm = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
    let pages = statm
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u64>().ok());
    pages.unwrap_or(0) * rustix::param::page_size() as u64 / 1024
}

#[cfg(test)]
mod tests {
    use super::barred;

    #[test]
    fn a_guest_is_never_one_who_may_run_the_cluster() {
        let (own, operators) = (64030, [1000, 64030]);
        assert!(barred(0, own, &operators));
        assert!(barred(1000, own, &operators), "a configured operator");
        assert!(!barred(1001, own, &operators));
        // A daemon that serves only its own user serves that user from elsewhere too.
        assert!(!barred(own, own, &operators));
    }
}
