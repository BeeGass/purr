//! The submission of a new job: the cluster it goes to, the request itself, and how a
//! refusal is reported.

use std::time::Duration;

use purr_core::job::Reason;
use purr_core::msg::{ErrorCode, Reply};
use purr_core::spec::JobSpec;
use purr_core::time::Time;

use super::{Cmd, Halt, Settings, answers_programs, exit_error, print, say};
use crate::ctl::{self, Controller, CtlError, Target};
use crate::{agent, text};

/// How often a submission is tried while the controller holds as many jobs as it may.
const ATTEMPTS: u64 = 15;

/// The cluster for a new job among those of `-M`: the one that is named, or of several the one
/// where `test` says it would start first. A tie goes to the own cluster, then to the order
/// given. One that cannot be reached or does not accept the job is reported and left out.
pub(crate) fn choose_cluster(
    cmd: Cmd,
    list: &str,
    test: impl Fn(&mut Controller) -> Result<Reply, Failure>,
) -> Result<Target, Halt> {
    // Not the helper of the query commands: it sorts, and here the order decides ties.
    let mut targets = ctl::clusters(list).map_err(|why| cmd.fail(&why))?;
    if targets.len() == 1 {
        return Ok(targets.remove(0));
    }
    let mut best: Option<((Time, bool), Target)> = None;
    for target in targets {
        let tried = target.connect().map_err(Failure::from);
        match tried.and_then(|mut ctl| test(&mut ctl)) {
            Ok(Reply::Estimate { start, .. }) => {
                let key = (start, !target.is_own());
                if best.as_ref().is_none_or(|b| key < b.0) {
                    best = Some((key, target));
                }
            }
            Ok(_) => {}
            Err(failure) => {
                let (name, why) = (&target.name, failure.why);
                cmd.complain(&format!("Problem with submit to cluster {name}: {why}"));
            }
        }
    }
    let best = best.map(|b| b.1);
    best.ok_or_else(|| cmd.fail("Can't run on any of the specified clusters"))
}

/// Why a submission failed.
#[derive(Debug)]
pub(crate) struct Failure {
    pub(crate) why: String,
    /// The limit that the job would break, which Slurm names first.
    pub(crate) limit: Option<&'static str>,
    pub(crate) detail: Option<String>,
    /// The same for a program.
    error: Box<agent::Error>,
    /// What plugins of the controller said on the way.
    notes: Vec<String>,
}

impl Failure {
    /// A plugin of the commands does not let the job through.
    pub(crate) fn rejected(why: &str) -> Self {
        Self {
            why: why.to_owned(),
            limit: None,
            detail: None,
            error: Box::new(agent::Error::new(ErrorCode::Rejected.name(), why)),
            notes: Vec::new(),
        }
    }
}

impl From<CtlError> for Failure {
    fn from(e: CtlError) -> Self {
        Self {
            why: e.to_string(),
            limit: None,
            detail: None,
            error: Box::new(agent::Error::from(&e)),
            notes: Vec::new(),
        }
    }
}

/// Submits a job, or only checks it, waiting a while if the controller is full.
pub(crate) fn try_submit(
    cmd: Cmd,
    ctl: &mut Controller,
    spec: &JobSpec,
    script: Option<&[u8]>,
    env: &[u8],
    test: bool,
) -> Result<Reply, Failure> {
    checked_submit(cmd, ctl, spec, script, env, (test, false))
}

pub(crate) fn checked_submit(
    cmd: Cmd,
    ctl: &mut Controller,
    spec: &JobSpec,
    script: Option<&[u8]>,
    env: &[u8],
    (test, preflight): (bool, bool),
) -> Result<Reply, Failure> {
    checked_batch(cmd, ctl, spec, script, env, (test, preflight), None)
}

