//! Talking to the controller.
// GUARDRAIL-ALLOW(DESIGN-PARSE-DONT-VALIDATE): owner=API-DESIGN reason=unrelated emptiness checks on query missing list, error detail, and cluster names

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use purr_core::cluster::ClusterConfig;
use purr_core::ids::JobId;
use purr_core::job::Job;
use purr_core::msg::{ApiError, ErrorCode, JobSel, PROTOCOL, Reply, Request};
use purr_core::queue_view::{QueueFilter, QueueView};
#[cfg(target_os = "linux")]
use purr_core::spec::Cred;
use purr_core::spec::JobSpec;
use purr_core::view::{Answer, ClusterView, HistoryFilter, JobFilter, JobsView, Query};
use purr_net::{ClientMsg, Conn, ControlOperation, Hello, Role, ServerMsg, paths};

use crate::agent;
use crate::read_route::ctl_failover;

/// How long commands wait for a controller that is being restarted.
const RESTART: Duration = Duration::from_secs(5);

/// How long they wait if there is no socket at all, since somebody may have started the daemon
/// just now for the first time.
const START: Duration = Duration::from_secs(1);

/// Why the controller could not be asked.
#[derive(Debug)]
#[non_exhaustive]
pub enum CtlError {
    /// It does not answer.
    Unreachable(io::Error),
    /// It runs another version of purr.
    Version(String),
    /// It will not answer, and says why.
    Refused(ApiError),
    /// It answered something else than was asked.
    Unexpected,
}

impl fmt::Display for CtlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            // People and scripts look for exactly this text.
            Self::Unreachable(_) => {
                f.write_str("Unable to contact slurm controller (connect failure)")
            }
            Self::Version(theirs) => write!(
                f,
                "Incompatible versions of client and server code (controller {theirs}, this command {})",
                env!("CARGO_PKG_VERSION")
            ),
            Self::Refused(why) => {
                write!(f, "{why}")?;
                detail(why).map_or(Ok(()), |d| write!(f, "\n{d}"))
            }
            Self::Unexpected => f.write_str("Unexpected message received"),
        }
    }
}

impl std::error::Error for CtlError {}

impl From<io::Error> for CtlError {
    fn from(e: io::Error) -> Self {
        Self::Unreachable(e)
    }
}

/// A connection to the controller.
// GUARDRAIL-ALLOW(DA-SECRET-DEBUG): owner=API-AUDIT reason=token_pending is a bool flag, no secret bytes held
#[derive(Debug)]
pub struct Controller {
    conn: Conn,
    /// Where a successor is found, unless the connection was made for somebody else: then
    /// whoever made it has to make it again, or the successor is spoken to as ourselves.
    home: Option<Target>,
    /// Socket path currently connected (may be a failover standby rather than `home.socket`).
    active_socket: PathBuf,
    /// Ordered candidate sockets eligible for failover and validated `NotLeader` redirects.
    failover_sockets: Vec<PathBuf>,
    /// Answers to `Token` and `Enter` that are still to come.
    entering: u8,
    /// The first pending answer is a token check rather than a scope entry.
    token_pending: bool,
    /// Why the scope could not be entered, if it could not.
    refused: Option<ApiError>,
    /// What plugins of the site have to say about what was asked.
    notes: Vec<String>,
}

impl Controller {
    /// Connects to the controller of the own cluster.
    ///
    /// # Errors
    /// Returns `CtlError` if connecting to the local controller socket fails.
    pub fn connect() -> Result<Self, CtlError> {
        Target::own().connect()
    }

    /// Waits for the next message.
    ///
    /// # Errors
    /// Returns `CtlError` if scope or token entry is refused, the connection drops, the protocol
    /// version mismatches, or an I/O error occurs.
    pub fn receive(&mut self) -> Result<ServerMsg, CtlError> {
        self.entered()?;
        self.next("stream")
    }

    fn next(&mut self, method: &'static str) -> Result<ServerMsg, CtlError> {
        loop {
            let reply = self.conn.recv()?;
            if let Some(msg) = &reply {
                agent::structured::rpc(method, msg);
            }
            return match reply {
                Some(ServerMsg::Note(line)) => {
                    self.notes.push(line);
                    continue;
                }
                Some(ServerMsg::WrongVersion { version, .. }) => Err(CtlError::Version(version)),
                Some(msg) => {
                    if let ServerMsg::Reply(Reply::Refused(why)) = &msg {
                        agent::heard(why);
                    }
                    Ok(msg)
                }
                None => Err(io::Error::from(io::ErrorKind::UnexpectedEof).into()),
            };
        }
    }

