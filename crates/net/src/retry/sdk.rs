//! Memory-safe native Rust client SDK speaking Purr's framed Unix-socket protocol.
//!
//! Replaces C-ABI `libslurm` bindings for programmatic job submission, querying,
//! cancellation, and bounded standby leader redirection using `unsafe_code = "forbid"`.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use purr_core::ids::JobId;
use purr_core::msg::{ApiError, JobSel, PROTOCOL, Reply, Request, SignalScope};
use purr_core::spec::JobSpec;
use purr_core::time::Time;
use purr_core::view::{Answer, ClusterView, JobFilter, JobsView, Query};

use crate::retry::{DEFAULT_MAX_HOPS, Redirect, RedirectError, RedirectTracker};
use crate::{ClientMsg, Conn, Hello, Role, ServerMsg, paths};

/// Maximum buffered `ServerMsg::Note` lines retained before replies.
const MAX_NOTES: usize = 1024;

/// Response returned by [`ClusterClient::ping`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PingReply {
    /// Configured `ClusterName`.
    pub cluster: String,
    /// Controller version string.
    pub version: String,
    /// Host running the controller.
    pub host: String,
    /// Controller start timestamp.
    pub started: Time,
    /// Causal sequence number acknowledged by this response.
    pub seq: u64,
}

/// Receipt returned by [`ClusterClient::submit`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubmitReceipt {
    /// Assigned job (or array base) identifier.
    pub job: JobId,
    /// Number of array tasks (`0` for a single job).
    pub tasks: u32,
    /// True if idempotency deduplication returned an existing job.
    pub known: bool,
    /// Causal sequence number acknowledged by this response.
    pub seq: u64,
}

/// Error returned by [`ClusterClient`] operations.
#[derive(Debug)]
#[non_exhaustive]
pub enum ClientError {
    /// Underlying socket or framing I/O failure.
    Io(io::Error),
    /// Controller speaks an incompatible protocol version.
    WrongVersion {
        /// Controller protocol version.
        protocol: u32,
        /// Controller software version.
        version: String,
    },
    /// Controller refused the request with a structured [`ApiError`].
    Refused(ApiError),
    /// Standby leader redirect violated hop, loop, or epoch bounds.
    Redirect(RedirectError),
    /// Peer closed the connection before answering.
    ConnectionClosed,
    /// Controller sent a frame variant that does not match the request.
    UnexpectedResponse,
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "client I/O error: {err}"),
            Self::WrongVersion { protocol, version } => {
                write!(
                    f,
                    "protocol version mismatch: controller {version} (protocol {protocol}), client protocol {PROTOCOL}"
                )
            }
            Self::Refused(err) => write!(f, "{err}"),
            Self::Redirect(err) => write!(f, "{err}"),
            Self::ConnectionClosed => f.write_str("controller closed connection before replying"),
            Self::UnexpectedResponse => f.write_str("unexpected response frame from controller"),
        }
    }
}

impl std::error::Error for ClientError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Refused(err) => Some(err),
            Self::Redirect(err) => Some(err),
            Self::WrongVersion { .. } | Self::ConnectionClosed | Self::UnexpectedResponse => None,
        }
    }
}

impl From<io::Error> for ClientError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<RedirectError> for ClientError {
    fn from(err: RedirectError) -> Self {
        Self::Redirect(err)
    }
}

/// Programmatic client speaking Purr's native Unix-socket `Conn` protocol.
#[derive(Debug)]
pub struct ClusterClient {
    conn: Conn,
    endpoint: PathBuf,
    timeout: Option<Duration>,
    redirects: RedirectTracker,
    next_seq: u64,
    last_ack_seq: u64,
    notes: Vec<String>,
}

impl ClusterClient {
    /// Connect to a controller Unix socket and send the client protocol greeting.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Io`] if connecting or transmitting the initial
    /// [`Hello`] frame fails.
    pub fn connect(socket_path: &Path) -> Result<Self, ClientError> {
        Self::connect_with_timeout(socket_path, None)
    }

