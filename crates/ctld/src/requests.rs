//! What clients send: who they are, submissions, requests and questions.

mod artifact;
mod identity;
mod jwt;
mod scron;

use std::sync::Arc;
use std::time::Instant;

use purr_core::cluster::ClusterConfig;
use purr_core::ids::{BlobId, ConnId, JobId, NodeIdx};
use purr_core::machine::{Caller, Core, Input};
use purr_core::msg::{ApiError, CtlMsg, ErrorCode, PROTOCOL, Reply, Request};
use purr_core::news::NewsFilter;
use purr_core::sched::Explanation;
use purr_core::spec::{JobKind, JobSpec};
use purr_core::time::Time;
use purr_core::view::{Answer, Bundle, Query, StatsView};
use purr_net::tunnel::address;
use purr_net::{ClientMsg, ControlOperation, Hello, Role, ServerMsg};

use crate::absent::Nodes;
use crate::admit;
use crate::plugins::job::Submission;
use crate::plugins::{Subject, Waiting};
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

/// Pre-encoded reply frame awaiting durability fencing before delivery.
pub(crate) enum OutFrame {
    Owned(Vec<u8>),
    Shared(Arc<[u8]>),
}

/// Answers the state machine does not give: each connection and its frame.
pub(crate) type Answers = Vec<(u64, OutFrame)>;

/// Questions to answer once the batch is over, with the length each came with.
pub(crate) type Asked = Vec<(u64, Query, Caller, usize)>;

pub(crate) fn refused(code: ErrorCode, why: &str) -> ServerMsg {
    let mut error = ApiError::from(code);
    error.detail = (!why.is_empty()).then(|| why.to_owned());
    ServerMsg::Reply(Reply::Refused(error))
}

