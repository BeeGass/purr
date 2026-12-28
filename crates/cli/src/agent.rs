//! Agent mode: what the commands say to programs, and what only programs need. See
//! `docs/design/agent-mode.md`.
//!
//! `PURR_AGENT` makes the commands answer in JSON, one object a line, on standard output.
//! `PURR_SCOPE` says to which group of jobs a process belongs. Without them every command
//! behaves as Slurm's does.

use std::fs::File;
use std::io::{Read, Seek};
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use purr_core::cluster::NodeAdmin;
use purr_core::ids::JobId;
use purr_core::job::{Job, Reason};
use purr_core::msg::{ApiError, ErrorCode, Remedy};
use purr_core::outcome;
use purr_core::reserve::Reservation;
use purr_core::sched::Change;
use purr_core::scope::Cost;
use purr_core::spec::{JobKind, JobSpec, MemReq, Per};
use purr_core::time::{Span, Time};
use purr_core::view::{ClusterView, JobsView, NodeView};

use crate::ctl::{Controller, CtlError};
use crate::facts::{self, Facts, Stream};
use crate::json::Json;
use crate::{nodes, text};

mod commit;
pub(crate) mod content;
mod launching;
mod scopes;
pub mod structured;

pub(crate) use commit::head;
pub(crate) use launching::write;
pub use scopes::run;
pub(crate) use scopes::winning_rule;

/// What every object says it is.
pub(crate) const SCHEMA: &str = "purr/1";

// --- the environment --------------------------------------------------------------------

/// Whether a value of `PURR_AGENT` asks for answers for programs.
pub(crate) fn asks(value: &str) -> bool {
    !value.is_empty() && value != "0"
}

/// Option parsers may use an explicit environment in tests or through plugins.
pub(crate) fn formatted(value: Option<String>) -> bool {
    structured::records() || value.as_deref().is_some_and(asks)
}

/// True if commands answer for programs.
#[must_use]
pub fn on() -> bool {
    configured() || structured::records()
}

/// The environment explicitly enables agent behavior in addition to formatting.
pub(crate) fn configured() -> bool {
    std::env::var_os("PURR_AGENT").is_some_and(|v| asks(&v.to_string_lossy()))
}

/// The scope that this process belongs to.
pub(crate) fn scope() -> Option<String> {
    let scope = std::env::var_os("PURR_SCOPE").filter(|s| !s.is_empty());
    scope.map(|s| s.to_string_lossy().into_owned())
}

/// A scope as it is named on a command line: below the scope of this process.
pub(crate) fn within(name: &str) -> String {
    scope().map_or_else(|| name.to_owned(), |outer| format!("{outer}/{name}"))
}

/// The job that this command runs in. The controller needs to know: being there must not keep
/// alive what that job belongs to.
pub(crate) fn surrounding_job() -> Option<JobId> {
    let id = std::env::var("SLURM_JOB_ID").ok()?;
    id.parse().ok().map(JobId)
}

// --- what went wrong --------------------------------------------------------------------

/// Set once nothing more is to be said about a failure.
static TOLD: AtomicBool = AtomicBool::new(false);

/// What plugins of the site have said, for the next object that is written.
static NOTES: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Takes note of a line that a plugin has for the user.
pub(crate) fn note(line: &str) {
    let mut notes = NOTES.lock().unwrap_or_else(PoisonError::into_inner);
    notes.push(line.to_owned());
}

/// The `notes` member of an object, if plugins have said something.
pub(crate) fn notes(j: &mut Json) {
    let said = std::mem::take(&mut *NOTES.lock().unwrap_or_else(PoisonError::into_inner));
    if !said.is_empty() {
        j.strs("notes", said);
    }
}

/// Set once an option asked for Slurm's answer.
static PLAIN: AtomicBool = AtomicBool::new(false);
static QUOTE_JSON: AtomicBool = AtomicBool::new(false);

pub(crate) fn quote_mode() {
    QUOTE_JSON.store(true, Ordering::Relaxed);
}

/// True if what the command says is for a program: [`on`], and no option of the command line
/// asked for a format of Slurm's.
pub(crate) fn speaks() -> bool {
    (on() || QUOTE_JSON.load(Ordering::Relaxed)) && !PLAIN.load(Ordering::Relaxed)
}

/// The last refusal of the controller, to name its code when a command words it itself.
static HEARD: Mutex<Option<ApiError>> = Mutex::new(None);