    /// Connect to a controller Unix socket with optional read/write socket timeouts.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Io`] if connecting, applying timeouts, or sending
    /// the initial [`Hello`] frame fails.
    pub fn connect_with_timeout(
        socket_path: &Path,
        timeout: Option<Duration>,
    ) -> Result<Self, ClientError> {
        let mut conn = Self::dial(socket_path, timeout)?;
        conn.send(&Hello {
            protocol: PROTOCOL,
            role: Role::Client,
        })?;
        Ok(Self {
            conn,
            endpoint: socket_path.to_path_buf(),
            timeout,
            redirects: RedirectTracker::new(socket_path.display().to_string(), DEFAULT_MAX_HOPS),
            next_seq: 1,
            last_ack_seq: 0,
            notes: Vec::new(),
        })
    }

    /// Connect to the controller socket inside `run_dir`.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Io`] if connecting or sending the greeting fails.
    pub fn connect_run_dir(run_dir: &Path) -> Result<Self, ClientError> {
        Self::connect(&paths::controller(run_dir))
    }

    fn dial(socket_path: &Path, timeout: Option<Duration>) -> Result<Conn, io::Error> {
        let conn = Conn::connect(socket_path)?;
        conn.stream().set_read_timeout(timeout)?;
        conn.stream().set_write_timeout(timeout)?;
        Ok(conn)
    }

    /// Current connected socket path.
    #[must_use]
    pub fn endpoint(&self) -> &Path {
        &self.endpoint
    }

    /// Next causal sequence number to assign on the next outbound RPC.
    #[must_use]
    pub const fn next_seq(&self) -> u64 {
        self.next_seq
    }

    /// Highest causal sequence number acknowledged by the controller.
    #[must_use]
    pub const fn last_ack_seq(&self) -> u64 {
        self.last_ack_seq
    }

    /// Number of validated standby redirects followed on this client instance.
    #[must_use]
    pub const fn redirect_hops(&self) -> usize {
        self.redirects.hops()
    }