fn kind_of(request: &Request) -> &'static str {
    match request {
        Request::Submit(_) | Request::Group(_) | Request::TestSubmit(_) => "submit",
        Request::Cancel { .. } => "cancel",
        Request::Hold { .. } => "hold",
        Request::Release(_) => "release",
        Request::Top(_) => "top",
        Request::Requeue { .. } => "requeue",
        Request::Suspend { .. } => "suspend",
        Request::Update { .. } => "update job",
        Request::UpdateNode { .. } => "update node",
        Request::Reboot(..) => "reboot",
        Request::UpdatePartition { .. } | Request::UpdatePartitionConfig { .. } => {
            "update partition"
        }
        Request::Watch(_) => "watch",
        Request::Reattach(_) => "reattach",
        Request::Relinquish { .. } => "relinquish",
        Request::OpenScope { .. } => "open scope",
        Request::EndScope(_) => "end scope",
        Request::ResumeScope(_) => "resume scope",
        Request::Reserve(_) => "reserve",
        Request::Unreserve(_) => "delete reservation",
        Request::Account { .. } => "accounts",
        Request::Undo(_) => "undo",
        Request::Work { .. } => "work",
        Request::Service(..) => "service",
        Request::Sweep { .. } => "sweep",
        Request::Federation(_) => "federation",
        Request::SetCrontab(_) => "set crontab",
        Request::RemoveCrontab(_) => "remove crontab",
        Request::SetTrigger(_) => "set trigger",
        Request::ClearTrigger(_) => "clear trigger",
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

/// What a submission may be, whoever wrote it: a user, or a plugin that changed it. Drops what
/// is said twice, and returns the length of its description.
pub(crate) fn within_bounds(
    core: &Core,
    spec: &mut JobSpec,
    script: Option<&[u8]>,
    env: &[u8],
) -> Result<usize, String> {
    if script.is_some_and(|s| s.len() > MAX_FILE) {
        return Err("the batch script is larger than 4 MiB".to_owned());
    }
    if env.len() > MAX_FILE {
        return Err("the environment is larger than 4 MiB".to_owned());
    }
    purr_net::bundle::checked(spec, script.unwrap_or_default())?;
    let most = core.config().params.max_array as usize + 1;
    let tasks = spec.array.as_ref().and_then(|a| a.tasks(most));
    let tasks = tasks.map_or(1, |t| t.len().max(1));
    admit::job(spec, env, tasks)?;
    let mut encoded = Vec::new();
    purr_net::encode(spec, &mut encoded);
    if encoded.len() > MAX_SPEC {
        return Err("the job description is larger than 1 MiB".to_owned());
    }
    Ok(encoded.len())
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
        if !current
            && crate::previous::supported(hello.protocol)
            && served
            && !guest
            && hello.role == Role::Client
        {
            peer.protocol = hello.protocol;
            peer.role = Is::Client(Caller {
                guest,
                name,
                ..cred.into()
            });
            return;
        }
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
            Role::SiteSummary(probe) => {
                // Only an authenticated guest tunnel plus controller proof
                // may use the single-response path. Never grant a client role.
                let cfg = self.core.config();
                if guest
                    && let Some(policy) = &cfg.params.federation
                    && let Some(key) = &self.federation_key
                    && let Some(signed) =
                        self.sites
                            .answer(probe, key.key(), policy, &cfg.name, now())
                {
                    self.send(id, &signed);
                }
                return self.close(id);
            }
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
        self.lapse(id);
        let Some(peer) = self.peers.get_mut(&id) else {
            return;
        };
        if !crate::previous::allowed(peer.protocol, &message) {
            return self.wrong_version(id);
        }
        // One that does more than hold a scope open is not sent away when it ends.
        let entering = matches!(message, ClientMsg::Enter { .. } | ClientMsg::Token { .. });
        peer.visiting &= entering;
        let first = !std::mem::replace(&mut peer.spoke, true);
        let caller = match &peer.role {
            Is::Client(caller) => caller.clone(),
            Is::Refused(why) => {
                let why = (**why).clone();
                return self.turn_away(id, &message, why, answers);
            }
            Is::New
            | Is::Foreign
            | Is::Arriving
            | Is::Node(_)
            | Is::Step(_)
            | Is::Holder(_)
            | Is::Outdated
            | Is::TurnedAway => {
                let why = "this controller serves only its own user";
                let why = ApiError::new(ErrorCode::WrongUser, why);
                return self.turn_away(id, &message, why, answers);
            }
        };
        let detailed = matches!(message, ClientMsg::DetailedSubmit { .. });
        if matches!(message, ClientMsg::Request(Request::Reboot(..)))
            && (peer.by_token.is_some() || peer.confined || peer.end.is_guest())
        {
            return self.owe(
                id,
                &refused(
                    ErrorCode::AccessDenied,
                    "a reboot needs an unconfined local operator",
                ),
                answers,
            );
        }
        match message {
            ClientMsg::SiteDirectory { summaries } => {
                let cfg = self.core.config();
                let reply = if caller.scope.is_some()
                    || caller.scoped_token
                    || peer.confined
                    || peer.by_token.is_some()
                    || caller.cred.uid < 1000
                    || caller.cred.uid == u32::MAX
                    || !caller
                        .name
                        .as_deref()
                        .is_some_and(purr_core::federation::valid)
                {
                    refused(
                        ErrorCode::AccessDenied,
                        "site discovery requires an unconfined federation login",
                    )
                } else if let Some(policy) = &cfg.params.federation {
                    let view = self.sites.directory(policy, &cfg.name, summaries, now());
                    ServerMsg::SiteDirectory(Box::new(view))
                } else {
                    refused(ErrorCode::Invalid, "this site has no federated queue")
                };
                self.owe(id, &reply, answers);
            }
            ClientMsg::DetailedSubmit {
                spec,
                script,
                env,
                test,
                strict,
            }
            | ClientMsg::Submit {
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
                let mut caller = Caller { detailed, ..caller };
                let mut spec = spec;
                let mut env = env;
                if spec.res.extras.as_ref().is_some_and(|e| e.run_as.is_some()) {
                    let local_root = self.uid == 0
                        && peer.user == 0
                        && peer.end.cred().uid == 0
                        && !peer.end.is_guest()
                        && peer.by_token.is_none()
                        && !peer.confined;
                    if let Err(e) = identity::resolve(&mut caller, &mut spec, &mut env, local_root)
                    {
                        return self.owe(id, &ServerMsg::Reply(Reply::Refused(e)), answers);
                    }
                }
                match self.check_submission(&caller, spec, script, env) {
                    Ok((job, bytes)) => {
                        let subject = Subject::Submit { job, test, strict };
                        self.consult(Waiting::new(id, caller, subject, bytes), answers);
                    }
                    Err(e) => self.owe(id, &ServerMsg::Reply(Reply::Refused(e)), answers),
                }
            }
            ClientMsg::Publish(run, name, data) => {
                let reply = self
                    .publish(&caller, run, name, &data)
                    .unwrap_or_else(Reply::Refused);
                self.owe(id, &ServerMsg::Reply(reply), answers);
            }
            ClientMsg::Fetch(job, name) => {
                let reply = self
                    .fetch(&caller, job, &name)
                    .unwrap_or_else(Reply::Refused);
                self.owe(id, &ServerMsg::Reply(reply), answers);
            }
            ClientMsg::Group(components) => {
                if caller.cred.uid == u32::MAX || caller.cred.gid == u32::MAX {
                    return self.owe(
                        id,
                        &refused(ErrorCode::WrongUser, "this cluster has no such user"),
                        answers,
                    );
                }
                if !(2..=purr_core::spec::Group::MAX).contains(&components.len()) {
                    return self.owe(
                        id,
                        &refused(ErrorCode::Invalid, "a group needs 2 to 32 components"),
                        answers,
                    );
                }
                let mut bytes = 0;
                let mut jobs = std::collections::VecDeque::new();
                for c in components {
                    if c.spec.dispatch.is_some()
                        || c.spec.service.is_some()
                        || c.spec
                            .res
                            .extras
                            .as_ref()
                            .is_some_and(|e| e.run_as.is_some())
                    {
                        return self.owe(
                            id,
                            &refused(
                                ErrorCode::Invalid,
                                "a service, delegated identity or federation dispatch cannot be a group component",
                            ),
                            answers,
                        );
                    }
                    let script = (c.spec.kind == JobKind::Batch).then_some(c.script);
                    match self.check_submission(&caller, c.spec, script, c.env) {
                        Ok((job, size)) => {
                            bytes += size;
                            jobs.push_back((job, size));
                        }
                        Err(e) => {
                            return self.owe(id, &ServerMsg::Reply(Reply::Refused(e)), answers);
                        }
                    }
                }
                if let Some((job, size)) = jobs.pop_front() {
                    let subject = Subject::Submit {
                        job,
                        test: false,
                        strict: true,
                    };
                    let mut pending = Waiting::new(id, caller, subject, bytes);
                    pending.group = Some(Box::new(crate::plugins::Components {
                        checked: Vec::new(),
                        sibling_bytes: bytes - size,
                        pending: jobs,
                    }));
                    self.consult(pending, answers);
                }
            }
            ClientMsg::Request(Request::Submit(_) | Request::Group(_) | Request::TestSubmit(_)) => {
                let why = "jobs are submitted with their script and environment";
                self.owe(id, &refused(ErrorCode::Invalid, why), answers);
            }
            ClientMsg::Request(Request::Update { jobs, changes }) => {
                self.consult_change(id, caller, jobs, changes, answers);
            }
            ClientMsg::Request(Request::SetCrontab(mut upload)) => {
                match self.store_crontab_blobs(&caller, &mut upload) {
                    Ok(()) => self.request(id, caller, Request::SetCrontab(upload)),
                    Err(e) => self.owe(id, &ServerMsg::Reply(Reply::Refused(e)), answers),
                }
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
            ClientMsg::Reconfigure
            | ClientMsg::Shutdown
            | ClientMsg::ResetStats
            | ClientMsg::DetailedControl(_)
                if !self.core.is_operator(&caller) =>
            {
                let why = ErrorCode::AccessDenied.into();
                self.turn_away(id, &message, why, answers);
            }
            ClientMsg::Reconfigure | ClientMsg::DetailedControl(ControlOperation::Reconfigure) => {
                let result = self.reload();
                self.owe(id, &ServerMsg::Done(result), answers);
            }
            ClientMsg::ResetStats | ClientMsg::DetailedControl(ControlOperation::ResetStats) => {
                let (sched, log) = (self.core.scheduler().stats(), self.store.stats());
                self.counters.reset(now(), sched, log);
                self.owe(id, &ServerMsg::Done(Ok(())), answers);
            }
            ClientMsg::Enter { scope, job } => self.enter(id, caller, scope, job, answers),
            ClientMsg::Token { token, user } => {
                self.token(id, caller, first, &token, user.as_deref(), answers);
            }
            ClientMsg::MintToken {
                user,
                lifespan,
                scope,
            } => self.mint(id, &caller, user, lifespan, scope, answers),
            ClientMsg::Shutdown | ClientMsg::DetailedControl(ControlOperation::Shutdown) => {
                let uid = caller.cred.uid;
                self.log
                    .line(format_args!("user {uid} asked the controller to stop"));
                self.owe(id, &ServerMsg::Done(Ok(())), answers);
                self.begin_stop();
            }
        }
    }

    /// Only the three legacy orders flatten the error to text. DetailedControl
    /// retains the same refusal as every other structured request.
    fn turn_away(&mut self, id: u64, message: &ClientMsg, why: ApiError, answers: &mut Answers) {
        let answer = match message {
            ClientMsg::Reconfigure | ClientMsg::Shutdown | ClientMsg::ResetStats => {
                ServerMsg::Done(Err(why.to_string()))
            }
            ClientMsg::Submit { .. }
            | ClientMsg::Request(_)
            | ClientMsg::Query(_)
            | ClientMsg::Enter { .. }
            | ClientMsg::Token { .. }
            | ClientMsg::MintToken { .. }
            | ClientMsg::Group(_)
            | ClientMsg::DetailedSubmit { .. }
            | ClientMsg::Publish(..)
            | ClientMsg::Fetch(..)
            | ClientMsg::DetailedControl(_)
            | ClientMsg::SiteDirectory { .. } => ServerMsg::Reply(Reply::Refused(why)),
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
        let scope_opened = self
            .core
            .state()
            .scopes
            .get(uid, &scope)
            .filter(|_| caller.scoped_token)
            .map(|s| s.opened);
        peer.role = Is::Client(Caller {
            scope: Some(scope.clone()),
            scope_opened,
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

    pub(crate) fn request(&mut self, id: u64, caller: Caller, request: Request) {
        let is_submit = matches!(&request, Request::Submit(_) | Request::Group(_));
        let before_next = self.core.state().next_job;
        let kind = kind_of(&request);
        let input = Input::Request {
            conn: ConnId(id),
            caller,
            request,
        };
        self.handle(input, kind);
        if is_submit {
            let after_next = self.core.state().next_job;
            if after_next > before_next {
                self.commit_ecosystem_for_new_jobs(before_next..after_next);
            }
        }
    }

    /// Checks a change before the state machine sees it.
    pub(crate) fn admit(
        &mut self,
        id: u64,
        caller: &Caller,
        request: &mut Request,
    ) -> Result<(), ApiError> {
        if let Request::Federation(action) = request {
            let mut frame = Vec::new();
            if !purr_net::encode_within(action, &mut frame, 4096) {
                return Err(ErrorCode::Invalid.into());
            }
            if let purr_core::federation::Action::Fence(grant) = &mut **action {
                self.authorize(caller, grant, true)?;
            }
        }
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

    fn authorize(
        &self,
        caller: &Caller,
        grant: &mut purr_core::federation::Dispatch,
        cancel: bool,
    ) -> Result<(), ApiError> {
        let cfg = self.core.config();
        let valid = self
            .federation_key
            .as_ref()
            .is_some_and(|k| purr_net::federation::open(k.key(), grant));
        if !valid
            || grant.route.site != cfg.name
            || grant.cancel != cancel
            || grant.until <= now()
            || caller.name.as_deref() != Some(grant.route.owner.as_str())
            || caller.scope.is_some()
            || caller.scoped_token
            || !cfg
                .params
                .federation
                .as_ref()
                .is_some_and(|p| grant.route.allowed(p))
        {
            return Err(ErrorCode::AccessDenied.into());
        }
        Ok(())
    }

    /// Checks a submission before anybody else sees it. Returns it with what it takes up.
    fn check_submission(
        &mut self,
        caller: &Caller,
        mut spec: Box<JobSpec>,
        script: Option<Vec<u8>>,
        env: Vec<u8>,
    ) -> Result<(Submission, usize), ApiError> {
        let invalid = |why: &str| Err(ApiError::new(ErrorCode::Invalid, why));
        if spec
            .labels
            .iter()
            .any(|l| l.0 == purr_core::sizing::RECEIPT)
        {
            return invalid("a sizing receipt can be assigned only by the controller");
        }
        if (spec.dispatch.is_some() || spec.service.is_some())
            && spec
                .labels
                .iter()
                .any(|l| l.0 == purr_core::sizing::REQUEST)
        {
            return invalid("automatic sizing needs a local batch submission");
        }
        if let Some(mut grant) = spec.dispatch.take() {
            if spec.group.is_some() || spec.service.is_some() {
                return invalid("a federation dispatch cannot also be a group or service");
            }
            self.authorize(caller, &mut grant, false)?;
            let raw = script.as_deref().ok_or(ErrorCode::BatchOnly)?;
            if raw.len() > MAX_FILE
                || env.len() > MAX_FILE
                || !purr_net::encode_within(&spec, &mut Vec::new(), MAX_SPEC)
            {
                return invalid("federation payload too large");
            }
            let digest = purr_net::federation::fingerprint(&spec, raw, &env)
                .map_err(|e| ApiError::new(ErrorCode::Invalid, e))?;
            if digest != grant.route.digest {
                return invalid("federation dispatch does not match the approved request");
            }
            spec.dispatch = Some(grant);
        }
        // Whoever the client says it is, the state machine writes who it is.
        spec.cred = caller.cred.clone();
        if spec.group.is_some() {
            return invalid("group identity is assigned by the controller");
        }
        spec.res.bind_gpu_owner(
            caller.cred.uid,
            !self.core.config().params.node.gpu_pools.is_empty(),
        );
        // A new submission always goes through this site's active filters.
        // Saved jobs and callers cannot manufacture a controller approval.
        if spec.res.policy_nodes().is_some() {
            spec.res.set_extras(|extras| extras.policy_nodes = None);
        }
        let size = within_bounds(&self.core, &mut spec, script.as_deref(), &env);
        let size = size.map_err(|why| ApiError::new(ErrorCode::Invalid, why))?;
        if spec.kind == JobKind::Batch && script.is_none() {
            return invalid("a batch job needs a script");
        }
        // Plugins see the scope that the job is going to be in.
        spec.scope = spec.scope.or_else(|| caller.scope.clone());
        self.validate_ecosystem_submit(caller, &spec)?;
        let bytes = size + script.as_ref().map_or(0, Vec::len) + env.len();
        Ok((Submission { spec, script, env }, bytes))
    }

    /// Stores the script and environment of a submission that is about to reach the state
    /// machine.
    pub(crate) fn keep_submission(
        &mut self,
        caller: &Caller,
        job: Submission,
        test: bool,
        strict: bool,
    ) -> Result<Box<JobSpec>, ApiError> {
        let Submission {
            mut spec,
            script,
            env,
        } = job;
        // Dry runs and strict checks need the same workload identity as
        // admission. Never accept a client-supplied script identifier.
        spec.script = if self.core.config().params.node.learn_power {
            script.as_deref().map(|s| self.store.preview_blob(s))
        } else {
            None
        };
        // Check what the plugins left us, before charging for or storing any files.
        let opened = spec
            .scope
            .as_deref()
            .and_then(|path| self.core.state().scopes.get(caller.cred.uid, path))
            .map(|scope| scope.opened);
        purr_net::bundle::stamp(
            &mut spec,
            script.as_deref().unwrap_or_default(),
            &self.core.config().name,
            opened,
        )
        .map_err(|why| ApiError::new(ErrorCode::Invalid, why))?;
        self.validate_ecosystem_submit(caller, &spec)?;
        let mut encoded = Vec::new();
        if !purr_net::encode_within(&spec, &mut encoded, MAX_SPEC) {
            return Err(ApiError::new(
                ErrorCode::Invalid,
                "job metadata including provenance exceeds 1 MiB",
            ));
        }
        if strict && let Some(why) = self.core.never_starts(caller, (*spec).clone()) {
            return Err(why);
        }
        // Only the controller says where these are.
        spec.env = BlobId::default();
        if !test {
            if !self.core.is_operator(caller) {
                let files = script.as_ref().map_or(0, Vec::len) + env.len();
                // What is kept of the output counts as what is kept of the description.
                let kept = encoded.len() + spec.tail as usize;
                let most = self.core.config().params.max_array as usize + 1;
                let tasks = spec.array.as_ref().and_then(|a| a.tasks(most));
                let tasks = tasks.map_or(1, |t| t.len().max(1));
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
        // Core::take has already committed this turn's accrual decisions
        // to its output. Answering must not create another journal event.
        let started = Instant::now();
        let now = now();
        let operator = self.core.is_operator(caller);
        let mut viewer = Viewer::new(caller, operator);
        viewer.protocol = self.peers.get(&id).map_or(PROTOCOL, |p| p.protocol);
        let protected = self.core.config().params.node.require_tenant && !operator;
        viewer.tenant_only =
            protected || caller.scoped_token && !self.core.config().params.node.tenants.is_empty();
        // A token for one scope cannot be used to enumerate accounts or inspect
        // cluster-wide reports, even if its user is an administrator.
        if (protected || caller.scoped_token) && matches!(query, Query::Accounts | Query::Report(_))
        {
            let message = if caller.scoped_token {
                "a scoped token cannot read the accounting catalog"
            } else {
                "this identity cannot read the accounting catalog"
            };
            let error = refused(ErrorCode::AccessDenied, message);
            return self.owe(id, &error, answers);
        }
        let mut query = query;
        sight::restrict(&mut query, caller, operator);
        if protected {
            match &mut query {
                Query::News(f) => sight::only(&mut f.uids, viewer.uid),
                Query::History(f) => sight::only(&mut f.uids, viewer.uid),
                Query::Jobs(_)
                | Query::Queue(_)
                | Query::Cluster
                | Query::Config
                | Query::Stats
                | Query::Script(_)
                | Query::Ping
                | Query::Explain(_)
                | Query::Scopes(_)
                | Query::Accounts
                | Query::Priorities
                | Query::Report(_)
                | Query::Accounting
                | Query::Bundle(_)
                | Query::ExportConfig
                | Query::Crontab(_)
                | Query::Triggers(_)
                | Query::Ecosystem => {}
            }
        }
        // Reuse only an already encoded, byte-identical local projection.
        // Keep copying on the controller bounded even when many peers ask
        // at once. `owe_shared_frame` queues the cached reply in `Batch {
        // ticket: self.committed, answers, ... }`, fenced by `flow::ready`.
        // `ReadBatch::lookup` currently returns `&[u8]`, so `Arc::from` still
        // makes one copy until `ReadBatch` exposes a shared `Arc<[u8]>` getter.
        if let Query::Jobs(filter) = &query
            && filter.brief
            && !viewer.guest
            && length <= 4096
            && answers.len() < 16
            && let Some(frame) = self
                .read_batch
                .as_ref()
                .and_then(|b| b.lookup_shared(&viewer, filter, now))
            && frame.len() <= 4 << 20
        {
            self.owe_shared_frame(id, frame, answers);
            self.counters
                .request("query jobs cached", started.elapsed());
            return;
        }
        if let Query::Queue(filter) = &query
            && !viewer.guest
            && viewer.is_unconfined()
            && !viewer.tenant_only
            && filter.is_unfiltered()
            && length <= 4096
            && answers.len() < 16
            && let Some(frame) = self.read_batch.as_ref().and_then(|b| {
                (b.context.planned == self.core.scheduler().planned())
                    .then(|| b.lookup_queue_shared(&viewer, filter, now))
                    .flatten()
            })
            && frame.len() <= crate::reader::MAX_CACHED_FRAME
        {
            self.owe_shared_frame(id, frame, answers);
            self.counters
                .request("query queue cached", started.elapsed());
            return;
        }
        let (answer, kind) = match query {
            // To look up the names of users, which a guest is told, may take long.
            Query::Queue(filter)
                if !filter.jobs.is_empty()
                    && filter.jobs.len() <= INLINE
                    && !viewer.guest
                    && filter
                        .jobs
                        .iter()
                        .all(|sel| query::small_selection(self.core.state(), sel, INLINE)) =>
            {
                let picked = query::pick(self.core.state(), &filter.jobs);
                if picked.len() > INLINE_JOBS {
                    let question = Question::queue(self.core.state(), filter);
                    return self.ask_reader(id, question, viewer, now, length);
                }
                let mut arrays: Vec<JobId> =
                    picked.iter().filter_map(|j| Some(j.array?.base)).collect();
                arrays.dedup();
                let context = self.context(now, arrays.into_iter());
                let view = crate::queue_query::queue(&context, picked.iter(), &filter, &viewer);
                (
                    ServerMsg::Answer(Answer::Queue(Box::new(view))),
                    "query queue",
                )
            }
            Query::Queue(filter) => {
                let question = Question::queue(self.core.state(), filter);
                return self.ask_reader(id, question, viewer, now, length);
            }
            // To look up the names of users, which a guest is told, may take long.
            Query::Jobs(filter)
                if !filter.jobs.is_empty()
                    && filter.jobs.len() <= INLINE
                    && !viewer.guest
                    && filter
                        .jobs
                        .iter()
                        .all(|sel| query::small_selection(self.core.state(), sel, INLINE)) =>
            {
                let picked = query::pick(self.core.state(), &filter.jobs);
                // Whole arrays make a listing of their own.
                if picked.len() > INLINE_JOBS {
                    let question = Question::jobs(self.core.state(), filter);
                    return self.ask_reader(id, question, viewer, now, length);
                }
                let mut arrays: Vec<JobId> =
                    picked.iter().filter_map(|j| Some(j.array?.base)).collect();
                arrays.dedup();
                let context = self.context(now, arrays.into_iter());
                let view = query::jobs(&context, picked.iter(), &filter, &viewer);
                (ServerMsg::Answer(Answer::Jobs(view)), "query jobs")
            }
            Query::Jobs(filter) => {
                let question = Question::jobs(self.core.state(), filter);
                return self.ask_reader(id, question, viewer, now, length);
            }
            Query::History(filter) => {
                let history = self.store.history();
                let question = Question::History(filter, history);
                return self.ask_reader(id, question, viewer, now, length);
            }
            Query::Report(filter) => {
                let snapshot = Box::new(self.report_snapshot(now));
                let question = Question::Report(
                    filter,
                    self.store.history(),
                    self.store.node_history(),
                    snapshot,
                );
                return self.ask_reader(id, question, viewer, now, length);
            }
            Query::Cluster => {
                let snapshot = self
                    .inventory
                    .get_or_insert_with(|| Arc::new(query::inventory(&self.core, now)));
                let question = Question::Cluster(Arc::clone(snapshot));
                return self.ask_reader(id, question, viewer, now, length);
            }
            Query::ExportConfig => {
                let allowed = self.peers.get(&id).is_some_and(|peer| {
                    !peer.confined
                        && !peer.end.is_guest()
                        && peer.by_token.is_none()
                        && (peer.user == 0 || peer.user == self.uid)
                        && peer.user == caller.cred.uid
                }) && !caller.guest
                    && !caller.scoped_token
                    && caller.scope.is_none();
                if !allowed {
                    return self.owe(
                        id,
                        &refused(
                            ErrorCode::AccessDenied,
                            "configuration export requires the local controller owner or root",
                        ),
                        answers,
                    );
                }
                let Some(source) = self.config_source.clone() else {
                    return self.owe(
                        id,
                        &refused(ErrorCode::Invalid, "no loaded configuration file to export"),
                        answers,
                    );
                };
                let snapshot = self
                    .inventory
                    .get_or_insert_with(|| Arc::new(query::inventory(&self.core, now)));
                let question = Question::Export(source, Arc::clone(snapshot));
                return self.ask_reader(id, question, viewer, now, length);
            }
            Query::Config => {
                let mut config = Box::new(self.core.config().clone());
                for tenant in &mut config.params.node.tenants {
                    tenant.redact();
                }
                for policy in config.params.node.gpu_scrub.values_mut() {
                    policy.redact();
                }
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
                let question = Question::Stats(Box::new(self.stats(now)));
                return self.ask_reader(id, question, viewer, now, length);
            }
            Query::Accounts => {
                let mut view = Box::new(self.core.accounts_view());
                view.reader = caller.name.as_deref().map(str::to_owned);
                view.operator = operator;
                view.may_coordinate = !caller.guest && caller.scope.is_none();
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
            Query::Bundle(job) => {
                if self.core.state().jobs.get(job).is_none() {
                    // It has left memory: its record says what it was made of.
                    let history = self.store.history();
                    let question = Question::Bundle(job, history, self.store.bundles());
                    return self.ask_reader(id, question, viewer, now, length);
                }
                (self.bundle(job, &viewer), "query bundle")
            }
            Query::News(filter) => return self.follow(id, filter, caller.scope_opened, answers),
            Query::Explain(job) => {
                let why = Answer::Explained(self.explain(job, &viewer, now));
                (ServerMsg::Answer(why), "query explain")
            }
            Query::Crontab(target) => (self.read_crontab(caller, target), "query crontab"),
            Query::Triggers(filter) => (
                ServerMsg::Answer(Answer::Triggers(self.core.filter_triggers(caller, &filter))),
                "query triggers",
            ),
            Query::Ecosystem => (
                ServerMsg::Answer(Answer::Ecosystem(Box::new(query::ecosystem(
                    &self.core, now,
                )))),
                "query ecosystem",
            ),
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

    fn follow(
        &mut self,
        id: u64,
        filter: NewsFilter,
        scope_opened: Option<Time>,
        answers: &mut Answers,
    ) {
        let Some(peer) = self.peers.get(&id) else {
            return;
        };
        let most = (!peer.trusted).then_some(FOLLOWERS);
        if !self.feed.follow(id, peer.user, filter, scope_opened, most) {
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
        let snapshot = if matches!(
            question,
            Question::Cluster(_) | Question::Stats(_) | Question::Export(..)
        ) {
            // This path needs only the job directory. Avoid copying plans,
            // throttles and absent-node lists for a node-only question.
            let context = Context {
                now,
                layout: self.layout.clone(),
                nodes: Nodes::default(),
                planned: Vec::new(),
                throttles: Vec::new(),
            };
            Arc::new(crate::reader::ReadBatch::new(
                context,
                self.core.state().jobs.clone(),
                self.core.state().applied,
            ))
        } else if let Some(batch) = &self.read_batch {
            Arc::clone(batch)
        } else {
            let mut context = self.context(now, std::iter::empty());
            context.throttles = self
                .core
                .state()
                .arrays
                .iter()
                .filter_map(|(&id, meta)| Some((id, meta.max_running?)))
                .collect();
            let shared = Arc::new(crate::reader::ReadBatch::new(
                context,
                self.core.state().jobs.clone(),
                self.core.state().applied,
            ));
            self.read_batch = Some(Arc::clone(&shared));
            shared
        };
        let work = Work {
            conn: id,
            user,
            ticket: self.committed,
            now,
            snapshot,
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
            node_spans: self.core.state().node_spans.clone(),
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
            Ok(script) => ServerMsg::Answer(Answer::Script(
                script.map(|bytes| purr_net::bundle::script(&bytes).to_vec()),
            )),
            Err(e) => refused(
                ErrorCode::Internal,
                &format!("the script cannot be read: {e}"),
            ),
        }
    }

    fn bundle(&self, job: JobId, viewer: &Viewer) -> ServerMsg {
        let job = self.core.state().jobs.get(job);
        let Some(job) = job.filter(|job| viewer.sees(job, true)) else {
            return refused(ErrorCode::InvalidJobId, "");
        };
        if !viewer.may_rerun(job) {
            return refused(ErrorCode::AccessDenied, "");
        }
        let script = job.spec.script.map(|id| self.store.blob(id)).transpose();
        match (script, self.store.blob(job.spec.env)) {
            (Ok(script), Ok(env)) => {
                let bundle = Bundle { script, env };
                ServerMsg::Answer(Answer::Bundle(Box::new(bundle)))
            }
            (Err(e), _) | (_, Err(e)) => refused(
                ErrorCode::Internal,
                &format!("the job's files cannot be read: {e}"),
            ),
        }
    }

    fn stats(&self, now: Time) -> StatsView {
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
            // The reader counts both states in one pass over this snapshot.
            pending: 0,
            running: 0,
            requests: self.counters.requests(),
            log: self.counters.log_since(self.store.stats()),
            rss_kb: rss_kb(),
            mail: self.core.state().mail.summary(),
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
