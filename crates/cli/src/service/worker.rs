//! An allocation owns this monitor and its command. The monitor persists
//! through elastic rank changes. A replacement is acknowledged only after
//! the old command group has been stopped.

use std::os::unix::process::CommandExt;
use std::process::{Child, Command};
use std::time::Duration;

use purr_core::ids::JobId;
use purr_core::msg::ErrorCode;
use purr_core::service::{Command as Op, View};
use rustix::process::{Pid, Signal, kill_process_group};

use super::{CtlError, connect, env, exchange};

struct Rank {
    generation: u64,
    child: Child,
    reaped: bool,
}

impl Drop for Rank {
    fn drop(&mut self) {
        if !self.reaped {
            // Until the leader is reaped its pid cannot refer to another job.
            if let Some(pid) = Pid::from_raw(self.child.id() as i32) {
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort process group kill during Drop teardown
                let _ = kill_process_group(pid, Signal::KILL);
            }
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort child kill during Drop teardown
            let _ = self.child.kill();
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort child reap during Drop teardown
            let _ = self.child.wait();
        }
    }
}

fn spawn(argv: &[String], view: &View, rank: usize) -> Result<Rank, String> {
    let m = &view.members;
    let generation = m.generation;
    let n = m.active().len();
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .process_group(0)
        .env("PURR_GENERATION", generation.to_string())
        .env("PURR_RANK", rank.to_string())
        .env("PURR_WORLD_SIZE", n.to_string())
        .env("PURR_MEMBERS", view.nodes[..n].join(","))
        .env(
            "PURR_PROGRESS_OFFSET",
            view.offsets
                .get(rank)
                .ok_or("missing progress offset")?
                .to_string(),
        )
        .env_remove("PURR_LOCAL_BATCH")
        .env_remove("PURR_GLOBAL_BATCH")
        .env_remove("PURR_RESUME_FROM")
        .env_remove("PURR_SAVE_SEQUENCE");
    if let Some(plan) = &m.balance {
        let share = plan
            .shares
            .get(rank)
            .filter(|s| Some(&s.worker) == m.active().get(rank) && s.items > 0)
            .ok_or("batch plan does not match active worker")?;
        command
            .env("PURR_LOCAL_BATCH", share.items.to_string())
            .env("PURR_GLOBAL_BATCH", plan.total.to_string());
    }
    if let Some(saved) = &m.saved {
        command
            .env("PURR_RESUME_FROM", &saved.id)
            .env("PURR_SAVE_SEQUENCE", saved.sequence.to_string());
    }
    let child = command
        .spawn()
        .map_err(|e| format!("starting {}: {e}", argv[0]))?;
    Ok(Rank {
        generation,
        child,
        reaped: false,
    })
}

pub(super) fn supervise(argv: &[String]) -> Result<i32, String> {
    if argv.is_empty() {
        return Err("worker needs a command".into());
    }
    let base = JobId(env("PURR_SERVICE_ID")?);
    let run = crate::work::own()?;
    let mut running: Option<Rank> = None;
    let mut connection = None;
    loop {
        if let Some(rank) = running.as_mut()
            && let Some(status) = rank.child.try_wait().map_err(|e| e.to_string())?
        {
            rank.reaped = true;
            return Ok(status.code().unwrap_or(1));
        }
        let mut tick = || -> Result<_, CtlError> {
            let ctl = match &mut connection {
                Some(c) => c,
                None => connection.insert(connect()?),
            };
            let mut view = exchange(ctl, base, Op::Ready(run))?;
            let m = &view.members;
            let Some(rank) = m.active().iter().position(|r| *r == run) else {
                running = None;
                return Ok(None);
            };
            if m.plan.elastic
                && running
                    .as_ref()
                    .is_some_and(|r| r.generation != m.generation)
            {
                running = None;
            }
            if !m.joined.contains(&run) {
                view = match exchange(ctl, base, Op::Join(run, m.generation)) {
                    // A peer changed the view while we quiesced. Re-read it.
                    Err(CtlError::Refused(e)) if e.code == ErrorCode::JobState => return Ok(None),
                    result => result?,
                };
            }
            if !view.members.permits(run, view.members.generation) {
                running = None;
                return Ok(None);
            }
            Ok(Some((view, rank)))
        };
        match tick() {
            Ok(Some((view, rank))) if running.is_none() => {
                running = Some(spawn(argv, &view, rank)?);
            }
            Ok(_) => {}
            Err(CtlError::Unreachable(_)) => {
                // Do not run on a cached assignment across an unavailable controller.
                running = None;
                connection = None;
            }
            Err(e) => return Err(e.to_string()),
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}