    /// What plugins of the site have said since the last call.
    pub(crate) fn take_notes(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notes)
    }

    /// Waits to be let in with a token and into a scope, if that is still open.
    pub(crate) fn entered(&mut self) -> Result<(), CtlError> {
        while self.entering > 0 {
            self.entering -= 1;
            self.conn.flush()?;
            let method = if std::mem::take(&mut self.token_pending) {
                "authenticate"
            } else {
                "enter_scope"
            };
            match self.next(method)? {
                ServerMsg::Done(Ok(())) => {}
                ServerMsg::Reply(Reply::Refused(why)) => {
                    self.refused.get_or_insert(why);
                }
                ServerMsg::Done(Err(_))
                | ServerMsg::Reply(_)
                | ServerMsg::WrongVersion { .. }
                | ServerMsg::Answer(_)
                | ServerMsg::Note(_)
                | ServerMsg::Token(_)
                | ServerMsg::SiteDirectory(_) => return Err(CtlError::Unexpected),
            }
        }
        let refused = self.refused.clone();
        refused.map_or(Ok(()), |why| Err(CtlError::Refused(why)))
    }

    /// Asks a question.
    ///
    /// # Errors
    /// Returns `CtlError` if the exchange fails, the controller refuses the query, or the reply
    /// is unexpected.
    pub fn ask(&mut self, query: Query) -> Result<Answer, CtlError> {
        let first = self.exchange(&ClientMsg::Query(query))?;
        Self::answered(first)
    }

    /// Waits for a further answer to a question that has several.
    ///
    /// # Errors
    /// Returns `CtlError` if receiving fails, the controller refuses the query, or the message is
    /// not an `Answer`.
    pub fn answer(&mut self) -> Result<Answer, CtlError> {
        let next = self.receive()?;
        Self::answered(next)
    }

    /// The jobs in memory that pass `filter`.
    ///
    /// # Errors
    /// Returns `CtlError` if the query fails, is refused, or does not return `Answer::Jobs`.
    pub fn jobs(&mut self, filter: JobFilter) -> Result<JobsView, CtlError> {
        match self.ask(Query::Jobs(filter))? {
            Answer::Jobs(view) => Ok(view),
            Answer::Queue(_)
            | Answer::Cluster(_)
            | Answer::Config(_)
            | Answer::Stats(_)
            | Answer::History(_)
            | Answer::Script(_)
            | Answer::Pong { .. }
            | Answer::Explained(_)
            | Answer::News(_)
            | Answer::Scopes(..)
            | Answer::Accounts(_)
            | Answer::Priorities(_)
            | Answer::Report(_)
            | Answer::Accounting(_)
            | Answer::Bundle(_)
            | Answer::ConfigFile(..)
            | Answer::Crontab(_)
            | Answer::Triggers(_)
            | Answer::Ecosystem(_) => Err(CtlError::Unexpected),
        }
    }

    /// Compact columnar queue projection for `filter`.
    ///
    /// # Errors
    /// Returns `CtlError` if the query fails, is refused, or does not return `Answer::Queue`.
    pub fn queue(&mut self, filter: QueueFilter) -> Result<QueueView, CtlError> {
        match self.ask(Query::Queue(filter))? {
            Answer::Queue(view) => Ok(*view),
            Answer::Jobs(_)
            | Answer::Cluster(_)
            | Answer::Config(_)
            | Answer::Stats(_)
            | Answer::History(_)
            | Answer::Script(_)
            | Answer::Pong { .. }
            | Answer::Explained(_)
            | Answer::News(_)
            | Answer::Scopes(..)
            | Answer::Accounts(_)
            | Answer::Priorities(_)
            | Answer::Report(_)
            | Answer::Accounting(_)
            | Answer::Bundle(_)
            | Answer::ConfigFile(..)
            | Answer::Crontab(_)
            | Answer::Triggers(_)
            | Answer::Ecosystem(_) => Err(CtlError::Unexpected),
        }
    }

    /// The recorded jobs that pass `filter`, and those still in memory.
    ///
    /// # Errors
    /// Returns `CtlError` if the query fails, is refused, or does not return `Answer::History`.
    pub fn history(&mut self, filter: HistoryFilter) -> Result<JobsView, CtlError> {
        match self.ask(Query::History(filter))? {
            Answer::History(view) => Ok(view),
            Answer::Jobs(_)
            | Answer::Queue(_)
            | Answer::Cluster(_)
            | Answer::Config(_)
            | Answer::Stats(_)
            | Answer::Script(_)
            | Answer::Pong { .. }
            | Answer::Explained(_)
            | Answer::News(_)
            | Answer::Scopes(..)
            | Answer::Accounts(_)
            | Answer::Priorities(_)
            | Answer::Report(_)
            | Answer::Accounting(_)
            | Answer::Bundle(_)
            | Answer::ConfigFile(..)
            | Answer::Crontab(_)
            | Answer::Triggers(_)
            | Answer::Ecosystem(_) => Err(CtlError::Unexpected),
        }
    }

    /// The last run of each of these jobs, by id: from memory, or else from the records.
    /// Those that are in neither are just not there.
    ///
    /// # Errors
    /// Returns `CtlError` if querying in-memory jobs or history records fails.
    pub fn look_up(&mut self, jobs: Vec<JobSel>) -> Result<JobsView, CtlError> {
        let filter = JobFilter {
            jobs,
            ..JobFilter::default()
        };
        let mut view = self.jobs(filter)?;
        if !view.missing.is_empty() {
            let filter = HistoryFilter {
                jobs: std::mem::take(&mut view.missing),
                ..HistoryFilter::default()
            };
            view.jobs.extend(self.history(filter)?.jobs);
        }
        latest(&mut view.jobs);
        Ok(view)
    }

    /// Nodes and partitions.
    ///
    /// # Errors
    /// Returns `CtlError` if the query fails, is refused, or does not return `Answer::Cluster`.
    pub fn cluster(&mut self) -> Result<ClusterView, CtlError> {
        match self.ask(Query::Cluster)? {
            Answer::Cluster(view) => Ok(view),
            Answer::Jobs(_)
            | Answer::Queue(_)
            | Answer::Config(_)
            | Answer::Stats(_)
            | Answer::History(_)
            | Answer::Script(_)
            | Answer::Pong { .. }
            | Answer::Explained(_)
            | Answer::News(_)
            | Answer::Scopes(..)
            | Answer::Accounts(_)
            | Answer::Priorities(_)
            | Answer::Report(_)
            | Answer::Accounting(_)
            | Answer::Bundle(_)
            | Answer::ConfigFile(..)
            | Answer::Crontab(_)
            | Answer::Triggers(_)
            | Answer::Ecosystem(_) => Err(CtlError::Unexpected),
        }
    }

    /// The configuration in use.
    ///
    /// # Errors
    /// Returns `CtlError` if the query fails, is refused, or does not return `Answer::Config`.
    pub fn config(&mut self) -> Result<Box<ClusterConfig>, CtlError> {
        match self.ask(Query::Config)? {
            Answer::Config(config) => Ok(config),
            Answer::Jobs(_)
            | Answer::Queue(_)
            | Answer::Cluster(_)
            | Answer::Stats(_)
            | Answer::History(_)
            | Answer::Script(_)
            | Answer::Pong { .. }
            | Answer::Explained(_)
            | Answer::News(_)
            | Answer::Scopes(..)
            | Answer::Accounts(_)
            | Answer::Priorities(_)
            | Answer::Report(_)
            | Answer::Accounting(_)
            | Answer::Bundle(_)
            | Answer::ConfigFile(..)
            | Answer::Crontab(_)
            | Answer::Triggers(_)
            | Answer::Ecosystem(_) => Err(CtlError::Unexpected),
        }
    }

    /// A race assertion and its submission must use the same authenticated
    /// connection. Never reconnect and resend the job without its assertion.
    pub(crate) fn race_scope(
        &mut self,
        path: &str,
    ) -> Result<Option<purr_core::scope::Scope>, CtlError> {
        use purr_core::view::{ME, ScopeFilter};
        self.home = None;
        let filter = ScopeFilter {
            uid: Some(ME),
            within: Some(path.to_owned()),
        };
        let Answer::Scopes(_, views) = self.ask(Query::Scopes(filter))? else {
            return Err(CtlError::Unexpected);
        };
        Ok(views.into_iter().find(|v| v.path == path).map(|v| v.scope))
    }

    /// The batch script of a job, if it has one.
    ///
    /// # Errors
    /// Returns `CtlError` if the query fails, is refused, or does not return `Answer::Script`.
    pub fn script(&mut self, job: JobId) -> Result<Option<Vec<u8>>, CtlError> {
        match self.ask(Query::Script(job))? {
            Answer::Script(script) => Ok(script),
            Answer::Jobs(_)
            | Answer::Queue(_)
            | Answer::Cluster(_)
            | Answer::Config(_)
            | Answer::Stats(_)
            | Answer::History(_)
            | Answer::Pong { .. }
            | Answer::Explained(_)
            | Answer::News(_)
            | Answer::Scopes(..)
            | Answer::Accounts(_)
            | Answer::Priorities(_)
            | Answer::Report(_)
            | Answer::Accounting(_)
            | Answer::Bundle(_)
            | Answer::ConfigFile(..)
            | Answer::Crontab(_)
            | Answer::Triggers(_)
            | Answer::Ecosystem(_) => Err(CtlError::Unexpected),
        }
    }

    fn answered(message: ServerMsg) -> Result<Answer, CtlError> {
        match message {
            ServerMsg::Answer(answer) => Ok(answer),
            ServerMsg::Reply(Reply::Refused(why)) => Err(CtlError::Refused(why)),
            ServerMsg::Reply(_)
            | ServerMsg::WrongVersion { .. }
            | ServerMsg::Done(_)
            | ServerMsg::Note(_)
            | ServerMsg::Token(_)
            | ServerMsg::SiteDirectory(_) => Err(CtlError::Unexpected),
        }
    }

    /// Makes a request and returns the direct answer. Further events, if any, follow with
    /// [`Self::receive`].
    ///
    /// # Errors
    /// Returns `CtlError` if the exchange fails or the controller sends a non-`Reply` message.
    pub fn request(&mut self, request: Request) -> Result<Reply, CtlError> {
        self.reply(&ClientMsg::Request(request))
    }

    pub(crate) fn needs_inventory(spec: &JobSpec) -> bool {
        spec.res
            .nodelist
            .iter()
            .chain(&spec.res.exclude)
            .chain(&spec.partitions)
            .any(|n| crate::glob::magic(n))
    }

    /// Resolve against the chosen controller, under the same credentials as
    /// the ensuing request. No other cluster or local config provides names.
    pub(crate) fn resolve_submission(&mut self, spec: &mut JobSpec) -> Result<(), CtlError> {
        if !Self::needs_inventory(spec) {
            return Ok(());
        }
        let view = self.cluster()?;
        let names: Vec<_> = view.nodes.iter().map(|n| n.config.name.as_str()).collect();
        let bad = |why| CtlError::Refused(ApiError::new(ErrorCode::InvalidNodeName, why));
        for list in [&mut spec.res.nodelist, &mut spec.res.exclude] {
            if list.iter().any(|n| crate::glob::magic(n)) {
                *list = crate::glob::resolve(list, &names).map_err(bad)?;
            }
        }
        if spec.partitions.iter().any(|n| crate::glob::magic(n)) {
            spec.partitions = crate::glob::partitions(&spec.partitions, &view).map_err(|why| {
                CtlError::Refused(ApiError::new(ErrorCode::InvalidPartition, why))
            })?;
        }
        Ok(())
    }

    /// Submits a job, or only checks it. If it is `strict`, one that could never start because of
    /// the limits of its partitions is refused, and not left waiting as Slurm does.
    ///
    /// # Errors
    /// Returns `CtlError` if inventory glob resolution fails, the exchange fails, or the reply is
    /// unexpected.
    pub fn submit(
        &mut self,
        mut spec: JobSpec,
        script: Option<Vec<u8>>,
        env: Vec<u8>,
        (test, strict): (bool, bool),
    ) -> Result<Reply, CtlError> {
        self.resolve_submission(&mut spec)?;
        let spec = Box::new(spec);
        if agent::structured::client() {
            return self.reply(&ClientMsg::DetailedSubmit {
                spec,
                script,
                env,
                test,
                strict,
            });
        }
        self.reply(&ClientMsg::Submit {
            spec,
            script,
            env,
            test,
            strict,
        })
    }

    pub(crate) fn reply(&mut self, msg: &ClientMsg) -> Result<Reply, CtlError> {
        match self.exchange(msg)? {
            ServerMsg::Reply(reply) => Ok(reply),
            ServerMsg::WrongVersion { .. }
            | ServerMsg::Answer(_)
            | ServerMsg::Done(_)
            | ServerMsg::Note(_)
            | ServerMsg::Token(_)
            | ServerMsg::SiteDirectory(_) => Err(CtlError::Unexpected),
        }
    }

    pub(crate) fn directory(
        &mut self,
        summaries: bool,
    ) -> Result<purr_net::sites::Directory, CtlError> {
        match self.exchange(&ClientMsg::SiteDirectory { summaries })? {
            ServerMsg::SiteDirectory(view) => Ok(*view),
            ServerMsg::Reply(Reply::Refused(error)) => Err(CtlError::Refused(error)),
            ServerMsg::Reply(_)
            | ServerMsg::WrongVersion { .. }
            | ServerMsg::Answer(_)
            | ServerMsg::Done(_)
            | ServerMsg::Note(_)
            | ServerMsg::Token(_) => Err(CtlError::Unexpected),
        }
    }

    /// Sends a message and waits for the answer.
    ///
    /// A controller that is being replaced may close a connection without having read it to the
    /// end, which the kernel tells for one on this host. Then nothing of what was asked has
    /// happened and its successor is asked. A question can be repeated in any case. When
    /// multiple HA controllers are configured, `NotLeader` refusals redirect across validated
    /// candidates.
    fn exchange(&mut self, msg: &ClientMsg) -> Result<ServerMsg, CtlError> {
        let guarded = matches!(msg, ClientMsg::DetailedControl(_))
            || agent::structured::client() && !matches!(msg, ClientMsg::Query(_));
        let Some(home) = self.home.clone() else {
            self.entered()?;
            return self.attempt(msg);
        };
        let candidates = self.failover_sockets.clone();
        let scope = agent::scope().filter(|_| home.is_own());
        let failed_sock = self.active_socket.clone();
        if !matches!(msg, ClientMsg::Query(_)) {
            // Nothing is to change before it is clear that this connection is where it
            // should be. Until then nothing was asked, and a successor can be.
            let entry = self.entered();
            if matches!(entry, Err(CtlError::Unreachable(_))) {
                *self = home.reconnect_for_failover(&candidates, scope.as_deref(), &failed_sock)?;
            } else if guarded {
                // A rejected version or malformed greeting consumed the
                // pending answer. Checking again cannot recover that error.
                entry?;
            }
            self.entered()?;
        }
        let mut tracker = ctl_failover::new_redirect_tracker(&self.active_socket);
        let mut tried = std::collections::BTreeSet::new();
        tried.insert(self.active_socket.clone());

        let mut response = self.attempt(msg);
        if !matches!(msg, ClientMsg::DetailedControl(_)) && candidates.len() > 1 {
            while let Some((epoch, leader_hint)) = match &response {
                Ok(ServerMsg::Reply(Reply::Refused(why))) | Err(CtlError::Refused(why)) => {
                    ctl_failover::not_leader_hint(why)
                }
                _ => None,
            } {
                let Some((next_sock, delay)) = ctl_failover::select_next_redirect_socket(
                    &mut tracker,
                    &candidates,
                    &tried,
                    epoch,
                    leader_hint.as_deref(),
                ) else {
                    break;
                };
                if !delay.is_zero() {
                    std::thread::sleep(delay);
                }
                tried.insert(next_sock.clone());
                match home.enter_at(&next_sock, scope.as_deref(), candidates.clone()) {
                    Ok(next_ctl) => {
                        *self = next_ctl;
                        response = self.attempt(msg);
                    }
                    Err(err @ CtlError::Unreachable(_)) => {
                        response = Err(err);
                    }
                    Err(other) => return Err(other),
                }
            }
        }
        // After sending a structured mutation there is no safe way to tell
        // whether the controller committed it before the connection closed.
        // Reconnecting during authentication above is still safe.
        if guarded {
            return response;
        }
        let Err(CtlError::Unreachable(e)) = &response else {
            return response;
        };
        let is_query = matches!(msg, ClientMsg::Query(_));
        let closed = matches!(
            e.kind(),
            io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe
        ) || (is_query && e.kind() == io::ErrorKind::UnexpectedEof);
        // The caller has set a time for the answer, and that is over.
        let late = matches!(
            e.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        );
        let unread = closed && home.is_own();
        if late || !unread && !is_query {
            return response;
        }
        *self = home.reconnect_for_failover(&candidates, scope.as_deref(), &self.active_socket)?;
        self.attempt(msg)
    }

    fn attempt(&mut self, msg: &ClientMsg) -> Result<ServerMsg, CtlError> {
        let method = if agent::structured::client() {
            agent::structured::method(msg)
        } else {
            ""
        };
        let answer = self.conn.send(msg).map_err(CtlError::from).and_then(|()| {
            self.entered()?;
            self.next(method)
        });
        if matches!(msg, ClientMsg::DetailedControl(_))
            && !matches!(
                answer,
                Ok(ServerMsg::Done(_) | ServerMsg::Reply(Reply::Refused(_)))
                    | Err(CtlError::Version(_) | CtlError::Refused(_))
            )
        {
            agent::structured::uncertain_control(method);
        }
        answer
    }

    /// Has a token made.
    ///
    /// # Errors
    /// Returns `CtlError` if the exchange fails, the controller refuses to mint a token, or the
    /// reply is unexpected.
    pub fn token(&mut self, ask: &ClientMsg) -> Result<String, CtlError> {
        match self.exchange(ask)? {
            ServerMsg::Token(token) => Ok(token),
            ServerMsg::Reply(Reply::Refused(why)) => Err(CtlError::Refused(why)),
            ServerMsg::Reply(_)
            | ServerMsg::WrongVersion { .. }
            | ServerMsg::Answer(_)
            | ServerMsg::Done(_)
            | ServerMsg::Note(_)
            | ServerMsg::SiteDirectory(_) => Err(CtlError::Unexpected),
        }
    }

    /// Sends an administrative order. Opt-in structured refusals are never
    /// retried as legacy orders, even if the peer closes the connection.
    ///
    /// # Errors
    /// Returns `CtlError` if `msg` is not an administrative operation, the exchange fails, a
    /// structured request is refused, or the reply is unexpected.
    pub fn command(&mut self, msg: &ClientMsg) -> Result<Result<(), String>, CtlError> {
        let detailed;
        let msg = if agent::structured::client() {
            detailed = ClientMsg::DetailedControl(match msg {
                ClientMsg::Reconfigure => ControlOperation::Reconfigure,
                ClientMsg::Shutdown => ControlOperation::Shutdown,
                ClientMsg::ResetStats => ControlOperation::ResetStats,
                ClientMsg::DetailedControl(op) => *op,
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
                | ClientMsg::SiteDirectory { .. } => return Err(CtlError::Unexpected),
            });
            &detailed
        } else {
            msg
        };
        match self.exchange(msg)? {
            ServerMsg::Done(result) => Ok(result),
            ServerMsg::Reply(Reply::Refused(why))
                if matches!(msg, ClientMsg::DetailedControl(_)) =>
            {
                Err(CtlError::Refused(why))
            }
            ServerMsg::Reply(_)
            | ServerMsg::WrongVersion { .. }
            | ServerMsg::Answer(_)
            | ServerMsg::Note(_)
            | ServerMsg::Token(_)
            | ServerMsg::SiteDirectory(_) => Err(CtlError::Unexpected),
        }
    }

    /// The connection, for polling and timeouts.
    #[must_use]
    pub const fn conn(&self) -> &Conn {
        &self.conn
    }
}

