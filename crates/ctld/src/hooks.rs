//! `PrologSlurmctld` and `EpilogSlurmctld`.
//!
//! Hooks call back into the controller, so it never waits for one: each is watched through
//! its pidfd like any connection. The one thing that does wait is the launch of a job, which
//! is held here until the job's prolog has succeeded.

use std::collections::{HashMap, VecDeque};
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use purr_core::hostlist;
use purr_core::ids::{NodeIdx, Run};
use purr_core::job::{Exit, Job};
use purr_core::machine::Core;
use purr_core::msg::{CtlMsg, RunInfo};
use purr_core::spec::JobKind;
use purr_core::time::{Span, Time};
use purr_core::trigger::TriggerId;
use purr_net::paths::RUN_DIR_VAR;
use purr_net::poll::Poller;
use rustix::process::{Pid, PidfdFlags, Signal};

/// Tokens of hooks in the poller start here.
pub(crate) const TOKENS: u64 = 1 << 62;

/// Hooks that run at once; the others wait their turn.
const PARALLEL: usize = 8;

/// A hook that runs longer is killed.
const TIME_LIMIT: Duration = Duration::from_secs(300);

/// How many different signals are kept for each node that a launch is held for.
const SIGNALS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Prolog,
    Epilog,
    Trigger,
}

impl Kind {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Prolog => "PrologSlurmctld",
            Self::Epilog => "EpilogSlurmctld",
            Self::Trigger => "strigger",
        }
    }
}

/// Which identity a hook executes as.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RunAs {
    /// Configured `SlurmUser` when the controller runs as root.
    SlurmUser,
    /// Trigger owner identity with explicit supplementary groups.
    Owner {
        uid: u32,
        gid: u32,
        groups: Vec<u32>,
    },
}

/// What a hook belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HookTarget {
    Job(Run),
    Trigger(TriggerId),
}

/// The hooks of one kind for one target, to be run one after another.
pub(crate) struct Hook {
    pub(crate) measured: Option<(Time, Instant)>,
    pub(crate) kind: Kind,
    pub(crate) target: HookTarget,
    pub(crate) run_as: RunAs,
    pub(crate) scripts: VecDeque<String>,
    pub(crate) args: Vec<String>,
    pub(crate) env: Vec<(String, String)>,
}

/// How a [`Hook`] went.
pub(crate) struct Finished {
    pub(crate) measured: Option<(Time, Instant)>,
    pub(crate) kind: Kind,
    pub(crate) target: HookTarget,
    pub(crate) failure: Option<String>,
}

struct Running {
    hook: Hook,
    child: Child,
    pidfd: OwnedFd,
    /// None once it has been killed for taking too long.
    deadline: Option<Instant>,
}

/// A launch order that waits for the job's prolog.
pub(crate) struct Held {
    pub(crate) node: NodeIdx,
    pub(crate) rank: u32,
    pub(crate) info: Arc<RunInfo>,
}

#[derive(Default)]
struct Gate {
    launches: Vec<Held>,
    /// For the nodes that will get it.
    signals: Vec<(NodeIdx, CtlMsg)>,
    /// The prolog failed; what is held will never be sent.
    failed: bool,
}

#[derive(Default)]
pub(crate) struct Hooks {
    waiting: VecDeque<Hook>,
    running: HashMap<u64, Running>,
    started: u64,
    gates: HashMap<Run, Gate>,
    /// As whom a root controller runs them: `SlurmUser`.
    pub(crate) user: Option<(u32, u32)>,
}

impl Hooks {
    pub(crate) fn push(&mut self, hook: Hook) {
        if hook.kind == Kind::Prolog
            && let HookTarget::Job(run) = hook.target
        {
            self.gates.insert(run, Gate::default());
        }
        self.waiting.push_back(hook);
    }

    // --- launches that wait ---------------------------------------------------------

    /// Keeps a launch back if its prolog is not done, and returns it otherwise.
    pub(crate) fn hold(&mut self, launch: Held) -> Option<Held> {
        match self.gates.get_mut(&launch.info.run) {
            Some(gate) => {
                // A node that came back in the meantime is told again; once is enough.
                gate.launches.retain(|l| l.node != launch.node);
                gate.launches.push(launch);
                None
            }
            None => Some(launch),
        }
    }

