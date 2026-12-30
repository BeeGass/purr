//! The fields `sacct` can print, and what each says about a job or one of its steps.

use std::collections::BTreeMap;

use purr_core::job::{JobState, Step, StepId, Usage};
use purr_core::spec::JobKind;
use purr_core::time::Time;

use super::options::Options;
use crate::facts::{self, Facts, Row, Stream, Tres};
use crate::text::{self, TimeStyle};

/// Every field and its default width, in the order of `--helpformat` and `-o ALL`.
const FIELDS: &str = "Account:10 AdminComment:15 AllocCPUS:10 AllocNodes:10 AllocTRES:10 \
AssocID:7 AveCPU:10 AveCPUFreq:10 AveDiskRead:14 AveDiskWrite:14 AvePages:10 AveRSS:10 \
AveVMSize:10 BlockID:16 Cluster:10 Comment:14 Constraints:19 ConsumedEnergy:14 \
ConsumedEnergyRaw:17 Container:19 CPUTime:10 CPUTimeRAW:10 DBIndex:21 DerivedExitCode:15 \
Elapsed:10 ElapsedRaw:10 Eligible:19 AccrueTime:19 AccruedSeconds:14 End:19 ExitCode:8 Extra:14 FailedNode:8 Flags:19 GID:6 \
Group:9 JobID:12 JobIDRaw:12 JobName:10 Layout:9 Licenses:10 MaxDiskRead:12 \
MaxDiskReadNode:15 MaxDiskReadTask:15 MaxDiskWrite:12 MaxDiskWriteNode:16 \
MaxDiskWriteTask:16 MaxPages:8 MaxPagesNode:12 MaxPagesTask:14 MaxRSS:10 MaxRSSNode:10 \
MaxRSSTask:10 MaxVMSize:10 MaxVMSizeNode:14 MaxVMSizeTask:14 McsLabel:12 MinCPU:10 \
MinCPUNode:10 MinCPUTask:10 NCPUS:10 NNodes:8 NodeList:15 NTasks:8 Partition:10 Planned:10 \
PlannedCPU:10 PlannedCPURAW:13 Priority:10 QOS:10 QOSRAW:6 QOSREQ:10 Reason:22 ReqCPUFreq:10 \
ReqCPUFreqGov:13 ReqCPUFreqMax:13 ReqCPUFreqMin:13 ReqCPUS:8 ReqMem:10 ReqNodes:8 ReqTRES:10 \
Reservation:20 ReservationId:8 ReqReservation:20 Restarts:8 SegmentSize:11 SLUID:14 Start:19 \
State:10 StdErr:20 StdIn:20 StdOut:20 Submit:19 SubmitLine:20 Suspended:10 SystemComment:15 \
SystemCPU:10 Timelimit:10 TimelimitRaw:10 TotalCPU:10 TRESUsageInAve:14 TRESUsageInMax:14 \
TRESUsageInMaxNode:18 TRESUsageInMaxTask:18 TRESUsageInMin:14 TRESUsageInMinNode:18 \
TRESUsageInMinTask:18 TRESUsageInTot:14 TRESUsageOutAve:15 TRESUsageOutMax:15 \
TRESUsageOutMaxNode:19 TRESUsageOutMaxTask:19 TRESUsageOutMin:15 TRESUsageOutMinNode:19 \
TRESUsageOutMinTask:19 TRESUsageOutTot:15 UID:6 User:9 UserCPU:10 WCKey:10 WCKeyID:10 \
WorkDir:20";

/// One field of the output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Field {
    pub(super) name: &'static str,
    pub(super) width: usize,
    pub(super) right: bool,
}

pub(super) fn all_fields() -> impl Iterator<Item = Field> {
    FIELDS
        .split_whitespace()
        .filter_map(|f| {
            let (name, width) = f.split_once(':')?;
            Some(Field {
                name,
                width: width.parse().ok()?,
                right: !matches!(name, "JobID" | "JobIDRaw" | "DBIndex"),
            })
        })
        .chain(super::measurements::fields())
}