/// Orders jobs by id and keeps the last run of each.
pub(crate) fn latest(jobs: &mut Vec<Arc<Job>>) {
    jobs.sort_by_key(|j| (j.id, std::cmp::Reverse(j.attempt)));
    jobs.dedup_by_key(|j| j.id);
}

/// The explanation the controller added to an error, for a second line after Slurm's text. The
/// reason of a plugin's refusal is the text itself.
#[must_use]
pub fn detail(e: &ApiError) -> Option<&str> {
    let worded = e.code == ErrorCode::Rejected;
    e.detail.as_deref().filter(|d| !worded && !d.is_empty())
}

/// How long to wait for a controller that did not answer like this, since the first attempt.
fn patience(why: &CtlError) -> Duration {
    match why {
        CtlError::Unreachable(e) if e.kind() == io::ErrorKind::ConnectionRefused => RESTART,
        CtlError::Unreachable(e) if e.kind() == io::ErrorKind::NotFound => START,
        _ => Duration::ZERO,
    }
}

/// Nobody listens at a socket.
fn absent(e: &io::Error) -> bool {
    use io::ErrorKind::{ConnectionRefused, NotFound};
    matches!(e.kind(), NotFound | ConnectionRefused)
}

/// A cluster that commands can be sent to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    /// `ClusterName`.
    pub name: String,
    socket: PathBuf,
}