    /// Forgets what is kept back for runs that are over.
    pub(crate) fn forget(&mut self, over: impl Fn(Run) -> bool) {
        self.gates.retain(|run, _| !over(*run));
    }

    pub(crate) fn gated(&self, run: Run) -> bool {
        self.gates.contains_key(&run)
    }

    /// Drops the launch of a run on a node because the run is being ended. True if there
    /// was one, in which case the node knows nothing of the run.
    pub(crate) fn withdraw(&mut self, node: NodeIdx, run: Run) -> bool {
        let Some(gate) = self.gates.get_mut(&run) else {
            return false;
        };
        let before = gate.launches.len();
        gate.launches.retain(|l| l.node != node);
        let withdrawn = gate.launches.len() < before;
        if gate.failed && gate.launches.is_empty() {
            self.gates.remove(&run);
        }
        withdrawn
    }

    /// A new time limit for a run whose launch is still held.
    pub(crate) fn relimit(&mut self, run: Run, limit: Span) {
        for held in self
            .gates
            .get_mut(&run)
            .iter_mut()
            .flat_map(|g| &mut g.launches)
        {
            Arc::make_mut(&mut held.info).limit = limit;
        }
    }

    /// Keeps a signal for a run whose launch is still held.
    pub(crate) fn keep(&mut self, node: NodeIdx, run: Run, signal: CtlMsg) {
        if let Some(gate) = self.gates.get_mut(&run) {
            let signal = (node, signal);
            let room = gate.signals.len() < SIGNALS * gate.launches.len();
            if room && !gate.signals.contains(&signal) {
                gate.signals.push(signal);
            }
        }
    }

    /// The prolog succeeded: these launches may go out now, and then these signals.
    pub(crate) fn open(&mut self, run: Run) -> (Vec<Held>, Vec<(NodeIdx, CtlMsg)>) {
        let gate = self.gates.remove(&run).unwrap_or_default();
        (gate.launches, gate.signals)
    }

    /// The prolog failed: what is held stays until the order to end the run arrives.
    pub(crate) fn fail(&mut self, run: Run) {
        if let Some(gate) = self.gates.get_mut(&run) {
            gate.failed = true;
            if gate.launches.is_empty() {
                self.gates.remove(&run);
            }
        }
    }

    // --- processes ------------------------------------------------------------------

    /// Starts waiting hooks while there is room. Returns the ones that could not start.
    pub(crate) fn start(&mut self, poller: &Poller) -> Vec<Finished> {
        let mut failed = Vec::new();
        while self.running.len() < PARALLEL {
            let Some(hook) = self.waiting.pop_front() else {
                break;
            };
            failed.extend(self.spawn(hook, poller));
        }
        failed
    }

    fn spawn(&mut self, hook: Hook, poller: &Poller) -> Option<Finished> {
        let script = hook.scripts.front().map_or("", String::as_str);
        if hook.kind == Kind::Trigger {
            if let Err(why) = validate_trigger_program(script) {
                return Some(Finished {
                    measured: hook.measured,
                    kind: hook.kind,
                    target: hook.target,
                    failure: Some(why),
                });
            }
            if hook.args.iter().any(|a| a.as_bytes().contains(&0)) {
                return Some(Finished {
                    measured: hook.measured,
                    kind: hook.kind,
                    target: hook.target,
                    failure: Some("trigger argument contains NUL byte".into()),
                });
            }
        }
        let mut command = Command::new(script);
        command
            .args(&hook.args)
            .env_clear()
            .envs(hook.env.iter().map(|(k, v)| (k, v)))
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        if let Err(why) = apply_run_as(&mut command, &hook.run_as, self.user) {
            return Some(Finished {
                measured: hook.measured,
                kind: hook.kind,
                target: hook.target,
                failure: Some(why),
            });
        }
        let token = TOKENS + self.started;
        self.started += 1;
        let watched = command.spawn().and_then(|child| {
            let pid = Pid::from_child(&child);
            let pidfd = rustix::process::pidfd_open(pid, PidfdFlags::empty())?;
            poller.add(&pidfd, token, false)?;
            Ok((child, pidfd))
        });
        match watched {
            Ok((child, pidfd)) => {
                let deadline = Some(Instant::now() + TIME_LIMIT);
                let running = Running {
                    hook,
                    child,
                    pidfd,
                    deadline,
                };
                self.running.insert(token, running);
                None
            }
            Err(e) => Some(Finished {
                measured: hook.measured,
                kind: hook.kind,
                target: hook.target,
                failure: Some(format!("cannot be run: {e}")),
            }),
        }
    }

