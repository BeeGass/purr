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

use super::{Call, MAX_OUTPUT, PhaseTimes, Pool, wire::Wire, zeroize_string, zeroize_vec};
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

impl Drop for Slot {
    fn drop(&mut self) {
        zeroize_string(&mut self.token);
    }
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
        let mut token = format!("{:032x}", random()?);
        let outcome = (|| {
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
                        || name.starts_with("SLURM_")
                            && !matches!(name, "SLURM_CONF" | "SLURM_JWT"))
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
            let mut greeting = wire.line(deadline)?;
            let parsed = {
                let fields = greeting.split_ascii_whitespace().collect::<Vec<_>>();
                match fields.as_slice() {
                    ["SLOT", echoed, uid, job, attempt] => {
                        let job_id = job.parse().map_err(|_| "invalid worker job".to_owned());
                        let att = attempt
                            .parse()
                            .map_err(|_| "invalid worker attempt".to_owned());
                        let uid = uid
                            .parse::<u32>()
                            .map_err(|_| "invalid worker identity".to_owned());
                        let echoed_ok = *echoed == token;
                        Ok((echoed_ok, uid, job_id, att))
                    }
                    _ => Err("malformed worker greeting".to_owned()),
                }
            };
            zeroize_string(&mut greeting);
            let (echoed_ok, worker_uid, job_id, att) = parsed?;
            let run = Run {
                job: JobId(job_id?),
                attempt: att?,
            };
            let worker_uid = worker_uid?;
            let mut ready = wire.line(deadline)?;
            let ready_ok = ready == "READY 1";
            zeroize_string(&mut ready);
            if !echoed_ok || !ready_ok {
                return Err("worker failed its warm-up handshake".into());
            }
            let tenant = owner(run, config.sandbox, config.protected.as_deref(), &token)?
                .ok_or("slot has no active allocation")?;
            if config.protected.is_some() && worker_uid < 65536
                || config.protected.is_none() && worker_uid != tenant.uid
            {
                return Err("worker identity differs from its job".into());
            }
            let mut session = pool.tenant.lock().map_err(|_| "pool owner unavailable")?;
            if *session.get_or_insert_with(|| tenant.clone()) != tenant {
                return Err("the worker belongs to another user, scope or account".into());
            }
            Ok::<_, String>((run, tenant, wire))
        })();
        match outcome {
            Ok((run, tenant, wire)) => Ok(Self {
                run,
                tenant,
                token,
                sandbox: config.sandbox,
                protected: config.protected.clone(),
                wire,
                used: 0,
            }),
            Err(e) => {
                zeroize_string(&mut token);
                Err(e)
            }
        }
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
        phases: &mut PhaseTimes,
    ) -> Result<(u8, String, bool), String> {
        let id = call.id;
        let call_start = Instant::now();
        let outcome = (|| {
            let mut req_header = format!("CALL {id} {}\n", call.payload.len());
            let sent = self.wire.send(req_header.as_bytes(), deadline);
            zeroize_string(&mut req_header);
            sent?;
            self.wire.send(&call.payload, deadline)?;
            let mut header = self.wire.line(deadline)?;
            let parsed = {
                let fields = header.split_ascii_whitespace().collect::<Vec<_>>();
                match fields.as_slice() {
                    ["RESULT", claimed, code, count] => {
                        let claimed_ok = claimed.parse::<u64>().ok() == Some(id);
                        let code_parsed = code.parse::<u8>();
                        let len_parsed = count.parse::<usize>().ok().filter(|n| *n <= MAX_OUTPUT);
                        Ok((claimed_ok, code_parsed, len_parsed))
                    }
                    _ => Err("invalid result header".to_owned()),
                }
            };
            zeroize_string(&mut header);
            let (claimed_ok, code_parsed, len_parsed) = parsed?;
            if !claimed_ok {
                return Err("stale worker result".into());
            }
            let code = code_parsed.map_err(|_| "invalid exit code")?;
            let len = len_parsed.ok_or("invalid or oversized output")?;
            let mut output = vec![0; len];
            if let Err(e) = self.wire.read(&mut output, deadline) {
                zeroize_vec(&mut output);
                return Err(e);
            }
            let data = String::from_utf8(output).map_err(|e| {
                let mut invalid = e.into_bytes();
                zeroize_vec(&mut invalid);
                "invalid UTF-8 response".to_owned()
            })?;
            Ok::<_, String>((code, data))
        })();
        phases.call = call_start.elapsed().as_micros();
        let (code, mut data) = outcome?;
        self.used += 1;
        let keep = code == 0 && self.used < pool.config.reuse;
        if keep {
            let reset_start = Instant::now();
            let reset = (|| {
                let challenge = random()?;
                let expected = Fence {
                    tenant: self.tenant.clone(),
                    run: self.run,
                    request: id,
                    challenge,
                };
                let mut reset_frame = format!("RESET {id} {challenge:032x}\n");
                let sent = self.wire.send(reset_frame.as_bytes(), deadline);
                zeroize_string(&mut reset_frame);
                sent?;
                let mut receipt = self.wire.line(deadline)?;
                let parsed = {
                    let fields = receipt.split_ascii_whitespace().collect::<Vec<_>>();
                    match fields.as_slice() {
                        [verdict, request, nonce] => {
                            let clean = *verdict == "CLEAN";
                            let parsed_request = request.parse::<u64>();
                            let parsed_nonce = u128::from_str_radix(nonce, 16);
                            Ok((clean, parsed_request, parsed_nonce))
                        }
                        _ => Err("worker did not confirm reset".to_owned()),
                    }
                };
                zeroize_string(&mut receipt);
                let (clean, parsed_request, parsed_nonce) = parsed?;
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
                    request: parsed_request.map_err(|_| "invalid reset request")?,
                    challenge: parsed_nonce.map_err(|_| "invalid reset challenge")?,
                };
                if !expected.permits(&observed, clean) || Instant::now() >= deadline {
                    return Err("reset failed or was stale, worker retired".into());
                }
                Ok::<_, String>(())
            })();
            phases.reset = reset_start.elapsed().as_micros();
            if let Err(e) = reset {
                zeroize_string(&mut data);
                return Err(e);
            }
        }
        Ok((code, data, keep))
    }

    pub(super) fn shutdown(mut self, deadline: Instant) -> Result<(), String> {
        self.wire.shutdown(deadline)
    }
}
