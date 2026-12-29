//! Global, opt-in JSON Lines transport for the command dispatcher.
//!
//! The command stays in its original process, including its signal handlers,
//! inherited stdin, exit status and job lifetime. Only descriptors 1 and 2
//! point to bounded socket buffers. Two readers drain them independently.
//! A private descriptor, never inherited across exec, carries the envelope.
//! Job bytes cannot masquerade as controller messages, even if they are JSON.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::{Mutex, OnceLock, PoisonError};

use purr_core::job::{Job, JobState, Reason};
use purr_core::msg::ApiError;

use super::{Error, Json};
use crate::ctl::CtlError;

mod method;
mod rpc;
pub(crate) use method::method;
pub(crate) use rpc::rpc;

const SCHEMA: &str = "purr.command/1";
const RECORD: u64 = 256 * 1024;
const DIAGNOSTIC: usize = 4096;

static SESSION: OnceLock<Session> = OnceLock::new();

struct Session {
    command: String,
    records: bool,
    sink: Mutex<Sink>,
}

struct Sink {
    output: File,
    next: u64,
    broken: bool,
    failure: Option<Error>,
    rpc_count: u64,
    failed_rpcs: u64,
    last_failure: Option<RpcFailure>,
    ended: Option<Error>,
    submitted: bool,
    diagnostic: Vec<u8>,
}

struct RpcFailure {
    seq: u64,
    error: Error,
    refusal: Option<ApiError>,
}

impl Sink {
    fn new(output: File) -> Self {
        Self {
            output,
            next: 0,
            broken: false,
            failure: None,
            rpc_count: 0,
            failed_rpcs: 0,
            last_failure: None,
            ended: None,
            submitted: false,
            diagnostic: Vec::new(),
        }
    }

    // Keep an explicit command error or a recorded terminal job state ahead
    // of any failed auxiliary request. Link only a matching RPC to the result.
    fn cause(&self, j: &mut Json) -> bool {
        let direct = self.failure.as_ref().or(self.ended.as_ref());
        let rpc = self.last_failure.as_ref().filter(|failure| {
            self.ended.is_none()
                && direct.is_none_or(|e| {
                    e.code == failure.error.code
                        && e.message == failure.error.message
                        && e.detail == failure.error.detail
                })
        });
        let Some(error) = direct.or_else(|| rpc.map(|r| &r.error)) else {
            return false;
        };
        if let Some(failure) = rpc {
            j.raw("cause_seq", failure.seq);
        }
        rpc::error(j, error, rpc.and_then(|r| r.refusal.as_ref()));
        true
    }
}