    /// The process behind `token` has ended. Returns the outcome once all scripts of its
    /// hook are done.
    pub(crate) fn exited(&mut self, token: u64, poller: &Poller) -> Option<Finished> {
        let status = self.running.get_mut(&token)?.child.try_wait().transpose()?;
        let mut running = self.running.remove(&token)?;
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort pidfd deregistration before drop closes it
        let _ = poller.remove(&running.pidfd);
        let failure = match status {
            Ok(status) if status.success() => {
                running.hook.scripts.pop_front();
                if !running.hook.scripts.is_empty() {
                    return self.spawn(running.hook, poller);
                }
                None
            }
            Ok(status) if running.deadline.is_none() => Some(format!(
                "was killed after {} seconds ({status})",
                TIME_LIMIT.as_secs()
            )),
            Ok(status) => Some(status.to_string()),
            Err(e) => Some(e.to_string()),
        };
        Some(Finished {
            measured: running.hook.measured,
            kind: running.hook.kind,
            target: running.hook.target,
            failure,
        })
    }

    /// When the next running hook will have had its time.
    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.running.values().filter_map(|r| r.deadline).min()
    }

    /// Kills the hooks that have had their time, with their children.
    pub(crate) fn expire(&mut self) {
        let now = Instant::now();
        for running in self.running.values_mut() {
            if running.deadline.is_some_and(|d| d <= now) {
                running.deadline = None;
                kill_group(&running.child);
            }
        }
    }

    /// True if no hook is running or waiting.
    pub(crate) fn idle(&self) -> bool {
        self.running.is_empty() && self.waiting.is_empty()
    }
}

impl Drop for Hooks {
    fn drop(&mut self) {
        for (_, mut running) in self.running.drain() {
            kill_group(&running.child);
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort child reap during Hooks drop after SIGKILL
            let _ = running.child.wait();
        }
    }
}

fn kill_group(child: &Child) {
    // Fails only if the whole group is gone, which is what is wanted.
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=SIGKILL process group fails only if group already exited
    let _ = rustix::process::kill_process_group(Pid::from_child(child), Signal::KILL);
}

/// `2(x3),4`: the CPUs on each node, in order.
fn per_node(cpus: impl Iterator<Item = u32>) -> String {
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for c in cpus {
        match runs.last_mut() {
            Some((value, count)) if *value == c => *count += 1,
            _ => runs.push((c, 1)),
        }
    }
    let text = runs.iter().map(|&(value, count)| match count {
        1 => value.to_string(),
        _ => format!("{value}(x{count})"),
    });
    text.collect::<Vec<_>>().join(",")
}

