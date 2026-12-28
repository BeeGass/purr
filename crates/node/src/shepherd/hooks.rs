//! The node's `Prolog` and `Epilog`: the environment they get and how they are run.

use std::io;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use purr_core::job::{Exit, NodeEnd};
use purr_core::jobenv::job_env;
use purr_sys::process::Exited;

use super::{GRACE, Shepherd, Source, log, span};
use crate::env::Env;

impl Shepherd {
    /// The environment of the node's prolog and epilog: nothing of the user's.
    pub(super) fn hook_env(&self, context: &str) -> Env {
        const COPIED: [&str; 11] = [
            "SLURM_JOB_ID",
            "SLURM_JOBID",
            "SLURM_JOB_UID",
            "SLURM_JOB_GID",
            "SLURM_JOB_ACCOUNT",
            "SLURM_JOB_PARTITION",
            "SLURM_JOB_QOS",
            "SLURM_JOB_NODELIST",
            "SLURM_JOB_NUM_NODES",
            "SLURM_JOB_CPUS_PER_NODE",
            "SLURMD_NODENAME",
        ];
        const ALSO: [&str; 4] = [
            "SLURM_CLUSTER_NAME",
            "SLURM_NODELIST",
            "SLURM_JOB_START_TIME",
            "SLURM_JOB_END_TIME",
        ];
        let mut env = Env::default();
        let job = job_env(&self.info, Some(self.rank));
        env.extend(
            job.into_iter()
                .filter(|(name, _)| COPIED.contains(&&**name) || ALSO.contains(&&**name)),
        );
        let spec = &self.info.spec;
        env.set("SLURM_UID", spec.cred.uid.to_string());
        env.set("SLURM_JOB_USER", &self.user);
        env.set("SLURM_JOB_WORK_DIR", &spec.cwd);
        env.set("SLURM_JOB_RESTART_COUNT", self.info.run.attempt.to_string());
        for (name, value) in [
            ("SLURM_JOB_COMMENT", &spec.comment),
            ("SLURM_JOB_STDIN", &spec.stdio.stdin),
            ("SLURM_JOB_STDOUT", &spec.stdio.stdout),
            ("SLURM_JOB_STDERR", &spec.stdio.stderr),
        ] {
            if let Some(value) = value {
                env.set(name, value);
            }
        }
        self.gpus.variables(&mut env, None);
        env.set("SLURM_SCRIPT_CONTEXT", context);
        env
    }

    pub(super) fn hook_variables(env: &Env) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
        let (strings, []) = env.strings([]);
        // The kernel starts nothing with a longer variable, and a job's comment must not keep
        // the site's script from running.
        let fits = strings
            .iter()
            .filter(|s| s.as_bytes_with_nul().len() <= 32 * rustix::param::page_size());
        fits.filter_map(|s| {
            let bytes = s.as_bytes();
            let at = bytes.iter().position(|&b| b == b'=')?;
            let os = <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes;
            Some((os(&bytes[..at]).to_owned(), os(&bytes[at + 1..]).to_owned()))
        })
        .collect()
    }

    fn hook(path: &str, env: &Env) -> io::Result<Child> {
        Command::new(path)
            .env_clear()
            .envs(Self::hook_variables(env))
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
    }

    pub(super) fn start_prolog(&mut self, which: usize) {
        let Some(path) = self.order.params.prolog.get(which).cloned() else {
            return self.start_job();
        };
        let env = self.hook_env("prolog_slurmd");
        self.phases.start_prolog();
        let started = Self::hook(&path, &env).and_then(|child| {
            let pid = child.id();
            let raw = rustix::process::Pid::from_raw(pid as i32)
                .ok_or_else(|| io::Error::other("no pid"))?;
            let pidfd = rustix::process::pidfd_open(raw, rustix::process::PidfdFlags::empty())?;
            let token = self.watcher.add(&pidfd, Source::Prolog)?;
            Ok((pid, token, pidfd))
        });
        match started {
            Ok((pid, token, pidfd)) => self.prolog = Some((pid, token, pidfd, which)),
            Err(e) => {
                self.phases.end_prolog(false);
                self.fail(
                    NodeEnd::BadNode,
                    format!("cannot run the prolog {path}: {e}"),
                );
            }
        }
    }

    pub(super) fn prolog_done(&mut self, exited: Exited) {
        let Some((_, token, pidfd, which)) = self.prolog.take() else {
            return;
        };
        self.watcher.remove(token, &pidfd);
        self.phases
            .end_prolog(exited.code == 0 && exited.signal == 0);
        // One that we killed, because the run is being ended, has not failed.
        if self.ending.is_some() {
            return;
        }
        if exited.code == 0 && exited.signal == 0 {
            self.start_prolog(which + 1);
        } else {
            let path = self.order.params.prolog.get(which).cloned();
            let why = format!(
                "the prolog {} failed with {}:{}",
                path.unwrap_or_default(),
                exited.code,
                exited.signal
            );
            self.fail(NodeEnd::BadNode, why);
        }
    }

    /// Runs the node's epilogs. False if one could not be run or did not succeed.
    pub(super) fn run_epilog(&self) -> bool {
        let mut env = self.hook_env("epilog_slurmd");
        let raw = |e: Exit| u32::from(e.code) << 8 | u32::from(e.signal);
        let derived = self
            .records
            .iter()
            .map(|r| r.exit)
            .fold(Exit::default(), Exit::worst);
        env.set("SLURM_JOB_EXIT_CODE", raw(self.exit).to_string());
        env.set(
            "SLURM_JOB_EXIT_CODE2",
            format!("{}:{}", self.exit.code, self.exit.signal),
        );
        env.set("SLURM_JOB_DERIVED_EC", raw(derived).to_string());
        let mut fine = true;
        for path in &self.order.params.epilog {
            let mut child = match Self::hook(path, &env) {
                Ok(child) => child,
                Err(e) => {
                    log(format!("cannot run the epilog {path}: {e}"));
                    fine = false;
                    continue;
                }
            };
            let until = Instant::now() + span(self.order.params.unkillable_after).max(GRACE);
            loop {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        if !status.success() {
                            log(format!("the epilog {path} failed: {status}"));
                            fine = false;
                        }
                        break;
                    }
                    Ok(None) if Instant::now() < until => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    _ => {
                        log(format!("the epilog {path} did not end"));
                        fine = false;
                        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort kill of timed-out epilog
                        let _ = child.kill();
                        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort reap of killed epilog
                        let _ = child.wait();
                        break;
                    }
                }
            }
        }
        fine
    }
}