fn env_value(env: &[u8], key: &str) -> Option<String> {
    for item in env.split(|b| *b == 0) {
        let Ok(text) = std::str::from_utf8(item) else {
            continue;
        };
        if let Some(val) = text.strip_prefix(key).and_then(|s| s.strip_prefix('=')) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

pub(crate) fn checked_batch(
    cmd: Cmd,
    ctl: &mut Controller,
    spec: &JobSpec,
    script: Option<&[u8]>,
    env: &[u8],
    (test, preflight): (bool, bool),
    race: Option<&purr_core::scope::Race>,
) -> Result<Reply, Failure> {
    // The commands that Slurm does not have need not do as Slurm does.
    let strict = preflight || matches!(cmd, Cmd::Run | Cmd::Batch | Cmd::AgentRun);
    // Keep one inventory snapshot across retries of the same submission.
    let mut expanded;
    let spec = if Controller::needs_inventory(spec) {
        expanded = spec.clone();
        ctl.resolve_submission(&mut expanded)?;
        &expanded
    } else {
        spec
    };
    let mut attempt = 0;
    let mut opened = None;
    loop {
        attempt += 1;
        let mut submitted = spec.clone();
        if submitted.wckey.is_none() {
            submitted.wckey = env_value(env, "SLURM_WCKEY");
        }
        if submitted.burst_buffer.is_none() {
            submitted.burst_buffer = env_value(env, "SLURM_BURST_BUFFER");
        }
        if let Some(rule) = race {
            let path = spec
                .scope
                .as_deref()
                .ok_or_else(|| Failure::rejected("missing race scope"))?;
            let scope = ctl.race_scope(path)?.ok_or_else(|| {
                Failure::rejected("no visible --race-group, open it first with purr agent start")
            })?;
            if scope.ended.is_some() || opened.is_some_and(|at| at != scope.opened) {
                return Err(Failure::rejected(
                    "the selected race group has ended or been replaced",
                ));
            }
            if &scope.limits.race != rule {
                return Err(Failure::rejected(
                    "--cancel-losers-on does not match the group's winning rule",
                ));
            }
            opened = Some(scope.opened);
            submitted.race_join = Some(Box::new(purr_core::scope::Join {
                path: path.to_owned(),
                opened: scope.opened,
                rule: rule.clone(),
            }));
        }
        let script = script.map(<[u8]>::to_vec);
        match ctl.submit(submitted, script, env.to_vec(), (test, strict))? {
            Reply::Refused(e)
                if !test && e.code == ErrorCode::TooManyJobs && attempt < ATTEMPTS =>
            {
                cmd.complain(e.code.text());
                std::thread::sleep(Duration::from_secs(attempt));
            }
            Reply::Refused(e) => {
                return Err(Failure {
                    why: e.reason().to_owned(),
                    limit: e.limit.map(Reason::name),
                    detail: ctl::detail(&e).map(str::to_owned),
                    error: Box::new(agent::Error::refused(&e, Some(spec))),
                    notes: ctl.take_notes(),
                });
            }
            reply => return Ok(reply),
        }
    }
}

/// Reports a failed submission the way the command does.
pub(crate) fn refused(cmd: Cmd, failure: &Failure, test: bool) -> Halt {
    agent::structured::problem(&failure.error);
    for line in &failure.notes {
        say(cmd, line, true);
    }
    if answers_programs(cmd) {
        failure.error.report(None);
        return Halt(exit_error());
    }
    let Failure {
        why, limit, detail, ..
    } = failure;
    if let Some(limit) = limit {
        cmd.complain(limit);
    }
    if test {
        print(&format!("allocation failure: {why}"));
    } else {
        let what = match cmd {
            Cmd::Sbatch | Cmd::AgentRun | Cmd::Batch => "Batch job submission failed",
            Cmd::Srun | Cmd::Run => "Unable to allocate resources",
            Cmd::Salloc => "Job submit/allocate failed",
        };
        cmd.complain(&format!("{what}: {why}"));
    }
    if let Some(detail) = detail {
        cmd.complain(detail);
    }
    Halt(exit_error())
}

/// Fails a submission for a value that the controller would have refused.
pub(crate) fn check_values(cmd: Cmd, set: &Settings) -> Result<(), Halt> {
    match &set.invalid {
        Some((why, detail)) => {
            let mut error = agent::Error::new(ErrorCode::Invalid.name(), *why);
            error.detail = Some(detail.clone());
            let failure = Failure {
                why: (*why).to_owned(),
                limit: None,
                detail: Some(detail.clone()),
                error: Box::new(error),
                notes: Vec::new(),
            };
            Err(refused(cmd, &failure, set.test_only))
        }
        None => Ok(()),
    }
}

/// What `--test-only` prints. No job id is used up, so there is none to name.
pub(crate) fn estimate(cmd: Cmd, reply: &Reply, cluster: Option<&str>) {
    if let Reply::Estimate {
        start,
        partition,
        nodes,
        cpus,
        credits,
        ..
    } = reply
    {
        let at = text::timestamp(*start);
        let on = cluster
            .map(|c| format!(" on cluster {c}"))
            .unwrap_or_default();
        let nodes = text::node_list(nodes);
        cmd.say(&format!(
            "Job 0 to start at {at}{on} a using {cpus} processors on nodes {nodes} in \
             partition {partition}"
        ));
        if let Some(q) = credits {
            cmd.say(&format!(
                "{} credits per second per task, {} credits to reserve for {} task(s)",
                q.price.rate, q.required, q.tasks
            ));
        }
    }
}