/// The environment of a hook. It holds nothing of the submitter's own environment.
pub(crate) fn environment(
    kind: Kind,
    job: &Job,
    core: &Core,
    commands: &Path,
    run_dir: &Path,
) -> Vec<(String, String)> {
    let (st, spec) = (core.state(), &job.spec);
    let uid = spec.cred.uid;
    let user = purr_sys::user::by_uid(uid).map_or_else(|| uid.to_string(), |u| u.name);
    let group = purr_sys::user::group_name(spec.cred.gid);
    let allocs = job.alloc.iter().flat_map(|a| &a.nodes);
    let nodes: Vec<&str> = allocs
        .clone()
        .filter_map(|a| st.node_names.get(a.node.idx()).map(String::as_str))
        .collect();
    let started = job.start.map_or(0, Time::secs);
    let ends = job.end.or_else(|| job.start.map(|s| s + job.limit));
    let output = spec.stdio.stdout.clone().or_else(|| {
        (spec.kind == JobKind::Batch).then(|| {
            let default = if job.array.is_some() {
                "slurm-%A_%a.out"
            } else {
                "slurm-%j.out"
            };
            default.to_owned()
        })
    });
    let commands = commands.display();
    let path = format!("{commands}:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin");
    let context = match kind {
        Kind::Prolog => "prolog_slurmctld",
        Kind::Epilog => "epilog_slurmctld",
        Kind::Trigger => "trigger",
    };

    let mut env: Vec<(String, String)> = Vec::new();
    let mut set = |name: &str, value: String| env.push((name.to_owned(), value));
    set("PATH", path);
    set(RUN_DIR_VAR, run_dir.display().to_string());
    set("SLURM_SCRIPT_CONTEXT", context.to_owned());
    set("SLURM_CLUSTER_NAME", core.config().name.clone());
    set("SLURM_JOB_ID", job.id.to_string());
    set("SLURM_JOBID", job.id.to_string());
    set("SLURM_JOB_NAME", spec.name.clone());
    set("SLURM_JOB_USER", user);
    set("SLURM_JOB_UID", uid.to_string());
    set("SLURM_JOB_GID", spec.cred.gid.to_string());
    set(
        "SLURM_JOB_GROUP",
        group.unwrap_or_else(|| spec.cred.gid.to_string()),
    );
    set(
        "SLURM_JOB_ACCOUNT",
        spec.account.clone().unwrap_or_default(),
    );
    set("SLURM_JOB_QOS", spec.qos.clone().unwrap_or_default());
    let partition = job.parts.first().and_then(|p| st.part_names.get(p.idx()));
    set(
        "SLURM_JOB_PARTITION",
        partition.cloned().unwrap_or_default(),
    );
    set("SLURM_JOB_NODELIST", hostlist::compress(&nodes));
    set("SLURM_JOB_NUM_NODES", nodes.len().to_string());
    set("SLURM_JOB_CPUS_PER_NODE", per_node(allocs.map(|a| a.cpus)));
    set("SLURM_JOB_START_TIME", started.to_string());
    set("SLURM_JOB_END_TIME", ends.map_or(0, Time::secs).to_string());
    set("SLURM_JOB_RESTART_COUNT", job.attempt.to_string());
    let shares = if spec.res.exclusive { "NO" } else { "OK" };
    set("SLURM_JOB_OVERSUBSCRIBE", shares.to_owned());
    set("SLURM_JOB_WORK_DIR", spec.cwd.clone());
    let stdin = spec.stdio.stdin.clone();
    set(
        "SLURM_JOB_STDIN",
        stdin.unwrap_or_else(|| "/dev/null".into()),
    );
    set("SLURM_JOB_STDOUT", output.clone().unwrap_or_default());
    let stderr = spec.stdio.stderr.clone().or(output);
    set("SLURM_JOB_STDERR", stderr.unwrap_or_default());
    if let Some(comment) = &spec.comment {
        set("SLURM_JOB_COMMENT", comment.clone());
    }
    if let Some(constraint) = &spec.res.constraint {
        set("SLURM_JOB_CONSTRAINTS", constraint.to_string());
    }
    if let Some(array) = job.array
        && let Some(meta) = st.arrays.get(&array.base)
    {
        set("SLURM_ARRAY_JOB_ID", array.base.to_string());
        set("SLURM_ARRAY_TASK_ID", array.task.to_string());
        set("SLURM_ARRAY_TASK_COUNT", meta.count.to_string());
        set("SLURM_ARRAY_TASK_MIN", meta.min.to_string());
        set("SLURM_ARRAY_TASK_MAX", meta.max.to_string());
        set("SLURM_ARRAY_TASK_STEP", meta.step.to_string());
    }
    if kind == Kind::Epilog {
        let raw = |e: Exit| (u32::from(e.code) << 8 | u32::from(e.signal)).to_string();
        set("SLURM_JOB_EXIT_CODE", raw(job.exit));
        let pair = format!("{}:{}", job.exit.code, job.exit.signal);
        set("SLURM_JOB_EXIT_CODE2", pair);
        let steps = job.steps.iter().map(|s| s.exit);
        let worst = steps.fold(Exit::default(), Exit::worst);
        set("SLURM_JOB_DERIVED_EC", raw(worst));
    }
    env
}

