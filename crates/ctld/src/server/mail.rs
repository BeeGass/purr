//! One off-loop provider invocation at a time. Recovered claims consume a
//! try as unknown. A durable receipt always precedes the next invocation.
use std::fs::File;
use std::io::{self, Seek, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use super::{Server, now};
use purr_core::mail::{Claim, Delivery, Outcome, recipients};
use purr_core::time::{Span, Time};
use rustix::process::{Pid, Signal};

const LIMIT: Duration = Duration::from_secs(3);

#[derive(Default)]
pub(super) enum Worker {
    #[default]
    Idle,
    Waiting(u64, Claim),
    Running(Claim, Receiver<Outcome>),
}

impl Worker {
    pub(super) fn idle(&self) -> bool {
        matches!(self, Self::Idle)
    }
}

/// A missing or untrusted provider must not prevent scheduler recovery.
pub(super) fn configure(settings: &mut super::Settings, uid: u32) {
    let owner = settings
        .slurm_user
        .filter(|_| uid == 0)
        .map_or(uid, |u| u.0);
    if let Err(reason) = check(settings.cluster.params.mail_program.as_deref(), owner) {
        settings.cluster.params.mail_program = None;
        settings
            .notices
            .push(format!("job mail disabled: {reason}"));
    }
}

fn check(program: Option<&str>, owner: u32) -> Result<(), String> {
    let Some(path) = program.map(Path::new) else {
        return Ok(());
    };
    purr_plugin::trust::check(path, &[owner], &[]).map_err(|e| format!("MailProg: {e}"))?;
    let mode = path.metadata().map_err(|e| e.to_string())?.mode();
    if mode & 0o111 == 0 || mode & 0o6000 != 0 {
        return Err("MailProg must be executable without set-id bits".into());
    }
    Ok(())
}

impl Server {
    pub(super) fn mail_deadline(&self) -> Option<Time> {
        match self.mailer {
            Worker::Waiting(..) => None,                             // store wakeup
            Worker::Running(..) => Some(now() + Span::from_secs(1)), // also covers a lost worker
            Worker::Idle if self.core.state().mail.claimed.is_some() => Some(now()),
            Worker::Idle
                if self.stopping.is_some() || self.core.config().params.mail_program.is_none() =>
            {
                None
            }
            Worker::Idle => self.core.state().mail.next().map(|(at, _)| at),
        }
    }

    pub(super) fn advance_mail(&mut self) {
        let receipt = match &self.mailer {
            Worker::Idle => self
                .core
                .state()
                .mail
                .claimed
                .map(|c| (c, Outcome::Unknown)),
            Worker::Waiting(..) => return,
            Worker::Running(c, rx) => match rx.try_recv() {
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => Some((*c, Outcome::Unknown)),
                Ok(outcome) => Some((*c, outcome)),
            },
        };
        if let Some((claim, outcome)) = receipt {
            self.mailer = Worker::Idle;
            if self.core.settle_mail(now(), claim, outcome) && outcome != Outcome::Accepted {
                self.log.line(format_args!(
                    "MailProg message {} attempt {}/{} {outcome:?}",
                    claim.id,
                    claim.attempt,
                    purr_core::mail::TRIES
                ));
            }
        }
        if self.stopping.is_none()
            && self.core.config().params.mail_program.is_some()
            && let Some((position, claim)) = self.core.claim_mail(now())
        {
            self.mailer = Worker::Waiting(position, claim);
        }
    }

    /// Called only as the corresponding durable batch leaves the commit queue.
    pub(super) fn release_mail(&mut self, through: u64) {
        let Worker::Waiting(position, claim) = self.mailer else {
            return;
        };
        if position > through {
            return;
        }
        let (tx, rx) = mpsc::sync_channel(1);
        self.mailer = Worker::Running(claim, rx);
        let Some(program) = self.core.config().params.mail_program.clone() else {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort send; receiver may already be dropped on shutdown
            let _ = tx.send(Outcome::Failed);
            self.wake.wake();
            return;
        };
        let message = self.core.state().mail.pending[&claim.id].clone();
        let user = self.hooks.user;
        let owner = user.map_or(self.uid, |u| u.0);
        let wake = self.wake.clone();
        let start = std::thread::Builder::new()
            .name("job-mail".into())
            .spawn(move || {
                let result = if check(Some(&program), owner).is_ok() {
                    invoke(&program, user, claim, &message).unwrap_or(Outcome::Failed)
                } else {
                    Outcome::Failed
                };
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort outcome send; receiver may already be dropped on shutdown
                let _ = tx.send(result);
                wake.wake();
            });
        if start.is_err() {
            self.wake.wake();
        }
    }
}

fn invoke(
    program: &str,
    user: Option<(u32, u32)>,
    claim: Claim,
    d: &Delivery,
) -> io::Result<Outcome> {
    let addresses = recipients(&d.recipient, None).map_err(io::Error::other)?;
    let job = if d.task.is_none() {
        d.array.unwrap_or(d.run.job)
    } else {
        d.run.job
    };
    let id = match (d.array, d.task) {
        (Some(base), Some(task)) => format!("{base}_{task}"),
        _ => job.to_string(),
    };
    let subject = format!("Job {id} {} {}", d.kind.name(), d.state.name());
    let mut body = File::from(purr_sys::os::scratch_file("job-mail")?);
    writeln!(
        body,
        "{subject}\nUID={} Attempt={} ActiveSeconds={} ExitCode={}:{}",
        d.uid,
        d.run.attempt,
        d.elapsed.secs(),
        d.exit.code,
        d.exit.signal
    )?;
    body.rewind()?;
    let mut cmd = Command::new(program);
    cmd.arg("-s")
        .arg(subject)
        .args(addresses.split(','))
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("PURR_MAIL_ID", claim.id.to_string())
        .env("PURR_MAIL_TRY", claim.attempt.to_string())
        .env("SLURM_JOB_ID", job.to_string())
        .env("SLURM_JOB_UID", d.uid.to_string())
        .env("SLURM_JOB_MAIL_TYPE", d.kind.name())
        .env("SLURM_JOB_STATE", d.state.name())
        .env("SLURM_JOB_RUN_TIME", d.elapsed.secs().to_string())
        .env("SLURM_JOB_QUEUED_TIME", d.queued.secs().to_string())
        .env("SLURM_JOB_QEUEUED_TIME", d.queued.secs().to_string())
        .env("SLURM_JOB_EXIT_CODE_MIN", d.min_code.to_string())
        .env("SLURM_JOB_EXIT_CODE_MAX", d.exit.code.to_string())
        .env("SLURM_JOB_TERM_SIGNAL_MAX", d.exit.signal.to_string())
        .current_dir("/")
        .stdin(body)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    if let Some(array) = d.array {
        cmd.env("SLURM_ARRAY_JOB_ID", array.to_string());
    }
    if let Some(task) = d.task {
        cmd.env("SLURM_ARRAY_TASK_ID", task.to_string());
    }
    if let Some((uid, gid)) = user {
        cmd.uid(uid).gid(gid);
    }
    let mut child = cmd.spawn()?;
    let deadline = Instant::now() + LIMIT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return Ok(match status.code() {
                    Some(0) => Outcome::Accepted,
                    Some(_) => Outcome::Failed,
                    None => Outcome::Unknown,
                });
            }
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=SIGKILL process group fails only if group already exited on timeout
                let _ = rustix::process::kill_process_group(Pid::from_child(&child), Signal::KILL);
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort reap after SIGKILL on mail timeout
                let _ = child.wait();
                return Ok(Outcome::Unknown);
            }
        }
    }
}
