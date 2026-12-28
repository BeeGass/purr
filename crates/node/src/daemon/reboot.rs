//! Invoke only a currently configured, trusted local program. Persist the
//! dispatch before starting it. Uncertain shutdown never triggers a retry.
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use purr_core::msg::NodeMsg;
use purr_core::reboot::Dispatch;

use super::{Daemon, log};
use crate::{shepherd, spool};

pub(super) struct Running {
    ticket: u64,
    check: bool,
    child: Child,
    until: Instant,
}

impl Daemon {
    /// A program may survive a service restart. It inherits the lock on
    /// standard input until it has finished every site action.
    pub(super) fn restart_lock(&self) -> io::Result<File> {
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(0o600)
            .open(self.options.spool_dir.join("restart-active-v1"))?;
        lock.try_lock().map_err(io::Error::other)?;
        Ok(lock)
    }
    pub(super) fn restart_order(&mut self, request: &Dispatch) {
        if let Some(active) = &self.restart
            && active.ticket == request.ticket
            && active.check == request.check
        {
            return;
        }
        let result = self.start_restart(request);
        match result {
            Ok(Some(running)) => self.restart = Some(running),
            Ok(None) => self.send(&NodeMsg::RebootResult(request.ticket, request.check, true)),
            Err(e) => {
                log(format!("restart operation refused: {e}"));
                self.send(&NodeMsg::RebootResult(request.ticket, request.check, false));
            }
        }
    }

    fn start_restart(&self, request: &Dispatch) -> io::Result<Option<Running>> {
        let now = shepherd::now();
        if !self.welcomed
            || self.restart.is_some()
            || self.hardware.boot_id.is_empty()
            || self.hardware.boot_id != request.boot
            || now >= request.until
            || self.params.reboot_program.as_deref() != Some(&request.program)
            || self.hardware_fault.is_some()
            || self.tenant_fault.is_some()
            || self.hardware_owner.is_some()
            || !matches!(crate::equipment::pending(&self.options.spool_dir), Ok(None))
            || self.tenant_owner.is_some()
            || self.runs.values().any(|r| r.report.is_none())
        {
            return Err(io::Error::other(
                "busy, expired or mismatched restart order",
            ));
        }
        let lock = self.restart_lock()?;
        let program = if request.check {
            let Some(health) = &self.params.health_check else {
                return Ok(None);
            };
            health
        } else {
            &request.program
        };
        purr_plugin::trust::check(Path::new(program), &[self.uid], &[])
            .map_err(io::Error::other)?;
        if !request.check {
            let dir = &self.options.spool_dir;
            let path = dir.join("restart-issued-v1");
            let mut saved = 0;
            if path.try_exists()? {
                let previous = fs::read_to_string(&path)?;
                let (boot, ticket) = previous
                    .split_once(' ')
                    .ok_or_else(|| io::Error::other("invalid restart receipt"))?;
                let ticket = ticket.parse::<u64>().map_err(io::Error::other)?;
                if ticket == 0 || boot.is_empty() {
                    return Err(io::Error::other("invalid restart receipt"));
                }
                if boot == request.boot {
                    saved = ticket;
                }
            }
            if !purr_core::reboot::fresh_ticket(saved, request.ticket) {
                return Err(io::Error::other("replayed restart ticket"));
            }
            spool::write(
                &path,
                format!("{} {}", request.boot, request.ticket).as_bytes(),
            )?;
            File::open(path)?.sync_all()?;
            File::open(dir)?.sync_all()?;
        }
        let now = shepherd::now();
        if now >= request.until {
            return Err(io::Error::other(
                "restart expired while recording ownership",
            ));
        }
        let remaining = (request.until - now).0.clamp(1, 60_000);
        let child = Command::new(program)
            .current_dir("/")
            .env_clear()
            .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
            .env("SLURMD_NODENAME", &self.options.name)
            .env("PURR_REBOOT_TICKET", request.ticket.to_string())
            .stdin(Stdio::from(lock))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()?;
        Ok(Some(Running {
            ticket: request.ticket,
            check: request.check,
            child,
            until: Instant::now() + Duration::from_millis(remaining as u64),
        }))
    }

    pub(super) fn poll_restart(&mut self, now: Instant) {
        let Some(mut active) = self.restart.take() else {
            return;
        };
        let ok = match active.child.try_wait() {
            Ok(None) if now < active.until => {
                self.restart = Some(active);
                return;
            }
            Ok(Some(result)) => result.success(),
            _ => {
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort kill of timed-out reboot hook process group
                let _ = purr_sys::process::kill(-(active.child.id() as i32), libc::SIGKILL);
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort reap of timed-out reboot hook
                let _ = active.child.wait();
                false
            }
        };
        self.send(&NodeMsg::RebootResult(active.ticket, active.check, ok));
    }
}