fn validate_trigger_program(program: &str) -> Result<(), String> {
    if program.is_empty() {
        return Err("trigger program path is empty".into());
    }
    if program.as_bytes().contains(&0) {
        return Err("trigger program path contains NUL byte".into());
    }
    let path = Path::new(program);
    if !path.is_absolute() {
        return Err(format!(
            "trigger program must be an absolute path: {program}"
        ));
    }
    let meta = std::fs::metadata(path).map_err(|e| format!("cannot stat trigger program: {e}"))?;
    if !meta.file_type().is_file() {
        return Err("trigger program must be a regular file".into());
    }
    let mode = meta.mode();
    if mode & 0o6000 != 0 {
        return Err("trigger program must not have setuid or setgid bits".into());
    }
    if mode & 0o111 == 0 {
        return Err("trigger program must be executable".into());
    }
    Ok(())
}

fn apply_run_as(
    command: &mut Command,
    run_as: &RunAs,
    slurm_user: Option<(u32, u32)>,
) -> Result<(), String> {
    apply_run_as_for(
        command,
        run_as,
        slurm_user,
        rustix::process::geteuid().as_raw(),
    )
}

fn apply_run_as_for(
    command: &mut Command,
    run_as: &RunAs,
    slurm_user: Option<(u32, u32)>,
    effective_uid: u32,
) -> Result<(), String> {
    match run_as {
        RunAs::SlurmUser => {
            if let Some((uid, gid)) = slurm_user {
                command.uid(uid).gid(gid);
            }
            Ok(())
        }
        RunAs::Owner { uid, gid, groups } => {
            if effective_uid == 0 {
                purr_sys::user::apply_owner_drop(command, *uid, *gid, groups.clone());
                Ok(())
            } else if effective_uid == *uid {
                Ok(())
            } else {
                Err(format!(
                    "non-root controller (uid {effective_uid}) cannot run trigger owned by uid {uid}"
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn cpus_per_node_are_run_length_encoded() {
        assert_eq!(per_node([2, 2, 2, 4].into_iter()), "2(x3),4");
        assert_eq!(per_node([8].into_iter()), "8");
        assert_eq!(per_node([1, 2, 1].into_iter()), "1,2,1");
    }

    #[test]
    fn validate_trigger_program_rejects_bad_paths_and_setid() {
        assert!(validate_trigger_program("").is_err());
        assert!(validate_trigger_program("relative/bin").is_err());
        assert!(validate_trigger_program("/bin/true\0bad").is_err());
        let dir = tempfile::tempdir().ok();
        assert!(dir.is_some());
        if let Some(dir) = dir {
            let dir_path = dir.path();
            assert!(validate_trigger_program(&dir_path.display().to_string()).is_err());

            let plain = dir_path.join("hook");
            assert!(std::fs::write(&plain, b"#!/bin/sh\n").is_ok());
            assert!(
                std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o644)).is_ok()
            );
            assert!(validate_trigger_program(&plain.display().to_string()).is_err());

            assert!(
                std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o755)).is_ok()
            );
            assert!(validate_trigger_program(&plain.display().to_string()).is_ok());

            assert!(
                std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o4755)).is_ok()
            );
            assert!(validate_trigger_program(&plain.display().to_string()).is_err());

            assert!(
                std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o2755)).is_ok()
            );
            assert!(validate_trigger_program(&plain.display().to_string()).is_err());
        }
    }

    #[test]
    fn trigger_hook_does_not_gate_launches() {
        let mut hooks = Hooks::default();
        let run = Run {
            job: purr_core::ids::JobId(7),
            attempt: 0,
        };
        hooks.push(Hook {
            measured: None,
            kind: Kind::Trigger,
            target: HookTarget::Trigger(TriggerId(1)),
            run_as: RunAs::Owner {
                uid: 1000,
                gid: 1000,
                groups: vec![1000],
            },
            scripts: VecDeque::from(["/bin/true".to_owned()]),
            args: vec!["7".to_owned()],
            env: Vec::new(),
        });
        assert!(!hooks.gated(run));
        assert!(hooks.gates.is_empty());
    }

    #[test]
    fn non_root_refuses_foreign_uid_trigger() {
        let mut cmd = Command::new("/bin/true");
        let foreign = RunAs::Owner {
            uid: 1001,
            gid: 1001,
            groups: vec![1001],
        };
        assert!(apply_run_as_for(&mut cmd, &foreign, None, 1000).is_err());
        let same = RunAs::Owner {
            uid: 1000,
            gid: 1000,
            groups: vec![1000],
        };
        assert!(apply_run_as_for(&mut cmd, &same, None, 1000).is_ok());
    }
}
