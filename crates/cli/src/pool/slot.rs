//! One worker on one private pipe pair. Its tenant is fixed at admission.
//! Return to service requires a fresh reset response for this exact call.

use std::os::unix::process::CommandExt;
use std::process::Command;
use std::time::{Duration, Instant};

use purr_core::ids::{JobId, Run};
use purr_core::job::JobState;
use purr_core::msg::JobSel;
use purr_core::pool::{Fence, Tenant};
use purr_core::spec::JobKind;

use super::{Call, MAX_OUTPUT, Pool, wire::Wire};
use crate::ctl::Controller;

fn random() -> Result<u128, String> {
    let mut bytes = [0; 16];
    purr_sys::os::random(&mut bytes).map_err(|e| e.to_string())?;
    Ok(u128::from_le_bytes(bytes))
}

pub(super) struct Slot {
    pub(super) run: Run,
    tenant: Tenant,
    token: String,
    sandbox: bool,
    protected: Option<String>,
    wire: Wire,
    used: u32,
}

fn owner(
    run: Run,
    sandbox: bool,
    protected: Option<&str>,
    token: &str,
) -> Result<Option<Tenant>, String> {
    let mut ctl = Controller::connect().map_err(|e| e.to_string())?;
    let timeout = Some(Duration::from_secs(5));
    ctl.conn()
        .stream()
        .set_read_timeout(timeout)
        .map_err(|e| e.to_string())?;
    ctl.conn()
        .stream()
        .set_write_timeout(timeout)
        .map_err(|e| e.to_string())?;
    let jobs = ctl
        .look_up(vec![JobSel::job(run.job)])
        .map_err(|e| e.to_string())?;
    let [job] = jobs.jobs.as_slice() else {
        return Ok(None);
    };
    if job.run() != run
        || job.state != JobState::Running
        || job.ending.is_some()
        || !job.holds_resources()
        || job.spec.kind != JobKind::Run
        || job.spec.throwaway != sandbox
        || job.spec.tenant.as_deref() != protected
        || job.spec.res.required_tenant() != protected
        || job.spec.argv.get(4).is_none_or(|v| v != token)
    {
        return Ok(None);
    }
    Ok(Some(Tenant {
        uid: job.spec.cred.uid,
        scope: job.spec.scope.clone(),
        account: job.spec.account.clone(),
    }))
}

impl Slot {
    pub(super) fn launch(pool: &Pool) -> Result<Self, String> {
        let config = &pool.config;
        let deadline = Instant::now() + config.startup;
        let token = format!("{:032x}", random()?);
        let mut cmd = Command::new(purr_sys::os::this_program());
        cmd.arg0("purr")
            .args(["pool", "_launch"])
            .arg(std::process::id().to_string())
            .args(["-N1", "-n1", "--mpi=none", "--job-name=purr-pool"])
            .args(&config.resources);
        if config.sandbox {
            cmd.arg("--pool-sandbox");
        }
        for (key, _) in std::env::vars_os() {
            if let Some(name) = key.to_str()
                && (name.starts_with("SRUN_")
                    || name.starts_with("SLURM_") && !matches!(name, "SLURM_CONF" | "SLURM_JWT"))
            {
                cmd.env_remove(key);
            }
        }
        let mode = if config.protected.is_some() {
            "tenant"
        } else if config.backend {
            "backend"
        } else {
            "sandbox"
        };
        cmd.env_remove("PURR_AGENT")
            .env_remove("PURR_INDEXED_LOGS")
            .args(["--", "purr", "pool", "_worker", mode, &token])
            .args(&config.argv);
        let mut wire = Wire::start(&mut cmd)?;
        let greeting = wire.line(deadline)?;
        let fields = greeting.split_ascii_whitespace().collect::<Vec<_>>();
        let ["SLOT", echoed, uid, job, attempt] = fields.as_slice() else {
            return Err("malformed worker greeting".into());
        };
        let run = Run {
            job: JobId(job.parse().map_err(|_| "invalid worker job")?),
            attempt: attempt.parse().map_err(|_| "invalid worker attempt")?,
        };
        if *echoed != token || wire.line(deadline)? != "READY 1" {
            return Err("worker failed its warm-up handshake".into());
        }
        let tenant = owner(run, config.sandbox, config.protected.as_deref(), &token)?
            .ok_or("slot has no active allocation")?;
        let worker = uid.parse::<u32>().map_err(|_| "invalid worker identity")?;
        if config.protected.is_some() && worker < 65536
            || config.protected.is_none() && worker != tenant.uid
        {
            return Err("worker identity differs from its job".into());
        }
        let mut session = pool.tenant.lock().map_err(|_| "pool owner unavailable")?;
        if *session.get_or_insert_with(|| tenant.clone()) != tenant {
            return Err("the worker belongs to another user, scope or account".into());
        }
        Ok(Self {
            run,
            tenant,
            token,
            sandbox: config.sandbox,
            protected: config.protected.clone(),
            wire,
            used: 0,
        })
    }