    /// Drain informational site-plugin notes delivered ahead of previous replies.
    pub fn take_notes(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notes)
    }

    /// Validate a standby redirect via [`RedirectTracker`] and reconnect to the new Primary.
    ///
    /// Returns the bounded retry backoff delay suggested by [`RedirectTracker::follow`].
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Redirect`] if the redirect target is empty, stale, loops,
    /// or exceeds the hop budget, or [`ClientError::Io`] if reconnecting fails.
    pub fn follow_redirect(&mut self, redirect: &Redirect) -> Result<Duration, ClientError> {
        let delay = self.redirects.follow(redirect)?;
        let next_path = PathBuf::from(redirect.leader_addr.trim());
        let mut conn = Self::dial(&next_path, self.timeout)?;
        conn.send(&Hello {
            protocol: PROTOCOL,
            role: Role::Client,
        })?;
        self.conn = conn;
        self.endpoint = next_path;
        Ok(delay)
    }

    /// Query controller liveness and cluster metadata (`Query::Ping`).
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] if the RPC fails, is refused, or returns an unexpected frame.
    pub fn ping(&mut self) -> Result<PingReply, ClientError> {
        let (msg, seq) = self.exchange(&ClientMsg::Query(Query::Ping))?;
        match msg {
            ServerMsg::Answer(Answer::Pong {
                cluster,
                version,
                host,
                started,
            }) => Ok(PingReply {
                cluster,
                version,
                host,
                started,
                seq,
            }),
            ServerMsg::Reply(Reply::Refused(err)) => Err(ClientError::Refused(err)),
            ServerMsg::Answer(_)
            | ServerMsg::Reply(_)
            | ServerMsg::Done(_)
            | ServerMsg::Token(_)
            | ServerMsg::SiteDirectory(_)
            | ServerMsg::Note(_)
            | ServerMsg::WrongVersion { .. } => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Query nodes, partitions, reservations, and licenses (`Query::Cluster`).
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] if the RPC fails, is refused, or returns an unexpected frame.
    pub fn cluster(&mut self) -> Result<ClusterView, ClientError> {
        let (msg, _) = self.exchange(&ClientMsg::Query(Query::Cluster))?;
        match msg {
            ServerMsg::Answer(Answer::Cluster(view)) => Ok(view),
            ServerMsg::Reply(Reply::Refused(err)) => Err(ClientError::Refused(err)),
            ServerMsg::Answer(_)
            | ServerMsg::Reply(_)
            | ServerMsg::Done(_)
            | ServerMsg::Token(_)
            | ServerMsg::SiteDirectory(_)
            | ServerMsg::Note(_)
            | ServerMsg::WrongVersion { .. } => Err(ClientError::UnexpectedResponse),
        }
    }

    /// List jobs matching `filter` (`Query::Jobs`).
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] if the RPC fails, is refused, or returns an unexpected frame.
    pub fn list_jobs(&mut self, filter: JobFilter) -> Result<JobsView, ClientError> {
        let (msg, _) = self.exchange(&ClientMsg::Query(Query::Jobs(filter)))?;
        match msg {
            ServerMsg::Answer(Answer::Jobs(view)) => Ok(view),
            ServerMsg::Reply(Reply::Refused(err)) => Err(ClientError::Refused(err)),
            ServerMsg::Answer(_)
            | ServerMsg::Reply(_)
            | ServerMsg::Done(_)
            | ServerMsg::Token(_)
            | ServerMsg::SiteDirectory(_)
            | ServerMsg::Note(_)
            | ServerMsg::WrongVersion { .. } => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Submit a job (`ClientMsg::Submit`) and return its assigned [`SubmitReceipt`].
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] if the submission fails, is refused, or returns an
    /// unexpected frame.
    pub fn submit(
        &mut self,
        spec: JobSpec,
        script: Option<Vec<u8>>,
        env: Vec<u8>,
        strict: bool,
    ) -> Result<SubmitReceipt, ClientError> {
        let msg = ClientMsg::Submit {
            spec: Box::new(spec),
            script,
            env,
            test: false,
            strict,
        };
        let (reply, seq) = self.exchange(&msg)?;
        match reply {
            ServerMsg::Reply(Reply::Submitted { job, tasks, known }) => Ok(SubmitReceipt {
                job,
                tasks,
                known,
                seq,
            }),
            ServerMsg::Reply(Reply::Refused(err)) => Err(ClientError::Refused(err)),
            ServerMsg::Answer(_)
            | ServerMsg::Reply(_)
            | ServerMsg::Done(_)
            | ServerMsg::Token(_)
            | ServerMsg::SiteDirectory(_)
            | ServerMsg::Note(_)
            | ServerMsg::WrongVersion { .. } => Err(ClientError::UnexpectedResponse),
        }
    }

    /// Cancel or signal one or more jobs (`Request::Cancel`).
    ///
    /// An empty return vector indicates every targeted selector succeeded.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] if the request fails, is refused as a whole, or returns
    /// an unexpected frame.
    pub fn cancel(
        &mut self,
        jobs: Vec<JobSel>,
        signal: Option<i32>,
        scope: SignalScope,
    ) -> Result<Vec<(JobSel, ApiError)>, ClientError> {
        let msg = ClientMsg::Request(Request::Cancel {
            jobs,
            signal,
            scope,
        });
        let (reply, _) = self.exchange(&msg)?;
        match reply {
            ServerMsg::Reply(Reply::Failed(failed)) => Ok(failed),
            ServerMsg::Reply(Reply::Refused(err)) => Err(ClientError::Refused(err)),
            ServerMsg::Answer(_)
            | ServerMsg::Reply(_)
            | ServerMsg::Done(_)
            | ServerMsg::Token(_)
            | ServerMsg::SiteDirectory(_)
            | ServerMsg::Note(_)
            | ServerMsg::WrongVersion { .. } => Err(ClientError::UnexpectedResponse),
        }
    }

    fn exchange(&mut self, msg: &ClientMsg) -> Result<(ServerMsg, u64), ClientError> {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        self.conn.send(msg)?;
        loop {
            match self.conn.recv()? {
                Some(ServerMsg::Note(line)) => {
                    if self.notes.len() < MAX_NOTES {
                        self.notes.push(line);
                    }
                }
                Some(ServerMsg::WrongVersion { protocol, version }) => {
                    return Err(ClientError::WrongVersion { protocol, version });
                }
                Some(response) => {
                    self.last_ack_seq = seq;
                    return Ok((response, seq));
                }
                None => return Err(ClientError::ConnectionClosed),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;

    use purr_core::view::JobsView;

    use super::*;

    #[test]
    fn client_speaks_framed_protocol_and_tracks_sequence_and_redirects() -> Result<(), ClientError>
    {
        let dir = tempfile::tempdir()?;
        let sock = dir.path().join("ctl.sock");
        let listener = UnixListener::bind(&sock)?;

        let server = std::thread::spawn(move || -> Result<(), ClientError> {
            let (stream, _) = listener.accept()?;
            let mut conn = Conn::new(stream);
            let hello: Option<Hello> = conn.recv()?;
            assert_eq!(
                hello,
                Some(Hello {
                    protocol: PROTOCOL,
                    role: Role::Client,
                })
            );
            let first: Option<ClientMsg> = conn.recv()?;
            assert!(matches!(first, Some(ClientMsg::Query(Query::Ping))));
            conn.send(&ServerMsg::Note("site note".to_owned()))?;
            conn.send(&ServerMsg::Answer(Answer::Pong {
                cluster: "unit".to_owned(),
                version: "0.1.0".to_owned(),
                host: "head".to_owned(),
                started: Time::from_secs(10),
            }))?;
            let second: Option<ClientMsg> = conn.recv()?;
            assert!(matches!(second, Some(ClientMsg::Query(Query::Jobs(_)))));
            conn.send(&ServerMsg::Answer(Answer::Jobs(JobsView::default())))?;
            let third: Option<ClientMsg> = conn.recv()?;
            assert!(matches!(third, Some(ClientMsg::Submit { .. })));
            conn.send(&ServerMsg::Reply(Reply::Submitted {
                job: JobId(7),
                tasks: 0,
                known: false,
            }))?;
            let fourth: Option<ClientMsg> = conn.recv()?;
            assert!(matches!(
                fourth,
                Some(ClientMsg::Request(Request::Cancel { .. }))
            ));
            conn.send(&ServerMsg::Reply(Reply::Failed(Vec::new())))?;
            Ok(())
        });

        let mut client = ClusterClient::connect_with_timeout(&sock, Some(Duration::from_secs(5)))?;
        let pong = client.ping()?;
        assert_eq!(pong.cluster, "unit");
        assert_eq!(pong.seq, 1);
        assert_eq!(client.last_ack_seq(), 1);
        assert_eq!(client.take_notes(), vec!["site note".to_owned()]);

        let _jobs = client.list_jobs(JobFilter::default())?;
        assert_eq!(client.last_ack_seq(), 2);

        let receipt = client.submit(
            JobSpec::default(),
            Some(b"#!/bin/sh\n".to_vec()),
            b"PATH=/usr/bin:/bin\0".to_vec(),
            false,
        )?;
        assert_eq!(receipt.job, JobId(7));
        assert_eq!(receipt.seq, 3);

        let failed = client.cancel(vec![JobSel::job(JobId(7))], None, SignalScope::default())?;
        assert_eq!(failed.len(), 0);
        assert_eq!(client.last_ack_seq(), 4);

        // Redirect validation rejects empty targets without dropping connection state.
        assert!(matches!(
            client.follow_redirect(&Redirect {
                epoch: 1,
                leader_addr: "  ".to_owned(),
            }),
            Err(ClientError::Redirect(RedirectError::EmptyTarget))
        ));

        match server.join() {
            Ok(res) => res,
            Err(_) => Err(ClientError::ConnectionClosed),
        }
    }
}