impl Session {
    fn with_sink<T>(&self, write: impl FnOnce(&mut Sink) -> T) -> T {
        write(&mut self.sink.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn event(&self, kind: &str, members: impl FnOnce(&mut Json, &mut Sink)) {
        self.with_sink(|sink| {
            let line = Json::compact(|j| {
                j.str("schema", SCHEMA);
                j.str("command", &self.command);
                j.raw("seq", sink.next);
                j.str("event", kind);
                members(j, sink);
            });
            sink.next += 1;
            if !sink.broken && sink.output.write_all(line.as_bytes()).is_err() {
                sink.broken = true;
            }
        });
    }

    fn bytes(&self, stream: &str, bytes: &[u8]) {
        self.event(stream, |j, sink| {
            if self.records && stream == "stderr" {
                let left = DIAGNOSTIC - sink.diagnostic.len();
                sink.diagnostic
                    .extend_from_slice(&bytes[..left.min(bytes.len())]);
            }
            if let Ok(text) = std::str::from_utf8(bytes) {
                j.str("encoding", "utf8");
                j.str("data", text);
            } else {
                use std::fmt::Write as _;
                // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=callers bound bytes.len() <= RECORD (256 KiB)
                let mut hex = String::with_capacity(bytes.len() * 2);
                for byte in bytes {
                    let _ = write!(hex, "{byte:02x}");
                }
                j.str("encoding", "hex");
                j.str("data", &hex);
            }
        });
    }

    fn copy(&self, mut from: UnixStream, stream: &str) -> io::Result<()> {
        if self.records && stream == "stdout" {
            return self.values(from);
        }
        let mut buf = [0; 16 * 1024];
        loop {
            match from.read(&mut buf) {
                Ok(0) => return Ok(()),
                Ok(n) => self.bytes(stream, &buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }

    fn values(&self, from: UnixStream) -> io::Result<()> {
        let mut reader = BufReader::new(from);
        let mut buf = Vec::new();
        let mut continued = false;
        loop {
            buf.clear();
            if reader.by_ref().take(RECORD).read_until(b'\n', &mut buf)? == 0 {
                return Ok(());
            }
            let complete = buf.ends_with(b"\n");
            // Only complete, validated JSON objects can be embedded verbatim.
            if !continued
                && complete
                && buf.starts_with(b"{")
                && let Ok(text) = std::str::from_utf8(&buf)
                && purr_net::json::parse(&buf).is_ok_and(|v| v.as_object().is_some())
            {
                self.event("value", |j, _| j.raw("data", text.trim_end()));
            } else {
                self.bytes("stdout", &buf);
            }
            continued = !complete;
        }
    }

    fn finish(&self, status: i32) -> i32 {
        self.event("result", |j, sink| {
            j.raw("status", status);
            j.raw("ok", status == 0);
            j.raw("rpc_count", sink.rpc_count);
            j.raw("failed_rpcs", sink.failed_rpcs);
            if status != 0 && !sink.cause(j) {
                let diagnostic = String::from_utf8_lossy(&sink.diagnostic);
                let diagnostic = diagnostic.trim();
                let error = match self.command.as_str() {
                    "check" => Error::new(
                        "INVALID_CONFIG",
                        if diagnostic.is_empty() {
                            "configuration has severe notices"
                        } else {
                            diagnostic
                        },
                    ),
                    "run" | "srun" | "salloc" | "shell" | "sdebug" | "agent" | "wait"
                    | "sbatch" | "batch"
                        if sink.submitted || self.command == "wait" && diagnostic.is_empty() =>
                    {
                        Error::new("JOB_EXIT", format!("job exited with status {status}"))
                    }
                    _ => Error::said(diagnostic, None),
                };
                rpc::error(j, &error, None);
            }
        });
        if status == 0 && self.with_sink(|sink| sink.broken) {
            1
        } else {
            status
        }
    }

    fn execute(&'static self, action: impl FnOnce() -> i32) -> io::Result<i32> {
        let saved_out = rustix::io::fcntl_dupfd_cloexec(rustix::stdio::stdout(), 3)?;
        let saved_err = rustix::io::fcntl_dupfd_cloexec(rustix::stdio::stderr(), 3)?;
        let (out, to_out) = UnixStream::pair()?;
        let (err, to_err) = UnixStream::pair()?;
        let stdout = std::thread::Builder::new().spawn(move || self.copy(out, "stdout"))?;
        let stderr = std::thread::Builder::new().spawn(move || self.copy(err, "stderr"))?;
        rustix::stdio::dup2_stdout(&to_out)?;
        if let Err(e) = rustix::stdio::dup2_stderr(&to_err) {
            rustix::stdio::dup2_stdout(&saved_out)?;
            return Err(e.into());
        }
        let status = action();
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort stdout flush before fd restore
        let _ = io::stdout().flush();
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort stderr flush before fd restore
        let _ = io::stderr().flush();
        rustix::stdio::dup2_stdout(&saved_out)?;
        rustix::stdio::dup2_stderr(&saved_err)?;
        // A long-lived descendant or an agent's saved stderr may still have a
        // duplicate. Finish just the writer side, preserving every queued byte.
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort half-close of stdout pipe writer before reader join
        let _ = to_out.shutdown(Shutdown::Write);
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort half-close of stderr pipe writer before reader join
        let _ = to_err.shutdown(Shutdown::Write);
        for reader in [stdout, stderr] {
            reader
                .join()
                .map_err(|_| io::Error::other("JSON reader failed"))??;
        }
        Ok(status)
    }
}

/// Used by the binary when it dispatches a leading versioned JSON option. Only
/// one command may own the descriptors for the lifetime of this process.
#[must_use]
pub fn run(command: &str, supported: bool, action: impl FnOnce() -> i32) -> i32 {
    let Ok(output) = rustix::io::fcntl_dupfd_cloexec(rustix::stdio::stdout(), 3) else {
        crate::emit(&Json::compact(|j| {
            j.str("schema", SCHEMA);
            j.str("command", command);
            j.raw("seq", 0);
            j.str("event", "result");
            j.raw("ok", false);
            j.raw("status", 1);
            j.raw("rpc_count", 0);
            j.raw("failed_rpcs", 0);
            rpc::error(
                j,
                &Error::new("IO", "cannot reserve the JSON output descriptor"),
                None,
            );
        }));
        return 1;
    };
    let session = SESSION.get_or_init(|| Session {
        command: command.to_owned(),
        records: !matches!(
            command,
            "run"
                | "image"
                | "sweep"
                | "service"
                | "pool"
                | "logs"
                | "shell"
                | "sdebug"
                | "top"
                | "srun"
                | "salloc"
                | "sattach"
                | "plugin"
                | "daemon"
                | "ctld"
                | "noded"
                | "rest"
                | "slurmrestd"
                | "login"
        ),
        sink: Mutex::new(Sink::new(output.into())),
    });
    if !supported {
        problem(&Error::new(
            "VERSION",
            "unsupported JSON schema, use --json=v1",
        ));
        return session.finish(1);
    }
    let status = session.execute(action).unwrap_or_else(|e| {
        problem(&Error::new("IO", e.to_string()));
        1
    });
    session.finish(i32::from(u8::try_from(status).unwrap_or(1)))
}

/// Whether the leading JSON option selected the versioned dispatcher.
#[must_use]
pub fn enabled() -> bool {
    SESSION.get().is_some()
}

/// A daemon's connections belong to other clients and may carry private data.
pub(crate) fn client() -> bool {
    SESSION.get().is_some_and(|s| {
        !matches!(
            s.command.as_str(),
            "rest" | "slurmrestd" | "daemon" | "ctld" | "noded" | "login" | "tunnel"
        )
    })
}

pub(super) fn records() -> bool {
    SESSION.get().is_some_and(|s| s.records)
}

/// Keep typed CLI errors, including failures that have no controller request.
pub(crate) fn problem(error: &Error) {
    if let Some(s) = SESSION.get() {
        s.with_sink(|sink| {
            // A subsequent generic I/O diagnostic cannot establish whether
            // an administrative mutation was applied.
            if sink
                .failure
                .as_ref()
                .is_none_or(|e| e.code != "OUTCOME_UNKNOWN")
            {
                sink.failure = Some(error.clone());
            }
        });
    }
}

pub(crate) fn connection_error(error: &CtlError) {
    if client() {
        problem(&Error::from(error));
    }
}

/// A child status or the aggregate result of worker calls. Includes steps
/// using an existing allocation that therefore had no submission RPC.
pub(crate) fn application_exit(status: i32) -> i32 {
    if status != 0
        && let Some(session) = SESSION.get()
    {
        session.with_sink(|sink| {
            sink.ended
                .get_or_insert_with(|| match session.command.as_str() {
                    "pool" => Error::new("POOL_FAILED", "one or more pool calls failed"),
                    "sweep" => Error::new(
                        "SWEEP_FAILED",
                        "one or more sweep tasks failed or ran out of attempts",
                    ),
                    _ => Error::new(
                        "JOB_EXIT",
                        format!("application exited with status {status}"),
                    ),
                });
        });
    }
    status
}

/// Private subprocess protocols may replace the process image or use the
/// standard descriptors for credentials. They cannot share public framing.
#[must_use]
pub fn private_helper() -> i32 {
    problem(&Error::new(
        "UNSUPPORTED",
        "private helper uses its own protocol",
    ));
    1
}

/// Authentication completed and we attempted to send an order, but did not
/// get an authoritative answer. Never recommend an unconditional retry.
pub(crate) fn uncertain_control(method: &'static str) {
    problem(&Error::new(
        "OUTCOME_UNKNOWN",
        format!("controller did not acknowledge {method}"),
    ));
}

/// Keep the actual cause across the additional queries used for advice and
/// name resolution. A job can print any text, including another job's reason.
pub(crate) fn ended(job: &Job) {
    let Some(s) = SESSION.get() else { return };
    let code = match job.state {
        _ if job.reason == Reason::ScopeEnded => "SCOPE_ENDED",
        JobState::OutOfMemory => "MEMORY",
        JobState::Timeout => "TIME_LIMIT",
        JobState::Cancelled => "CANCELLED",
        JobState::Preempted => "PREEMPTED",
        JobState::Deadline => "DEADLINE",
        JobState::NodeFail | JobState::BootFail => "NODE_FAILURE",
        JobState::Failed => "JOB_EXIT",
        JobState::Pending | JobState::Running | JobState::Suspended | JobState::Completed => return,
    };
    s.with_sink(|sink| {
        sink.ended.get_or_insert_with(|| {
            Error::new(
                code,
                format!("job {} ended in state {}", job.id, job.state.name()),
            )
        });
    });
}
