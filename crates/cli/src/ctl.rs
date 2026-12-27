//! Talking to the controller.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use purr_core::cluster::ClusterConfig;
use purr_core::ids::JobId;
use purr_core::job::Job;
use purr_core::msg::{ApiError, JobSel, PROTOCOL, Reply, Request};
use purr_core::spec::JobSpec;
use purr_core::view::{Answer, ClusterView, HistoryFilter, JobFilter, JobsView, Query};
use purr_net::{ClientMsg, Conn, Hello, Role, ServerMsg, paths};

use crate::agent;

/// How long commands wait for a controller that is being restarted.
const RESTART: Duration = Duration::from_secs(5);

/// How long they wait if there is no socket at all, since somebody may have started the daemon
/// just now for the first time.
const START: Duration = Duration::from_secs(1);

/// Why the controller could not be asked.
#[derive(Debug)]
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
#[derive(Debug)]
pub struct Controller {
    conn: Conn,
    home: Target,
    /// The answer to `Enter` is still to come.
    entering: bool,
    /// Why the scope could not be entered, if it could not.
    refused: Option<ApiError>,
}

impl Controller {
    /// Connects to the controller of the own cluster.
    pub fn connect() -> Result<Self, CtlError> {
        Target::own().connect()
    }

    /// Waits for the next message.
    pub fn receive(&mut self) -> Result<ServerMsg, CtlError> {
        self.entered()?;
        self.next()
    }

    fn next(&mut self) -> Result<ServerMsg, CtlError> {
        match self.conn.recv()? {
            Some(ServerMsg::WrongVersion { version, .. }) => Err(CtlError::Version(version)),
            Some(msg) => {
                if let ServerMsg::Reply(Reply::Refused(why)) = &msg {
                    agent::heard(why);
                }
                Ok(msg)
            }
            None => Err(io::Error::from(io::ErrorKind::UnexpectedEof).into()),
        }
    }

    /// Waits to be let into the scope, if that is still open.
    pub(crate) fn entered(&mut self) -> Result<(), CtlError> {
        if std::mem::take(&mut self.entering) {
            self.conn.flush()?;
            match self.next()? {
                ServerMsg::Done(Ok(())) => {}
                ServerMsg::Reply(Reply::Refused(why)) => self.refused = Some(why),
                _ => return Err(CtlError::Unexpected),
            }
        }
        let refused = self.refused.clone();
        refused.map_or(Ok(()), |why| Err(CtlError::Refused(why)))
    }

    /// Asks a question.
    pub fn ask(&mut self, query: Query) -> Result<Answer, CtlError> {
        let first = self.exchange(&ClientMsg::Query(query))?;
        Self::answered(first)
    }

    /// Waits for a further answer to a question that has several.
    pub fn answer(&mut self) -> Result<Answer, CtlError> {
        let next = self.receive()?;
        Self::answered(next)
    }

    /// The jobs in memory that pass `filter`.
    pub fn jobs(&mut self, filter: JobFilter) -> Result<JobsView, CtlError> {
        match self.ask(Query::Jobs(filter))? {
            Answer::Jobs(view) => Ok(view),
            _ => Err(CtlError::Unexpected),
        }
    }

    /// The recorded jobs that pass `filter`, and those still in memory.
    pub fn history(&mut self, filter: HistoryFilter) -> Result<JobsView, CtlError> {
        match self.ask(Query::History(filter))? {
            Answer::History(view) => Ok(view),
            _ => Err(CtlError::Unexpected),
        }
    }

    /// The last run of each of these jobs, by id: from memory, or else from the records.
    /// Those that are in neither are just not there.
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
    pub fn cluster(&mut self) -> Result<ClusterView, CtlError> {
        match self.ask(Query::Cluster)? {
            Answer::Cluster(view) => Ok(view),
            _ => Err(CtlError::Unexpected),
        }
    }

    /// The configuration in use.
    pub fn config(&mut self) -> Result<Box<ClusterConfig>, CtlError> {
        match self.ask(Query::Config)? {
            Answer::Config(config) => Ok(config),
            _ => Err(CtlError::Unexpected),
        }
    }

    /// The batch script of a job, if it has one.
    pub fn script(&mut self, job: JobId) -> Result<Option<Vec<u8>>, CtlError> {
        match self.ask(Query::Script(job))? {
            Answer::Script(script) => Ok(script),
            _ => Err(CtlError::Unexpected),
        }
    }

    fn answered(message: ServerMsg) -> Result<Answer, CtlError> {
        match message {
            ServerMsg::Answer(answer) => Ok(answer),
            ServerMsg::Reply(Reply::Refused(why)) => Err(CtlError::Refused(why)),
            _ => Err(CtlError::Unexpected),
        }
    }

    /// Makes a request and returns the direct answer. Further events, if any, follow with
    /// [`Self::receive`].
    pub fn request(&mut self, request: Request) -> Result<Reply, CtlError> {
        self.reply(&ClientMsg::Request(request))
    }

    /// Submits a job, or only checks it. If it is `strict`, one that could never start because of
    /// the limits of its partitions is refused, and not left waiting as Slurm does.
    pub fn submit(
        &mut self,
        spec: JobSpec,
        script: Option<Vec<u8>>,
        env: Vec<u8>,
        (test, strict): (bool, bool),
    ) -> Result<Reply, CtlError> {
        let spec = Box::new(spec);
        self.reply(&ClientMsg::Submit {
            spec,
            script,
            env,
            test,
            strict,
        })
    }

    fn reply(&mut self, msg: &ClientMsg) -> Result<Reply, CtlError> {
        match self.exchange(msg)? {
            ServerMsg::Reply(reply) => Ok(reply),
            _ => Err(CtlError::Unexpected),
        }
    }

