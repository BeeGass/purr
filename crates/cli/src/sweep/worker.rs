use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use purr_core::sweep::{Answer, MAX_TASKS, Operation, Ticket};
use rustix::fs::OFlags;
use rustix::process::{Pid, Signal, kill_process_group};
use sha2::{Digest, Sha256};

use super::client::Client;

const MAX_FILE: u64 = 16 << 20;

fn values(path: &str) -> Result<Vec<String>, String> {
    let file = std::fs::File::options()
        .read(true)
        .custom_flags((OFlags::NONBLOCK | OFlags::NOFOLLOW).bits() as i32)
        .open(path)
        .map_err(|e| format!("cannot open --values file: {e}"))?;
    if !file.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("--values needs a regular file".into());
    }
    let mut text = String::new();
    file.take(MAX_FILE + 1)
        .read_to_string(&mut text)
        .map_err(|e| e.to_string())?;
    if text.len() as u64 > MAX_FILE || text.contains('\0') {
        return Err("--values takes at most 16 MiB of UTF-8 text without NUL".into());
    }
    let lines: Vec<_> = text
        .lines()
        .take(MAX_TASKS + 1)
        .map(str::to_owned)
        .collect();
    if lines.is_empty() || lines.len() > MAX_TASKS || lines.iter().any(|l| l.len() > 65536) {
        return Err("--values takes 1 to 100000 lines of at most 64 KiB each".into());
    }
    Ok(lines)
}

pub(super) struct CommandLine {
    pub(super) argv: Vec<String>,
    pub(super) values: Option<Vec<String>>,
    pub(super) digest: [u8; 32],
}

impl CommandLine {
    pub(super) fn new(argv: &[String], path: Option<&str>) -> Result<Self, String> {
        if argv.first().is_none_or(String::is_empty) {
            return Err("no sweep command was given".into());
        }
        let values = path.map(values).transpose()?;
        let mut hash = Sha256::new();
        hash.update(b"purr sweep v1");
        for input in [argv, values.as_deref().unwrap_or_default()] {
            hash.update((input.len() as u64).to_le_bytes());
            for word in input {
                hash.update((word.len() as u64).to_le_bytes());
                hash.update(word.as_bytes());
            }
        }
        Ok(Self {
            argv: argv.to_vec(),
            values,
            digest: hash.finalize().into(),
        })
    }

    /// A deadline is also enforced locally, conservatively measured from
    /// before the request. The controller still checks expiry on completion.
    fn execute(&self, ticket: Ticket, until: Instant) -> Result<Option<u8>, String> {
        if Instant::now() >= until {
            return Ok(None);
        }
        let mut cmd = Command::new(&self.argv[0]);
        cmd.args(&self.argv[1..])
            .stdin(Stdio::null())
            .process_group(0)
            .env("PURR_SWEEP_TASK_ID", ticket.task.to_string())
            .env("PURR_SWEEP_GENERATION", ticket.generation.to_string())
            .env_remove("PURR_SWEEP_VALUE");
        if std::env::var_os("SLURM_ARRAY_JOB_ID").is_none() {
            cmd.env("SLURM_ARRAY_TASK_ID", ticket.task.to_string());
        }
        if let Some(values) = &self.values {
            let value = values
                .get(ticket.task as usize)
                .ok_or("no matching sweep parameter")?;
            cmd.env("PURR_SWEEP_VALUE", value);
        }
        let mut child = match cmd.spawn() {
            Ok(child) => child,
            Err(e) => {
                eprintln!("purr sweep: cannot start task {}: {e}", ticket.task);
                return Ok(Some(127));
            }
        };
        loop {
            if let Some(exit) = child.try_wait().map_err(|e| e.to_string())? {
                let code = exit
                    .code()
                    .unwrap_or_else(|| 128 + exit.signal().unwrap_or(0));
                return Ok(Some(u8::try_from(code).unwrap_or(1)));
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                // The unreaped group leader still owns this pid.
                if let Some(group) = Pid::from_raw(child.id() as i32) {
                    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort process group kill on task lease expiry
                    let _ = kill_process_group(group, Signal::KILL);
                }
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort child kill before child.wait() on task lease expiry
                let _ = child.kill();
                child.wait().map_err(|e| e.to_string())?;
                return Ok(None);
            }
            std::thread::sleep(left.min(Duration::from_millis(2)));
        }
    }
}

pub(super) fn work(client: &mut Client, cmd: &CommandLine) -> Result<i32, String> {
    let mut worker = [0; 16];
    purr_sys::os::random(&mut worker).map_err(|e| e.to_string())?;
    let mut sequence = 1;
    let mut timed_out = false;
    loop {
        let (answer, before) = client.ask(Operation::Pull {
            worker,
            sequence,
            command: cmd.digest,
        })?;
        match answer {
            Answer::Status(status) => {
                return Ok(i32::from(status.failed > 0 || status.exhausted > 0));
            }
            Answer::Wait(ms) => {
                std::thread::sleep(Duration::from_millis(ms.0 as u64));
                continue;
            }
            Answer::Granted(ticket, left) => {
                let remaining = Duration::from_millis(left.0 as u64);
                if timed_out {
                    // Wait for the controller to retire this exact ticket.
                    std::thread::sleep(remaining.min(Duration::from_millis(50)));
                    continue;
                }
                let Some(code) = cmd.execute(ticket, before + remaining)? else {
                    timed_out = true;
                    continue;
                };
                match client.ask(Operation::Complete(ticket, code))?.0 {
                    Answer::Accepted | Answer::Stale => {}
                    Answer::Status(_) | Answer::Granted(..) | Answer::Wait(_) => {
                        return Err("unexpected sweep completion reply".into());
                    }
                }
            }
            Answer::Stale => {}
            Answer::Accepted => return Err("unexpected sweep claim reply".into()),
        }
        timed_out = false;
        sequence = sequence.checked_add(1).ok_or("too many pulls")?;
    }
}