impl Target {
    /// The cluster of this host. Its name is not known without asking and left empty.
    #[must_use]
    pub fn own() -> Self {
        Self {
            name: String::new(),
            socket: paths::controller(&paths::find_run_dir()),
        }
    }

    /// True for the cluster of this host, whose daemons are reached directly.
    #[must_use]
    pub fn is_own(&self) -> bool {
        self.socket == Self::own().socket
    }

    /// Connects to the controller of this cluster. If it is just being started, waits for it.
    ///
    /// When multiple HA controllers are configured, transparently fails over across ordered
    /// standby sockets before returning an unreachable error.
    ///
    /// # Errors
    /// Returns `CtlError` if connecting still fails after waiting for restart, startup, or
    /// failover.
    pub fn connect(&self) -> Result<Controller, CtlError> {
        let candidates = ctl_failover::failover_sockets_for(&self.socket, self.is_own());
        if candidates.len() <= 1 {
            let asked = Instant::now();
            let mut retry_delay = Duration::from_millis(2);
            loop {
                match self.try_connect() {
                    Err(why) if asked.elapsed() < patience(&why) => {
                        std::thread::sleep(retry_delay);
                        retry_delay = retry_delay.saturating_mul(2).min(Duration::from_millis(20));
                    }
                    connected => {
                        if let Err(error) = &connected {
                            agent::structured::connection_error(error);
                        }
                        return connected;
                    }
                }
            }
        }
        let scope = agent::scope().filter(|_| self.is_own());
        match self.connect_candidates(&candidates, scope.as_deref(), None, RESTART) {
            Ok(ctl) => Ok(ctl),
            Err(error) => {
                agent::structured::connection_error(&error);
                Err(error)
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn from_socket_for_test(socket: PathBuf) -> Self {
        Self {
            name: String::new(),
            socket,
        }
    }

    #[cfg(test)]
    pub(crate) fn connect_with_candidates(
        &self,
        candidates: &[PathBuf],
        scope: Option<&str>,
        budget: Duration,
    ) -> Result<Controller, CtlError> {
        self.connect_candidates(candidates, scope, None, budget)
    }

    fn reconnect_for_failover(
        &self,
        candidates: &[PathBuf],
        scope: Option<&str>,
        failed: &Path,
    ) -> Result<Controller, CtlError> {
        if candidates.len() <= 1 {
            return self.connect();
        }
        self.connect_candidates(candidates, scope, Some(failed), RESTART)
    }

    fn connect_candidates(
        &self,
        candidates: &[PathBuf],
        scope: Option<&str>,
        skip_first: Option<&Path>,
        budget: Duration,
    ) -> Result<Controller, CtlError> {
        let asked = Instant::now();
        let mut round = 0_usize;
        let mut retry_delay = Duration::from_millis(2);
        loop {
            let mut last_err = None;
            let ordered = candidates
                .iter()
                .filter(|sock| round > 0 || skip_first != Some(sock.as_path()));
            for sock in ordered {
                match self.enter_at(sock, scope, candidates.to_vec()) {
                    Ok(ctl) => return Ok(ctl),
                    Err(why @ CtlError::Unreachable(_)) => last_err = Some(why),
                    Err(other) => return Err(other),
                }
            }
            let err = last_err
                .unwrap_or_else(|| CtlError::Unreachable(io::Error::from(io::ErrorKind::NotFound)));
            if asked.elapsed() >= budget || !matches!(err, CtlError::Unreachable(_)) {
                return Err(err);
            }
            round = round.saturating_add(1);
            std::thread::sleep(retry_delay);
            retry_delay = retry_delay.saturating_mul(2).min(Duration::from_millis(20));
        }
    }

    /// Like [`Self::connect`], but without waiting.
    ///
    /// # Errors
    /// Returns `CtlError` if connecting to the socket or queuing the initial greeting fails.
    pub fn try_connect(&self) -> Result<Controller, CtlError> {
        // Nothing is entered in other clusters.
        let scope = agent::scope().filter(|_| self.is_own());
        let candidates = ctl_failover::failover_sockets_for(&self.socket, self.is_own());
        if candidates.len() <= 1 {
            return self.enter(scope.as_deref());
        }
        let mut last_err = None;
        for sock in &candidates {
            match self.enter_at(sock, scope.as_deref(), candidates.clone()) {
                Ok(ctl) => return Ok(ctl),
                Err(why @ CtlError::Unreachable(_)) => last_err = Some(why),
                Err(other) => return Err(other),
            }
        }
        Err(last_err
            .unwrap_or_else(|| CtlError::Unreachable(io::Error::from(io::ErrorKind::NotFound))))
    }

    /// Connects, and on the way shows the token of `SLURM_JWT` and goes into a scope. Whatever is
    /// asked first goes out together with that, so it takes no round trip more than without.
    pub(crate) fn enter(&self, scope: Option<&str>) -> Result<Controller, CtlError> {
        self.enter_at(&self.socket, scope, vec![self.socket.clone()])
    }

    pub(crate) fn enter_at(
        &self,
        socket: &Path,
        scope: Option<&str>,
        failover_sockets: Vec<PathBuf>,
    ) -> Result<Controller, CtlError> {
        let mut conn = Self::greet_at(socket, Role::Client)?;
        // As in Slurm, a token that is set is used and has to be good. It was signed with the
        // key of this cluster, so others are shown none.
        let token = self.is_own().then(|| std::env::var_os("SLURM_JWT"));
        let token = token.flatten().map(|token| ClientMsg::Token {
            token: token.to_string_lossy().into_owned(),
            user: None,
        });
        if let Some(token) = &token {
            conn.queue(token);
        }
        if let Some(scope) = scope {
            conn.queue(&ClientMsg::Enter {
                scope: scope.to_owned(),
                job: agent::surrounding_job(),
            });
        }
        let answers = u8::from(token.is_some()) + u8::from(scope.is_some());
        Ok(self.controller_at(
            conn,
            answers,
            token.is_some(),
            socket.to_path_buf(),
            failover_sockets,
        ))
    }

    fn controller(&self, conn: Conn, entering: u8, token_pending: bool) -> Controller {
        self.controller_at(
            conn,
            entering,
            token_pending,
            self.socket.clone(),
            vec![self.socket.clone()],
        )
    }

    fn controller_at(
        &self,
        conn: Conn,
        entering: u8,
        token_pending: bool,
        active_socket: PathBuf,
        failover_sockets: Vec<PathBuf>,
    ) -> Controller {
        Controller {
            conn,
            home: Some(self.clone()),
            active_socket,
            failover_sockets,
            entering,
            token_pending,
            refused: None,
            notes: Vec::new(),
        }
    }

    /// Federation work stays on the connection whose roster was verified.
    /// A new connection must repeat the identity check before any action.
    pub(crate) fn federation(&self) -> Result<Controller, CtlError> {
        if agent::scope().is_some() || std::env::var_os("SLURM_JWT").is_some() {
            return Err(CtlError::Refused(ErrorCode::AccessDenied.into()));
        }
        let stream = purr_net::sites::connect_now(&self.socket)?;
        stream.set_nonblocking(false)?;
        let mut conn = Conn::new(stream);
        conn.queue(&Hello {
            protocol: PROTOCOL,
            role: Role::Client,
        });
        let mut controller = self.controller(conn, 0, false);
        controller.home = None;
        Ok(controller)
    }

    /// Connects for somebody else than this process, as the REST server does: nothing of the
    /// environment is used, and the connection is never made anew by itself. `vouch` says whom
    /// it is from, which the controller believes from root and from its own user, and `token`
    /// whom it speaks for.
    ///
    /// # Errors
    /// Returns `CtlError` if connecting fails or `vouch` requests acting for another user without
    /// root or controller-user credentials.
    #[cfg(target_os = "linux")]
    pub fn connect_for(
        &self,
        vouch: Option<Cred>,
        token: Option<(String, Option<String>)>,
    ) -> Result<Controller, CtlError> {
        let asked = Instant::now();
        let mut conn = loop {
            match Conn::connect(&self.socket).map_err(CtlError::from) {
                Err(why) if asked.elapsed() < patience(&why) => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                connected => break connected?,
            }
        };
        if let Some(cred) = vouch {
            let own = rustix::process::geteuid().as_raw();
            let theirs = rustix::net::sockopt::socket_peercred(conn.stream());
            if own == 0 || theirs.is_ok_and(|c| c.uid.as_raw() == own) {
                conn.vouch(cred);
            } else if cred.uid != own {
                let why = "only root and the controller's user can speak for others";
                let why = ApiError::new(ErrorCode::AccessDenied, why);
                return Err(CtlError::Refused(why));
            }
        }
        conn.queue(&Hello {
            protocol: PROTOCOL,
            role: Role::Client,
        });
        let entering = u8::from(token.is_some());
        if let Some((token, user)) = token {
            conn.queue(&ClientMsg::Token { token, user });
        }
        let mut made = self.controller(conn, entering, entering != 0);
        made.home = None;
        Ok(made)
    }

    /// Connects to the node daemon of a node of this cluster on another host. Whatever is sent
    /// next is for that daemon. The way leads through the gate of this host; another cluster,
    /// or a host without a gate, is reached by way of the controller.
    ///
    /// # Errors
    /// Returns an `io::Error` if connecting to the gate or controller or sending `name` fails.
    pub fn node(&self, name: &str) -> io::Result<Conn> {
        let mut conn = self.node_queued(name)?;
        conn.flush()?;
        Ok(conn)
    }

    /// Connects to the node daemon of `name` with the target node name queued in the outbound
    /// frame buffer so the caller's opening `Knock` flushes in the same write and piggybacks
    /// directly onto the tunnel handshake's initial sealed payload.
    pub(crate) fn node_queued(&self, name: &str) -> io::Result<Conn> {
        if self.is_own() {
            match Conn::connect(&paths::gate(&paths::find_run_dir())) {
                Ok(mut conn) => {
                    conn.queue(name);
                    return Ok(conn);
                }
                Err(e) if absent(&e) => {}
                Err(e) => return Err(e),
            }
            let candidates = ctl_failover::failover_sockets_for(&self.socket, true);
            if candidates.len() > 1 {
                let mut last_err = None;
                for sock in &candidates {
                    match Self::greet_at(sock, Role::Step) {
                        Ok(mut conn) => {
                            conn.queue(name);
                            return Ok(conn);
                        }
                        Err(e) if absent(&e) => last_err = Some(e),
                        Err(e) => return Err(e),
                    }
                }
                return Err(last_err.unwrap_or_else(|| io::Error::from(io::ErrorKind::NotFound)));
            }
        }
        let mut conn = self.greet(Role::Step)?;
        conn.queue(name);
        Ok(conn)
    }

    /// Tells a controller of another version that the client of an interactive job is still
    /// there, and goes on doing so as long as the connection is open. The controller sends one
    /// `bool` at once and another one at the end of the job: whether the job exists.
    ///
    /// # Errors
    /// Returns an `io::Error` if connecting, queuing the greeting, or flushing fails.
    pub fn hold(&self, job: JobId) -> io::Result<Conn> {
        let mut conn = self.greet(Role::Holder(job))?;
        conn.flush()?;
        Ok(conn)
    }

    fn greet(&self, role: Role) -> io::Result<Conn> {
        Self::greet_at(&self.socket, role)
    }

    fn greet_at(socket: &Path, role: Role) -> io::Result<Conn> {
        let mut conn = Conn::connect(socket)?;
        conn.queue(&Hello {
            protocol: PROTOCOL,
            role,
        });
        Ok(conn)
    }
}

/// Resolves the value of `--clusters`: names separated by commas, or `all`.
///
/// The daemon of this host keeps a socket for every other cluster it knows, so the list needs
/// no configuration file and no answer from the clusters themselves.
///
/// # Errors
/// Says which name is not known here and which are.
// GUARDRAIL-ALLOW(DESIGN-STRINGLY-ERR): owner=API-DESIGN reason=preserves CLI error contract
pub fn clusters(list: &str) -> Result<Vec<Target>, String> {
    resolve(list, &paths::find_run_dir(), || match Controller::connect()
        .and_then(|mut c| c.ask(Query::Ping))
    {
        Ok(Answer::Pong { cluster, .. }) => Some(cluster),
        _ => None,
    })
}

/// Use the identity just verified on the local connection. Missing peer
/// sockets are handled per site, without a second blocking ping.
pub(crate) fn federation_targets(own: String) -> Result<Vec<Target>, String> {
    resolve("all", &paths::find_run_dir(), || Some(own))
}

fn resolve(
    list: &str,
    run_dir: &Path,
    own_name: impl FnOnce() -> Option<String>,
) -> Result<Vec<Target>, String> {
    let mut known: Vec<Target> = std::fs::read_dir(run_dir.join("clusters"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let name = name.strip_suffix(".sock")?.to_owned();
            let socket = entry.path();
            Some(Target { name, socket })
        })
        .collect();
    // Without an answer the own cluster is still there, only its name is not. Where this host
    // belongs to none, its own socket leads to one of the others, which is listed once.
    let name = paths::leads_to(run_dir).or_else(own_name);
    let name = name.unwrap_or_default();
    known.retain(|t| !t.name.eq_ignore_ascii_case(&name));
    known.push(Target {
        name,
        socket: paths::controller(run_dir),
    });
    known.sort_by(|a, b| a.name.cmp(&b.name));
    if list.eq_ignore_ascii_case("all") {
        return Ok(known);
    }
    let mut chosen: Vec<Target> = Vec::new();
    let patterns = purr_core::hostlist::patterns(list, 10_000, false)
        .ok_or_else(|| format!("invalid cluster list: {list}"))?;
    for name in patterns {
        let mut matched = false;
        for target in known
            .iter()
            .filter(|t| !t.name.is_empty() && crate::glob::matches(&name, &t.name, true))
        {
            matched = true;
            if !chosen.contains(target) {
                chosen.push(target.clone());
            }
        }
        if !matched {
            let known: Vec<&str> = known.iter().map(|t| t.name.as_str()).collect();
            let known = known.join(", ");
            return Err(format!("No cluster '{name}' is known here, only: {known}"));
        }
    }
    Ok(chosen)
}

#[cfg(test)]
mod tests;