    /// Sends a message and waits for the answer.
    ///
    /// A controller that is being replaced may close a connection without having read it to the
    /// end, which the kernel tells for one on this host. Then nothing of what was asked has
    /// happened and its successor is asked. A question can be repeated in any case.
    fn exchange(&mut self, msg: &ClientMsg) -> Result<ServerMsg, CtlError> {
        if !matches!(msg, ClientMsg::Query(_)) {
            // Nothing is to change before it is clear that this connection is where it
            // should be. Until then nothing was asked, and a successor can be.
            if matches!(self.entered(), Err(CtlError::Unreachable(_))) {
                *self = self.home.connect()?;
            }
            self.entered()?;
        }
        let first = self.attempt(msg);
        let Err(CtlError::Unreachable(e)) = &first else {
            return first;
        };
        let closed = matches!(
            e.kind(),
            io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe
        );
        // The caller has set a time for the answer, and that is over.
        let late = matches!(
            e.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        );
        let unread = closed && self.home.is_own();
        if late || !unread && !matches!(msg, ClientMsg::Query(_)) {
            return first;
        }
        *self = self.home.connect()?;
        self.attempt(msg)
    }

    fn attempt(&mut self, msg: &ClientMsg) -> Result<ServerMsg, CtlError> {
        self.conn.send(msg)?;
        self.receive()
    }

    /// Sends `Reconfigure` or `Shutdown`.
    pub fn command(&mut self, msg: &ClientMsg) -> Result<Result<(), String>, CtlError> {
        match self.exchange(msg)? {
            ServerMsg::Done(result) => Ok(result),
            _ => Err(CtlError::Unexpected),
        }
    }

    /// The connection, for polling and timeouts.
    pub const fn conn(&self) -> &Conn {
        &self.conn
    }
}

/// Orders jobs by id and keeps the last run of each.
pub(crate) fn latest(jobs: &mut Vec<Arc<Job>>) {
    jobs.sort_by_key(|j| (j.id, std::cmp::Reverse(j.attempt)));
    jobs.dedup_by_key(|j| j.id);
}

/// The explanation the controller added to an error, for a second line after Slurm's text.
pub fn detail(e: &ApiError) -> Option<&str> {
    e.detail.as_deref().filter(|d| !d.is_empty())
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
    pub fn own() -> Self {
        Self {
            name: String::new(),
            socket: paths::controller(&paths::find_run_dir()),
        }
    }

    /// True for the cluster of this host, whose daemons are reached directly.
    pub fn is_own(&self) -> bool {
        self.socket == Self::own().socket
    }

    /// Connects to the controller of this cluster. If it is just being started, waits for it.
    pub fn connect(&self) -> Result<Controller, CtlError> {
        let asked = Instant::now();
        loop {
            match self.try_connect() {
                Err(why) if asked.elapsed() < patience(&why) => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                connected => return connected,
            }
        }
    }

    /// Like [`Self::connect`], but without waiting.
    pub fn try_connect(&self) -> Result<Controller, CtlError> {
        // Nothing is entered in other clusters.
        let scope = agent::scope().filter(|_| self.is_own());
        self.enter(scope.as_deref())
    }

    /// Connects, and goes into a scope on the way. Whatever is asked first goes out together
    /// with that, so it takes no round trip more than without.
    pub(crate) fn enter(&self, scope: Option<&str>) -> Result<Controller, CtlError> {
        let mut conn = self.greet(Role::Client)?;
        if let Some(scope) = scope {
            conn.queue(&ClientMsg::Enter {
                scope: scope.to_owned(),
                job: agent::surrounding_job(),
            });
        }
        Ok(Controller {
            conn,
            home: self.clone(),
            entering: scope.is_some(),
            refused: None,
        })
    }

    /// Connects to the node daemon of a node of this cluster on another host. Whatever is sent
    /// next is for that daemon. The way leads through the gate of this host; another cluster,
    /// or a host without a gate, is reached by way of the controller.
    pub fn node(&self, name: &str) -> io::Result<Conn> {
        if self.is_own() {
            match Conn::connect(&paths::gate(&paths::find_run_dir())) {
                Ok(mut conn) => return conn.send(name).map(|()| conn),
                Err(e) if absent(&e) => {}
                Err(e) => return Err(e),
            }
        }
        let mut conn = self.greet(Role::Step)?;
        conn.send(name)?;
        Ok(conn)
    }

    /// Tells a controller of another version that the client of an interactive job is still
    /// there, and goes on doing so as long as the connection is open. The controller sends one
    /// `bool` at once and another one at the end of the job: whether the job exists.
    pub fn hold(&self, job: JobId) -> io::Result<Conn> {
        let mut conn = self.greet(Role::Holder(job))?;
        conn.flush()?;
        Ok(conn)
    }

    fn greet(&self, role: Role) -> io::Result<Conn> {
        let mut conn = Conn::connect(&self.socket)?;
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
pub fn clusters(list: &str) -> Result<Vec<Target>, String> {
    resolve(list, &paths::find_run_dir(), || match Controller::connect()
        .and_then(|mut c| c.ask(Query::Ping))
    {
        Ok(Answer::Pong { cluster, .. }) => Some(cluster),
        _ => None,
    })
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
    for name in list.split(',').filter(|n| !n.is_empty()) {
        let Some(target) = known.iter().find(|t| t.name.eq_ignore_ascii_case(name)) else {
            let known: Vec<&str> = known.iter().map(|t| t.name.as_str()).collect();
            let known = known.join(", ");
            return Err(format!("No cluster '{name}' is known here, only: {known}"));
        };
        if !chosen.contains(target) {
            chosen.push(target.clone());
        }
    }
    Ok(chosen)
}

#[cfg(test)]
mod tests;