/// Takes note of a refusal of the controller.
pub(crate) fn heard(refusal: &ApiError) {
    let mut last = HEARD.lock().unwrap_or_else(PoisonError::into_inner);
    *last = Some(refusal.clone());
}

/// An error as programs are told.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Error {
    pub(crate) code: &'static str,
    pub(crate) message: String,
    pub(crate) detail: Option<String>,
    /// Options with which the same request would be accepted; one without a value is to be
    /// left out.
    options: Vec<(&'static str, Option<String>)>,
    retry_after_s: Option<i64>,
}

impl Error {
    pub(crate) fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            ..Self::default()
        }
    }

    /// A refusal of the controller; `spec` is the job that was refused, if it was one.
    pub(crate) fn refused(why: &ApiError, spec: Option<&JobSpec>) -> Self {
        let mut error = Self::new(why.code.name(), why.reason());
        error.detail = crate::ctl::detail(why).map(str::to_owned);
        for remedy in &why.remedies {
            error.suggest(remedy, spec);
        }
        error
    }

    /// The same error with an explanation.
    pub(crate) fn because(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    /// Adds what would make the request acceptable, as options of `sbatch`.
    fn suggest(&mut self, remedy: &Remedy, spec: Option<&JobSpec>) {
        let change = match remedy {
            Remedy::Later(span) => {
                self.retry_after_s = Some((span.0.max(0) + 999) / 1000);
                return;
            }
            Remedy::Partitions(names) => {
                let names = (!names.is_empty()).then(|| ("--partition", Some(names.join(","))));
                self.options.extend(names);
                return;
            }
            Remedy::Change(change) => *change,
        };
        let (option, value) = match change {
            // Limits are given in whole minutes, and what is left over would be rounded up.
            Change::Limit(limit) if limit.secs() < 60 => return,
            Change::Limit(limit) => {
                let whole = Span::from_mins(limit.secs() / 60);
                ("--time", text::long_limit(whole))
            }
            Change::Memory(MemReq::PerNode(m)) => ("--mem", format!("{m}M")),
            Change::Memory(MemReq::PerCpu(m)) => ("--mem-per-cpu", format!("{m}M")),
            Change::Memory(MemReq::PerGpu(m)) => ("--mem-per-gpu", format!("{m}M")),
            Change::Memory(MemReq::WholeNode) => ("--mem", "0".to_owned()),
            Change::CpusPerTask(n) => ("--cpus-per-task", n.to_string()),
            Change::Tasks(n) => ("--ntasks", n.to_string()),
            Change::Nodes(n) => ("--nodes", n.to_string()),
            Change::Gres(at, n) => {
                let asked = spec.map(|s| &s.res.gres[..]).unwrap_or_default();
                let at = usize::from(at);
                let Some(changed) = asked.get(at) else {
                    return;
                };
                let counted = |model: &Option<String>, count: u64| match model {
                    Some(model) => format!("{model}:{count}"),
                    None => count.to_string(),
                };
                match changed.per {
                    Per::Task => ("--gpus-per-task", counted(&changed.model, n.into())),
                    Per::Job => ("--gpus", counted(&changed.model, n.into())),
                    Per::Node => {
                        let each = asked.iter().enumerate().filter(|g| g.1.per == Per::Node);
                        let each = each.map(|(i, g)| {
                            let count = if i == at {
                                n.into()
                            } else {
                                u64::from(g.count)
                            };
                            format!("{}:{}", g.kind, counted(&g.model, count))
                        });
                        ("--gres", each.collect::<Vec<_>>().join(","))
                    }
                }
            }
            Change::Shared => {
                self.options.push(("--exclusive", None));
                return;
            }
        };
        self.options.push((option, Some(value)));
    }

    /// The `error` member of an object.
    pub(crate) fn member(&self, j: &mut Json) {
        j.obj("error", |j| {
            j.str("code", self.code);
            j.str("message", &self.message);
            if let Some(detail) = &self.detail {
                j.str("detail", detail);
            }
            if !self.options.is_empty() {
                j.obj("try", |j| {
                    for (option, value) in &self.options {
                        match value {
                            Some(value) => j.str(option, value),
                            None => j.raw(option, false),
                        }
                    }
                });
            }
            if let Some(after) = self.retry_after_s {
                j.raw("retry_after_s", after);
            }
        });
    }

    /// Writes the line that says it. `job` is the one it is about.
    pub(crate) fn report(&self, job: Option<&str>) {
        structured::problem(self);
        TOLD.store(true, Ordering::Relaxed);
        crate::emit(&Json::compact(|j| {
            j.str("schema", SCHEMA);
            if let Some(job) = job {
                match job.parse::<u32>() {
                    Ok(id) => j.raw("job", id),
                    Err(_) => j.str("job", job),
                }
            }
            self.member(j);
            notes(j);
        }));
    }

    /// What a command wrote to standard error, as one error.
    fn said(said: &str, heard: Option<&ApiError>) -> Self {
        if let Some(refusal) = heard.filter(|h| said.contains(h.reason())) {
            return Self::refused(refusal, None);
        }
        let mut lines = said.lines().filter_map(|line| {
            let line = line.trim();
            let noise =
                line.is_empty() || line.contains(": warning: ") || line.starts_with("Try \"");
            let after_name = || {
                let (name, rest) = line.split_once(": ")?;
                (!name.contains(' ')).then_some(rest)
            };
            let mut marks = ["error: ", "fatal: "].iter();
            let marked = marks.find_map(|mark| Some(line.split_once(mark)?.1));
            (!noise).then(|| marked.or_else(after_name).unwrap_or(line))
        });
        let message = lines.next().unwrap_or("The command failed").to_owned();
        let detail = lines.collect::<Vec<_>>().join(" ");
        let code = if said.contains("Unable to contact slurm controller") {
            "UNREACHABLE"
        } else if said.contains(ErrorCode::InvalidJobId.text()) {
            ErrorCode::InvalidJobId.name()
        } else {
            ErrorCode::Invalid.name()
        };
        Self {
            detail: (!detail.is_empty()).then_some(detail),
            ..Self::new(code, message)
        }
    }
}