    pub(super) fn live(&self) -> Result<bool, String> {
        Ok(owner(
            self.run,
            self.sandbox,
            self.protected.as_deref(),
            &self.token,
        )?
        .as_ref()
            == Some(&self.tenant))
    }

    pub(super) fn call(
        &mut self,
        pool: &Pool,
        call: &Call,
        deadline: Instant,
    ) -> Result<(u8, String, bool), String> {
        let id = call.id;
        self.wire.send(
            format!("CALL {id} {}\n", call.payload.len()).as_bytes(),
            deadline,
        )?;
        self.wire.send(&call.payload, deadline)?;
        let header = self.wire.line(deadline)?;
        let fields = header.split_ascii_whitespace().collect::<Vec<_>>();
        let ["RESULT", claimed, code, count] = fields.as_slice() else {
            return Err("invalid result header".into());
        };
        if claimed.parse::<u64>().ok() != Some(id) {
            return Err("stale worker result".into());
        }
        let code = code.parse::<u8>().map_err(|_| "invalid exit code")?;
        let len = count
            .parse::<usize>()
            .ok()
            .filter(|n| *n <= MAX_OUTPUT)
            .ok_or("invalid or oversized output")?;
        let mut output = vec![0; len];
        self.wire.read(&mut output, deadline)?;
        let data = String::from_utf8(output).map_err(|_| "invalid UTF-8 response")?;
        self.used += 1;
        let keep = code == 0 && self.used < pool.config.reuse;
        if keep {
            let challenge = random()?;
            let expected = Fence {
                tenant: self.tenant.clone(),
                run: self.run,
                request: id,
                challenge,
            };
            self.wire.send(
                format!("RESET {id} {challenge:032x}\n").as_bytes(),
                deadline,
            )?;
            let receipt = self.wire.line(deadline)?;
            let fields = receipt.split_ascii_whitespace().collect::<Vec<_>>();
            let [verdict, request, nonce] = fields.as_slice() else {
                return Err("worker did not confirm reset".into());
            };
            let tenant = owner(
                self.run,
                self.sandbox,
                self.protected.as_deref(),
                &self.token,
            )?
            .ok_or("the allocation ended during reset")?;
            let observed = Fence {
                tenant,
                run: self.run,
                request: request.parse().map_err(|_| "invalid reset request")?,
                challenge: u128::from_str_radix(nonce, 16)
                    .map_err(|_| "invalid reset challenge")?,
            };
            if !expected.permits(&observed, *verdict == "CLEAN") || Instant::now() >= deadline {
                return Err("reset failed or was stale, worker retired".into());
            }
        }
        Ok((code, data, keep))
    }

    pub(super) fn shutdown(self, deadline: Instant) -> Result<(), String> {
        self.wire.shutdown(deadline)
    }
}