/// `name[%[-]width]`: the first field whose name starts so, in any case.
pub(super) fn field(spec: &str) -> Option<Field> {
    let (name, width) = spec
        .split_once('%')
        .map_or((spec, None), |(n, w)| (n, Some(w)));
    let lower = name.to_ascii_lowercase();
    let mut field = all_fields()
        .find(|f| !lower.is_empty() && f.name.to_ascii_lowercase().starts_with(&lower))?;
    if let Some(width) = width {
        let (left, digits) = width
            .strip_prefix('-')
            .map_or((false, width), |w| (true, w));
        field.width = digits.parse().ok()?;
        field.right = !left;
    }
    Some(field)
}

/// One line: the job itself, or one of its steps.
#[derive(Clone, Copy)]
pub(super) struct Line<'a> {
    pub(super) facts: Facts<'a>,
    pub(super) row: &'a Row<'a>,
    pub(super) step: Option<&'a Step>,
    pub(super) options: &'a Options,
    pub(super) style: &'a TimeStyle,
    /// The numbers of the QOS of the job's cluster.
    pub(super) qos_ids: Option<&'a BTreeMap<String, u32>>,
}

impl Line<'_> {
    fn stamp(&self, t: Option<Time>) -> String {
        t.map_or_else(
            || "Unknown".to_owned(),
            |t| self.style.show(t, self.facts.view.now),
        )
    }

    fn memory(&self, value: u64, unit: usize) -> String {
        match self.options.unit {
            Some(to) => text::in_unit(value, unit, to),
            None if self.options.no_convert => text::in_unit(value, unit, unit),
            None => text::scaled(value, unit),
        }
    }

    fn tres(&self, tres: &Tres, billing: bool) -> String {
        tres.sorted(billing, |mb| self.memory(mb, 2))
    }

    /// Start and end of the job or step as shown; `-T` cuts them to the window.
    fn times(&self) -> (Option<Time>, Option<Time>) {
        let job = self.row.job;
        let (start, end) = match self.step {
            Some(s) => (Some(s.start), s.state.is_final().then_some(s.end)),
            None => (job.start.filter(|_| job.alloc.is_some()), job.end),
        };
        if !self.options.truncate {
            return (start, end);
        }
        let (from, to) = (self.options.since, self.options.until);
        (start.map(|t| t.max(from)), end.map(|t| t.min(to)))
    }

    pub(super) fn elapsed(&self) -> i64 {
        let now = self.facts.view.now;
        match self.times() {
            (Some(start), end) if self.step.is_some() || self.options.truncate => {
                (end.unwrap_or(now) - start).secs().max(0)
            }
            _ => self.row.job.elapsed(now).secs(),
        }
    }

    fn cpus(&self) -> u32 {
        match self.step {
            Some(s) => s.cpus,
            None => self.row.job.alloc.as_ref().map_or(0, |a| a.cpus()),
        }
    }

    /// The job cgroup includes child steps. Earlier versions used the sum of
    /// their CPU counters when displaying jobs with recorded steps.
    pub(super) fn usage(&self) -> Usage {
        let job = self.row.job;
        match self.step {
            Some(s) => s.usage,
            None if job.steps.is_empty() || job.usage.measurements.is_some() => job.usage,
            None => job
                .steps
                .iter()
                .fold(Usage::default(), |u, s| u.plus(s.usage)),
        }
    }

    /// How long the job waited, for the job's own line.
    pub(super) fn planned(&self) -> Option<i64> {
        let job = self.row.job;
        let eligible = self.facts.eligible(job).filter(|_| self.step.is_none())?;
        let started = job.start.filter(|_| job.alloc.is_some());
        let until = started.or(job.end).unwrap_or(self.facts.view.now);
        Some((until - eligible).secs().max(0))
    }

    fn state(&self) -> String {
        match (self.step, self.row.job.cancelled_by) {
            (Some(s), _) => s.state.name().to_owned(),
            (None, Some(uid)) if self.row.job.state == JobState::Cancelled => {
                format!("CANCELLED by {uid}")
            }
            (None, _) => self.row.job.state.name().to_owned(),
        }
    }

    pub(super) fn id(&self, raw: bool) -> String {
        let job = self.row.job;
        let base = if raw {
            let folded = job.array.filter(|_| self.row.folded.is_some());
            folded.map_or(job.id, |a| a.base).to_string()
        } else {
            self.facts.id_text(self.row, 0)
        };
        match self.step.map(|s| s.id) {
            None => base,
            Some(StepId::Batch) => format!("{base}.batch"),
            Some(StepId::Num(n)) => format!("{base}.{n}"),
        }
    }

    pub(super) fn flags(&self) -> &'static str {
        let job = self.row.job;
        let started = job.start.filter(|_| job.alloc.is_some());
        match (self.facts.eligible(job), started) {
            (Some(e), Some(s)) if (s - e).secs() < 1 => "SchedSubmit,StartReceived",
            (_, Some(_)) => "SchedMain,StartReceived",
            // Slurm marks every job that reached accounting.
            _ => "StartReceived",
        }
    }

    /// Fields of the job's line alone.
    pub(super) fn job_field(&self, name: &str) -> String {
        let facts = &self.facts;
        let job = self.row.job;
        let spec = &job.spec;
        let waited = |times: i64| self.planned().map(|p| p * times);
        match name {
            "Comment" => spec.comment.clone().unwrap_or_default(),
            "Container" => spec
                .oci
                .as_ref()
                .map(|b| b.path.clone())
                .unwrap_or_default(),
            "Constraints" => {
                let constraint = spec.res.constraint.as_ref().map(ToString::to_string);
                constraint.unwrap_or_default()
            }
            "DerivedExitCode" => text::exit_pair(facts::derived_exit(job)),
            "Flags" => self.flags().to_owned(),
            "GID" => spec.cred.gid.to_string(),
            "Group" => facts.people.group(spec.cred.gid).to_string(),
            "Partition" => facts.partitions(job),
            // A job here names one, so it is both what was asked for and what it ran in.
            "Reservation" | "ReqReservation" => spec.res.reservation.clone().unwrap_or_default(),
            "Licenses" => spec.res.licenses().unwrap_or_default().to_owned(),
            "Planned" => waited(1).map(text::long_duration).unwrap_or_default(),
            "PlannedCPU" => {
                let cpus = facts.asked(job).cpus.into();
                waited(cpus).map(text::long_duration).unwrap_or_default()
            }
            "PlannedCPURAW" => {
                let cpus = facts.asked(job).cpus.into();
                waited(cpus).map(|p| p.to_string()).unwrap_or_default()
            }
            "Priority" => facts::priority(job).to_string(),
            "QOS" => facts::qos(job).to_owned(),
            "QOSRAW" => {
                let name = facts::qos(job);
                let known = self.qos_ids.and_then(|ids| ids.get(name));
                let normal = (name == facts::QOS).then_some(1);
                known
                    .copied()
                    .or(normal)
                    .map_or_else(String::new, |id| id.to_string())
            }
            "Reason" if job.alloc.is_some() => "None".to_owned(),
            "Reason" => job.reason.name().to_owned(),
            "ReqMem" => self.memory(facts.requested(job).mem_mb, 2),
            "ReqTRES" => self.tres(&facts.requested(job), true),
            "Restarts" => job.attempt.to_string(),
            "Timelimit" => text::long_limit(job.limit),
            "TimelimitRaw" if job.limit.is_unlimited() => "UNLIMITED".to_owned(),
            "TimelimitRaw" => (job.limit.secs() / 60).to_string(),
            "UID" => spec.cred.uid.to_string(),
            "User" => facts.user(spec.cred.uid).to_string(),
            "WCKey" => spec.wckey.clone().unwrap_or_default(),
            "WCKeyID" => "0".to_owned(),
            "WorkDir" => spec.cwd.clone(),
            _ => String::new(),
        }
    }

    /// Fields that only steps have, since they are about processes.
    fn step_field(&self, name: &str, step: &Step) -> String {
        let usage = step.usage;
        let tasks = u64::from(step.tasks.max(1));
        let total = usage.user_us + usage.sys_us;
        // Nothing was measured yet of a step that runs.
        let memory = || match usage.max_rss_kb {
            0 if !step.state.is_final() => String::new(),
            kb => self.memory(kb, 1),
        };
        let disk = |bytes: u64| match bytes {
            0 => String::new(),
            n => format!("{:.2}M", n as f64 / 1_048_576.0),
        };
        // Of one task, the smallest and the average are the whole.
        let only = |v: String| if tasks == 1 { v } else { String::new() };
        match name {
            "AveCPU" => text::cpu_time(total / tasks),
            "MinCPU" => only(text::cpu_time(total)),
            "MaxRSS" => memory(),
            "AveRSS" => only(memory()),
            "MaxRSSNode" => only(
                self.facts
                    .batch_host(self.row.job)
                    .unwrap_or_default()
                    .into(),
            ),
            "MaxRSSTask" => only("0".to_owned()),
            "MaxDiskRead" => disk(usage.read_bytes),
            "MaxDiskWrite" => disk(usage.write_bytes),
            "AveDiskRead" => disk(usage.read_bytes / tasks),
            "AveDiskWrite" => disk(usage.write_bytes / tasks),
            "NTasks" => step.tasks.to_string(),
            "TRESUsageInAve" | "TRESUsageInMax" | "TRESUsageInTot" => self.usage_tres(name, step),
            _ => String::new(),
        }
    }

    /// Direct per-step GPU observations where available. Only historical
    /// records used the batch or first step to stand for the whole job.
    pub(super) fn gpu_usage(&self, step: &Step) -> Option<(u64, Option<u64>)> {
        if let Some(measurements) = step.usage.measurements {
            let gpu = measurements.gpu?;
            return Some((step.usage.gpu_mem_mb, gpu.average().map(u64::from)));
        }
        let job = self.row.job;
        let held = self.facts.held(job.alloc.as_ref()?);
        let mut kinds = held.gres.keys();
        let gpus = kinds.any(|k| k.starts_with("gres/gpu") || k == "gres/shard");
        let first = match job.spec.kind {
            JobKind::Batch => StepId::Batch,
            JobKind::Run | JobKind::Alloc => StepId::Num(0),
        };
        let ran = job.elapsed(self.facts.view.now).0.unsigned_abs();
        let busy = (job.usage.gpu_us / 10).checked_div(ran).unwrap_or(0);
        (gpus && step.id == first).then_some((job.usage.gpu_mem_mb, Some(busy)))
    }

    /// `cpu=00:00:05,fs/disk=0.13M,gres/gpumem=1G,gres/gpuutil=25,mem=3M`, as Slurm names
    /// them, of what is measured here.
    fn usage_tres(&self, field: &str, step: &Step) -> String {
        let usage = step.usage;
        if !step.state.is_final() {
            return String::new();
        }
        let tasks = u64::from(step.tasks.max(1));
        let share = if field.ends_with("Ave") { tasks } else { 1 };
        let cpu = (usage.user_us + usage.sys_us) / share / 1_000_000;
        let disk = usage.read_bytes / share;
        let mut items = vec![
            format!("cpu={}", text::long_duration(cpu.cast_signed())),
            format!("fs/disk={:.2}M", disk as f64 / 1_048_576.0),
        ];
        if let Some((peak, busy)) = self.gpu_usage(step) {
            items.push(format!("gres/gpumem={}", self.memory(peak, 2)));
            if let Some(busy) = busy {
                items.push(format!("gres/gpuutil={busy}"));
            }
        }
        // A peak is one task's, so it is no average or total of several.
        if tasks == 1 || field.ends_with("Max") {
            items.push(format!("mem={}", self.memory(usage.max_rss_kb, 1)));
        }
        items.join(",")
    }

    pub(super) fn value(&self, name: &str) -> String {
        let facts = &self.facts;
        let job = self.row.job;
        let spec = &job.spec;
        let (start, end) = self.times();
        let cpu_seconds = || self.elapsed() * i64::from(self.cpus());
        let batch_step = self.step.is_some_and(|s| s.id == StepId::Batch);
        match name {
            "Account" => spec.account.clone().unwrap_or_default(),
            "AllocCPUS" | "NCPUS" => self.cpus().to_string(),
            "AllocNodes" => {
                let nodes = job.alloc.as_ref().map_or(0, |a| a.nodes.len() as u32);
                self.step.map_or(nodes, |s| s.nodes).to_string()
            }
            "NNodes" => self
                .step
                .map_or_else(|| facts.nodes(job), |s| s.nodes)
                .to_string(),
            "AllocTRES" => {
                let Some(held) = job.alloc.as_ref().map(|a| facts.held(a)) else {
                    return String::new();
                };
                match self.step {
                    Some(s) => {
                        let mut part = Tres {
                            cpu: s.cpus.into(),
                            node: s.nodes.into(),
                            ..held
                        };
                        // Licences are the job's, not its steps'.
                        part.gres.retain(|name, _| !name.starts_with("license/"));
                        self.tres(&part, false)
                    }
                    None => self.tres(&held, true),
                }
            }
            "AssocID" => facts::association(job).to_string(),
            "Cluster" => facts.view.names.cluster.clone(),
            "CPUTime" => text::long_duration(cpu_seconds()),
            "CPUTimeRAW" => cpu_seconds().to_string(),
            "Elapsed" => text::long_duration(self.elapsed()),
            "ElapsedRaw" => self.elapsed().to_string(),
            "AccrueTime" => self.stamp(job.accrue_time()),
            "AccruedSeconds" => job.accrued(facts.view.now).secs().to_string(),
            "Eligible" => self.stamp(
                self.step
                    .map_or_else(|| facts.eligible(job), |s| Some(s.start)),
            ),
            "Submit" => self.stamp(Some(self.step.map_or(job.submit, |s| s.start))),
            "Start" if start.is_none() && job.end.is_some() => "None".to_owned(),
            "Start" => self.stamp(start),
            "End" => self.stamp(end),
            "ExitCode" => text::exit_pair(self.step.map_or(job.exit, |s| s.exit)),
            "JobID" => self.id(false),
            "JobIDRaw" => self.id(true),
            "JobName" => self
                .step
                .map_or_else(|| spec.name.clone(), |s| s.name.clone()),
            "NodeList" => Some(facts.node_list(job))
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| "None assigned".to_owned()),
            "ReqCPUFreq" | "ReqCPUFreqGov" | "ReqCPUFreqMax" | "ReqCPUFreqMin" => {
                "Unknown".to_owned()
            }
            "ReqCPUS" => {
                let cpus = self.step.map_or_else(|| facts.asked(job).cpus, |s| s.cpus);
                cpus.to_string()
            }
            "ReqNodes" => {
                let nodes = self
                    .step
                    .map_or_else(|| facts.asked(job).nodes, |s| s.nodes);
                nodes.to_string()
            }
            "State" => self.state(),
            "StdIn" | "StdOut" | "StdErr" if !batch_step => {
                let stream = match name {
                    "StdIn" => Stream::In,
                    "StdOut" => Stream::Out,
                    _ => Stream::Err,
                };
                let pattern = facts::stream_pattern(job, stream);
                if self.options.expand {
                    facts.expand(job, &pattern)
                } else {
                    pattern
                }
            }
            "SubmitLine" if !batch_step => spec.submit_line.clone(),
            "Suspended" => text::long_duration(job.suspended_for.secs()),
            "SystemCPU" => text::cpu_time(self.usage().sys_us),
            "UserCPU" => text::cpu_time(self.usage().user_us),
            "TotalCPU" => text::cpu_time(self.usage().user_us + self.usage().sys_us),
            _ => {
                let usage = self.step.map_or(&job.usage, |s| &s.usage);
                let steps = if self.step.is_some() {
                    &[][..]
                } else {
                    &job.steps
                };
                super::measurements::column(name, usage, steps).unwrap_or_else(|| match self.step {
                    Some(step) => self.step_field(name, step),
                    None => self.job_field(name),
                })
            }
        }
    }
}