impl From<&CtlError> for Error {
    fn from(why: &CtlError) -> Self {
        match why {
            CtlError::Unreachable(_) => Self::new("UNREACHABLE", why.to_string()),
            CtlError::Version(_) => Self::new("VERSION", why.to_string()),
            CtlError::Refused(refusal) => Self::refused(refusal, None),
            CtlError::Unexpected => Self::new(ErrorCode::Internal.name(), why.to_string()),
        }
    }
}

/// Standard error, held back.
struct Held {
    stderr: OwnedFd,
    kept: File,
}

static HELD: OnceLock<Held> = OnceLock::new();

impl Held {
    fn begin() -> std::io::Result<Self> {
        let stderr = rustix::io::fcntl_dupfd_cloexec(rustix::stdio::stderr(), 3)?;
        let kept = purr_sys::os::scratch_file("stderr")?;
        rustix::stdio::dup2_stderr(&kept)?;
        Ok(Self {
            stderr,
            kept: kept.into(),
        })
    }

    /// Gives standard error back and returns what was written to it since the last time.
    fn end(&self) -> String {
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort stderr restoration with no error sink
        let _ = rustix::stdio::dup2_stderr(&self.stderr);
        let (mut said, mut kept) = (Vec::new(), &self.kept);
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort read of scratch stderr capture file
        let _ = kept.rewind().and_then(|()| kept.read_to_end(&mut said));
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort truncate of scratch stderr capture file
        let _ = rustix::fs::ftruncate(kept, 0);
        String::from_utf8_lossy(&said).into_owned()
    }
}

/// Notes that nothing more is to be said about how the command ends.
pub(crate) fn told() {
    TOLD.store(true, Ordering::Relaxed);
}

/// The options of this command name a format: it prints and complains as Slurm's does.
pub(crate) fn as_slurm() {
    PLAIN.store(true, Ordering::Relaxed);
    if let Some(held) = HELD.get() {
        eprint!("{}", held.end());
        told();
    }
}

/// Runs a command. For a program, every way it can fail ends in one line on standard output
/// that says so, and nothing goes to standard error.
#[must_use]
pub fn answer(command: impl FnOnce() -> i32) -> i32 {
    if !on() || structured::enabled() {
        return command();
    }
    hold(command)
}

/// [`answer`], whatever the environment says.
fn hold(command: impl FnOnce() -> i32) -> i32 {
    // Explicit agent subcommands can enter here without going through answer.
    // The JSON dispatcher already owns both output descriptors.
    if structured::enabled() {
        return command();
    }
    let held = Held::begin().ok().map(|held| HELD.get_or_init(|| held));
    if let Some(held) = held {
        // A panic is still to be seen.
        let say = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |panic| {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort stderr restoration inside panic hook
            let _ = rustix::stdio::dup2_stderr(&held.stderr);
            say(panic);
        }));
    }
    let status = command();
    let told = TOLD.load(Ordering::Relaxed);
    let said = held.map(Held::end).unwrap_or_default();
    if status != 0 && !told {
        let heard = HEARD.lock().unwrap_or_else(PoisonError::into_inner);
        Error::said(&said, heard.as_ref()).report(None);
    }
    status
}

/// The line of a command that did what it was asked and has nothing else to say.
pub(crate) fn ok() {
    crate::emit(&Json::compact(|j| {
        j.raw("ok", true);
        notes(j);
    }));
}

// --- jobs and nodes ---------------------------------------------------------------------

/// A number with as few digits as say it: `3.2`, `0.02`, `7`.
pub(crate) fn number(value: f64) -> String {
    let text = format!("{value:.3}");
    text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// Seconds, from milliseconds.
pub(crate) fn seconds(ms: i64) -> String {
    number(ms as f64 / 1000.0)
}

/// A member that is left out if there is nothing to say.
fn given(j: &mut Json, key: &str, value: &str) {
    if !value.is_empty() {
        j.str(key, value);
    }
}

/// Shares of GPUs can only be counted with the configuration of the nodes, which is asked for
/// if one of the jobs has to do with a share.
pub(crate) fn nodes_for_shares(
    ctl: &mut Controller,
    view: &JobsView,
) -> Result<Option<ClusterView>, CtlError> {
    let names = &view.names.gres;
    let share = |job: &Arc<Job>| {
        let asked = job.spec.res.gres.iter();
        let mut asked = asked.filter(|g| g.kind == "shard" || g.kind == "mps");
        let held = job.alloc.iter().flat_map(|a| &a.nodes);
        let mut held = held.flat_map(|n| &n.devices);
        let is_share = |kind: usize| names.get(kind).is_some_and(|name| name != "gpu");
        asked.next().is_some() || held.any(|d| is_share(usize::from(d.kind.0)))
    };
    let any = view.jobs.iter().any(share);
    any.then(|| ctl.cluster()).transpose()
}

/// The GPUs a job holds, or asks for. A share of one counts as that part of it.
fn gpus(job: &Job, facts: &Facts<'_>, cluster: Option<&ClusterView>) -> f64 {
    let part = |units: u64, of: u32| units as f64 / f64::from(of.max(1));
    let Some(alloc) = &job.alloc else {
        let asked = facts.requested(job).gres;
        let asked = |name| asked.get(name).copied().unwrap_or(0);
        let devices = cluster.iter().flat_map(|c| &c.nodes);
        let mut devices = devices.flat_map(|n| &n.config.devices);
        let divided = devices.find(|d| d.shared_as.as_deref() == Some("shard"));
        let shares = divided.map_or(0.0, |d| part(asked("gres/shard"), d.units));
        return asked("gres/gpu") as f64 + shares;
    };
    let names = &facts.view.names.gres;
    let whole = |kind: usize| names.get(kind).is_some_and(|name| name == "gpu");
    let each = alloc.nodes.iter().flat_map(|held| {
        let node = cluster.and_then(|c| c.nodes.iter().find(|n| n.node == held.node));
        let devices = held.devices.iter().map(move |d| {
            if whole(usize::from(d.kind.0)) {
                return 1.0;
            }
            let device = node.and_then(|n| n.config.devices.get(usize::from(d.device)));
            device.map_or(0.0, |device| part(d.units.into(), device.units))
        });
        // GPUs that are only counted.
        let counts = held.counts.iter().filter(|c| whole(usize::from(c.kind.0)));
        devices.chain(counts.map(|c| f64::from(c.units)))
    });
    each.sum()
}

/// One job, as every command that tells of jobs writes it.
pub(crate) fn job(j: &mut Json, job: &Job, facts: &Facts<'_>, cluster: Option<&ClusterView>) {
    crate::work::fields(j, job);
    let (spec, now) = (&job.spec, facts.view.now);
    j.str("schema", SCHEMA);
    j.raw("job", job.id);
    if let Some(array) = job.array {
        j.raw("array_job", array.base);
        j.raw("task", array.task);
    }
    j.str("name", &spec.name);
    j.str("state", facts::state(job).0);
    let reason = job.reason.name();
    if job.reason != Reason::None {
        j.str("reason", reason);
    }
    // Slurm's sentences begin with the reason.
    let note = job.note.as_deref().unwrap_or_default();
    let more = note.strip_prefix(reason).and_then(|n| n.strip_prefix(", "));
    given(j, "detail", more.unwrap_or(note));
    given(j, "scope", spec.scope.as_deref().unwrap_or_default());
    given(j, "key", spec.key.as_deref().unwrap_or_default());
    let labels = spec.labels.iter();
    let mut labels = labels
        .filter(|l| !l.0.starts_with(outcome::PREFIX))
        .peekable();
    if labels.peek().is_some() {
        j.obj("labels", |j| {
            for (name, value) in labels {
                j.str(name, value);
            }
        });
    }
    let mut found = outcome::of(&spec.labels).peekable();
    if found.peek().is_some() {
        j.obj("outcome", |j| {
            for (name, value) in found {
                j.str(name, value);
            }
        });
    }
    given(j, "partition", &facts.partitions(job));
    given(
        j,
        "reservation",
        spec.res.reservation.as_deref().unwrap_or_default(),
    );
    given(j, "nodes", &facts.node_list(job));
    j.raw("cpus", facts.cpus(job));
    facts::credits(j, job);
    if let Some(profile) = job.spec.res.hardware_profile() {
        j.str("hardware_profile", profile);
    }
    crate::phases::json(j, job, &facts.view.names.cluster);
    for (_, key, n) in facts::declared_capacity(job) {
        j.raw(key, n);
    }
    let mem = facts.requested(job).mem_mb;
    if mem > 0 {
        j.raw("mem_mib", mem);
    }
    let gpus = gpus(job, facts, cluster);
    if gpus > 0.0 {
        j.raw("gpus", number(gpus));
    }
    j.raw("submit", job.submit.secs());
    let began = job.start.or(job.end).unwrap_or(now);
    j.raw("wait_s", seconds((began - job.submit).0.max(0)));
    if job.start.is_some() {
        j.raw("elapsed_s", seconds(job.elapsed(now).0));
    }
    if !job.limit.is_unlimited() {
        j.raw("limit_s", job.limit.secs());
    }
    if job.start.is_some() && job.end.is_some() {
        j.obj("exit", |j| {
            j.raw("code", job.exit.code);
            j.raw("signal", job.exit.signal);
        });
    }
    used(j, job, gpus > 0.0);
    output(j, job, facts);
    if !job.machines.is_empty() {
        j.arr("machines", |j| {
            for machine in &job.machines {
                j.obj("", |j| {
                    given(j, "cpu", &machine.cpu);
                    if !machine.gpus.is_empty() {
                        j.strs("gpus", &machine.gpus);
                    }
                    given(j, "driver", &machine.driver);
                    given(j, "kernel", &machine.kernel);
                });
            }
        });
    }
}

/// What a job took.
fn used(j: &mut Json, job: &Job, gpus: bool) {
    let usage = job.usage;
    if usage.measurements.is_none()
        && [usage.user_us, usage.sys_us, usage.max_rss_kb, usage.gpu_us]
            .iter()
            .all(|u| *u == 0)
    {
        return;
    }
    let seconds = |us: u64| number(us as f64 / 1e6);
    j.obj("used", |j| {
        crate::sacct::measurements::json(j, &usage, &job.steps);
        j.raw("cpu_s", seconds(usage.user_us + usage.sys_us));
        j.raw("mem_mib", usage.max_rss_kb / 1024);
        if gpus {
            j.raw("gpu_s", seconds(usage.gpu_us));
            j.raw("gpu_mem_mib", usage.gpu_mem_mb);
            if usage.gpu_mhz > 0 {
                j.raw("gpu_mhz", usage.gpu_mhz);
            }
            j.raw("gpu_slowed_s", seconds(usage.gpu_slowed_us));
        }
    });
}

/// Where a job writes, and the end of it if the record has it.
fn output(j: &mut Json, job: &Job, facts: &Facts<'_>) {
    let batch = job.spec.kind == JobKind::Batch;
    let file = batch.then(|| facts.expand(job, &facts::stream_pattern(job, Stream::Out)));
    if file.is_none() && job.tail.is_none() {
        return;
    }
    j.obj("output", |j| {
        given(j, "file", file.as_deref().unwrap_or_default());
        if let Some(tail) = &job.tail {
            j.raw("bytes", tail.bytes);
            j.str("tail", &String::from_utf8_lossy(&tail.text));
        }
    });
}

/// One node, with what it has in all and what is free for another job.
pub(crate) fn node(j: &mut Json, node: &NodeView, view: &ClusterView, partitions: &[&str]) {
    let config = &node.config;
    j.str("schema", SCHEMA);
    j.str("node", &config.name);
    j.str("state", &nodes::State::in_view(node, view).list().join("+"));
    if let Some(why) = &node.status.reason {
        given(j, "reason", &why.text);
    }
    if let Some(reservation) = nodes::kept(view, node) {
        j.str("reservation", &reservation.name);
    }
    if !partitions.is_empty() {
        j.strs("partitions", partitions);
    }
    let open = node.status.admin == NodeAdmin::Up && node.responding && node.hardware.is_some();
    let free = |n: u64| if open { n } else { 0 };
    let cpus = config.cpus().saturating_sub(node.alloc_cpus);
    j.raw("cpus", config.cpus());
    j.raw("cpus_free", free(cpus.into()));
    j.raw("mem_mib", config.mem_mb);
    j.raw(
        "mem_free_mib",
        free(config.mem_mb.saturating_sub(node.alloc_mem_mb)),
    );
    let (mut all, mut left) = (0, 0.0);
    for (i, card) in config.devices.iter().enumerate() {
        if card.kind != "gpu" {
            continue;
        }
        let held = node.alloc_devices.get(i).copied().unwrap_or(0);
        let units = card.units.max(1);
        all += 1;
        left += f64::from(units - held.min(units)) / f64::from(units);
    }
    if all > 0 {
        j.raw("gpus", all);
        j.raw("gpus_free", number(if open { left } else { 0.0 }));
    }
}

/// One reservation.
pub(crate) fn reservation(j: &mut Json, reservation: &Reservation, view: &ClusterView) {
    j.str("schema", SCHEMA);
    j.str("reservation", &reservation.name);
    let Some((from, until)) = reservation.period.next(view.now) else {
        return;
    };
    j.str(
        "state",
        if from <= view.now {
            "ACTIVE"
        } else {
            "INACTIVE"
        },
    );
    j.raw("start", from.secs());
    j.raw("end", until.secs());
    if let Some(every) = reservation.period.every {
        j.raw("every_s", every.secs());
    }
    j.str("nodes", &text::node_list(&reservation.nodes));
    if !reservation.licenses.is_empty() {
        let each = reservation.licenses.iter();
        j.strs("licenses", each.map(|(name, n)| format!("{name}:{n}")));
    }
    let users = |uid: &u32| purr_sys::user::by_uid(*uid).map_or(uid.to_string(), |u| u.name);
    let groups = |gid: &u32| purr_sys::user::group_name(*gid).unwrap_or(gid.to_string());
    if !reservation.uids.is_empty() {
        j.strs("users", reservation.uids.iter().map(users));
    }
    if !reservation.gids.is_empty() {
        j.strs("groups", reservation.gids.iter().map(groups));
    }
    if reservation.maintenance {
        j.raw("maintenance", true);
    }
}

/// The estimate of `--test-only`.
pub(crate) fn quote(
    j: &mut Json,
    start: Time,
    partition: &str,
    nodes: &[String],
    cost: Cost,
    left: (Option<Span>, Option<Span>),
    credits: Option<purr_core::credits::Quote>,
) {
    j.str("schema", SCHEMA);
    j.raw("start", start.secs());
    j.raw("wait_s", seconds((start - text::now()).0.max(0)));
    j.str("partition", partition);
    j.str("nodes", &text::node_list(nodes));
    if let Some(q) = credits {
        j.obj("credits", |j| {
            j.raw("rate_per_second", q.price.rate);
            j.raw("percent", q.price.percent);
            j.raw("eligible", q.price.eligible.secs());
            j.raw("per_task", q.price.reserve);
            j.raw("tasks", q.tasks);
            j.raw("reservation", q.required);
            if let Some(n) = q.available {
                j.raw("available", n);
            }
        });
    }
    j.obj("cost", |j| {
        if cost.gpu.0 > 0 {
            j.raw("gpu_s", seconds(cost.gpu.0));
        }
        j.raw("cpu_s", seconds(cost.cpu.0));
    });
    if left.0.is_some() || left.1.is_some() {
        j.obj("left", |j| {
            if let Some(gpu) = left.0 {
                j.raw("gpu_s", seconds(gpu.0));
            }
            if let Some(cpu) = left.1 {
                j.raw("cpu_s", seconds(cpu.0));
            }
        });
    }
}

#[cfg(test)]
mod tests;
