//! The columns `squeue` can show, for jobs and for their steps, and the value of each.

use std::borrow::Cow;
use std::fmt::Write as _;

use purr_core::job::{Job, JobState};
use purr_core::spec::{JobKind, Per};
use purr_core::time::Time;

use super::options::Options;
use crate::facts::{self, Facts, Row, Stream};
use crate::text::{self, TimeStyle};

pub(super) const COLUMNS: &str = "\
a:Account:ACCOUNT -:AssocID:ASSOC_ID A:JobID:JOBID b:tres-per-node:TRES_PER_NODE -:Gres:TRES_PER_NODE \
B:BatchHost:EXEC_HOST c:MinCPUs:MIN_CPUS C:NumCPUs:CPUS d:MinTmpDisk:MIN_TMP_DISK \
D:NumNodes:NODES e:EndTime:END_TIME E:Dependency:DEPENDENCY f:Feature:FEATURES \
F:ArrayJobId:ARRAY_JOB_ID g:GroupName:GROUP G:GroupId:GROUP h:OverSubscribe:OVER_SUBSCRIBE \
-:Shared:OVER_SUBSCRIBE H:Sockets:SOCKETS_PER_NODE i:JobArrayId:JOBID \
I:Cores:CORES_PER_SOCKET j:Name:NAME J:Threads:THREADS_PER_CORE k:Comment:COMMENT \
K:ArrayTaskId:ARRAY_TASK_ID l:TimeLimit:TIME_LIMIT L:TimeLeft:TIME_LEFT \
m:MinMemory:MIN_MEMORY M:TimeUsed:TIME n:ReqNodes:REQ_NODES N:NodeList:NODELIST \
o:Command:COMMAND O:Contiguous:CONTIGUOUS p:Priority:PRIORITY P:Partition:PARTITION \
q:QOS:QOS Q:PriorityLong:PRIORITY r:Reason:REASON R:ReasonList:NODELIST(REASON) \
s:SLUID:SLUID S:StartTime:START_TIME t:StateCompact:ST T:State:STATE u:UserName:USER \
U:UserId:UID v:Reservation:RESERVATION V:SubmitTime:SUBMIT_TIME w:WCKey:WCKEY \
W:Licenses:LICENSES -:LicensesAlloc:LICENSES_ALLOC x:ExcNodes:EXC_NODES X:CoreSpec:CORE_SPEC y:Nice:NICE \
Y:SchedNodes:SCHEDNODES z:SCT:S:C:T Z:WorkDir:WORK_DIR -:MinTime:TIME_MIN -:NumTasks:TASKS \
-:BatchFlag:BATCH_FLAG -:EligibleTime:ELIGIBLE_TIME -:AccrueTime:ACCRUE_TIME -:AccruedSeconds:ACCRUED_SECONDS \
-:LastSchedEval:LAST_SCHED_EVAL -:PendingTime:PENDING_TIME -:StdIn:STDIN -:StdOut:STDOUT \
-:StdErr:STDERR -:Requeue:REQUEUE -:RestartCnt:RESTART_COUNT -:exit_code:EXIT_CODE \
-:DerivedEC:DERIVED_EC -:tres-alloc:TRES_ALLOC -:Tres:TRES_ALLOC \
-:tres-per-task:TRES_PER_TASK -:tres-per-job:TRES_PER_JOB -:tres-per-socket:TRES_PER_SOCKET \
-:tres-bind:TRES_BIND -:tres-freq:TRES_FREQ -:cpus-per-task:CPUS_PER_TASK \
-:CPUsPerTask:CPUS_PER_TASK -:Container:CONTAINER -:ContainerId:CONTAINERID \
-:Wait4Switch:WAIT4SWITCH -:Cluster:CLUSTER -:DelayBoot:DELAY_BOOT -:Deadline:DEADLINE \
-:Prefer:PREFER";

pub(super) const STEP_COLUMNS: &str = "\
i:StepId:STEPID j:StepName:NAME P:Partition:PARTITION u:UserName:USER M:TimeUsed:TIME \
N:Nodes:NODELIST l:TimeLimit:TIME_LIMIT S:StartTime:START_TIME A:NumTasks:TASKS \
U:UserId:UID -:JobId:JOB_ID -:NumCPUs:NUM_CPUS -:StepState:STATE -:ArrayJobId:ARRAY_JOB_ID \
-:ArrayTaskId:ARRAY_TASK_ID";

/// What a job column needs besides the row.
#[derive(Clone, Copy)]
pub(super) struct Look<'a> {
    pub(super) facts: Facts<'a>,
    pub(super) style: &'a TimeStyle,
    pub(super) options: &'a Options,
    /// Longest array task list, from `SLURM_BITSTR_LEN`.
    pub(super) set_limit: usize,
}

impl Look<'_> {
    fn stamp(&self, t: Option<Time>) -> Cow<'static, str> {
        t.map_or("N/A".into(), |t| {
            self.style.show(t, self.facts.view.now).into()
        })
    }

    fn memory(&self, mb: u64) -> String {
        if self.options.no_convert {
            format!("{mb}M")
        } else {
            text::mem(mb)
        }
    }
}

fn or_null(value: Option<&str>) -> Cow<'_, str> {
    value.filter(|v| !v.is_empty()).unwrap_or("(null)").into()
}

fn or_na<'a>(value: String) -> Cow<'a, str> {
    if value.is_empty() {
        "N/A".into()
    } else {
        value.into()
    }
}

/// The reasons of a row: one, or those of all the tasks it stands for.
fn reasons(row: &Row<'_>) -> String {
    match &row.folded {
        Some((_, all)) => all.join(","),
        None => facts::reason(row.job).to_owned(),
    }
}

/// The value of a column, and whether it keeps its whole width in a narrow column.
pub(super) fn job_value<'a>(name: &str, row: &Row<'a>, look: &Look<'a>) -> (Cow<'a, str>, bool) {
    let facts = look.facts;
    let job: &'a Job = row.job;
    let spec = &*job.spec;
    let now = facts.view.now;
    let base = job.array.map_or(job.id, |a| a.base);
    let exit = |e| Cow::from(text::exit_pair(e));
    let text: Cow<'a, str> = match name {
        "Account" => or_null(spec.account.as_deref()),
        "AssocID" => facts::association(job).to_string().into(),
        "JobID" => if row.folded.is_some() { base } else { job.id }
            .to_string()
            .into(),
        "JobArrayId" => facts.id_text(row, look.set_limit).into(),
        "ArrayJobId" => base.to_string().into(),
        "ArrayTaskId" => match (&row.folded, job.array) {
            (Some((tasks, _)), _) => {
                text::task_set(tasks, facts.throttle(job), look.set_limit).into()
            }
            (None, Some(a)) => a.task.to_string().into(),
            (None, None) => "N/A".into(),
        },
        "tres-per-node" | "Gres" => or_na(facts::gres_per(job, Per::Node)),
        // An interactive job reports where it was launched from, running or not.
        "BatchHost" if spec.kind.is_interactive() => spec.submit_host.as_str().into(),
        "BatchHost" => facts.batch_host(job).unwrap_or("n/a").into(),
        "MinCPUs" => facts.asked(job).node_cpus.to_string().into(),
        "NumCPUs" => facts.cpus(job).to_string().into(),
        "MinTmpDisk" => {
            let disk = spec.res.node_minimum().tmp_mb;
            if disk == 0 {
                "0".into()
            } else {
                look.memory(disk).into()
            }
        }
        "Contiguous" => u8::from(spec.res.contiguous()).to_string().into(),
        "NumNodes" => facts.nodes(job).to_string().into(),
        "EndTime" => match facts.end(job) {
            None if job.state == JobState::Running && job.limit.is_unlimited() => "NONE".into(),
            end => look.stamp(end),
        },
        "Dependency" => {
            let unmet = facts.dependency(job);
            if unmet.is_empty() {
                "(null)".into()
            } else {
                unmet.into()
            }
        }
        "Feature" => or_null(
            spec.res
                .constraint
                .as_ref()
                .map(ToString::to_string)
                .as_deref(),
        )
        .into_owned()
        .into(),
        "GroupName" => facts.people.group(spec.cred.gid).to_string().into(),
        "GroupId" => spec.cred.gid.to_string().into(),
        "OverSubscribe" | "Shared" => if spec.res.exclusive { "NO" } else { "OK" }.into(),
        "Sockets" => facts::dimension(spec.res.node_minimum().sockets).into(),
        "Cores" => facts::dimension(spec.res.node_minimum().cores).into(),
        "Threads" => facts::dimension(spec.res.node_minimum().threads).into(),
        "Name" => spec.name.as_str().into(),
        "Comment" => or_null(spec.comment.as_deref()),
        "TimeLimit" => {
            return (
                text::short_limit(job.limit).into(),
                !job.limit.is_unlimited(),
            );
        }
        "TimeLeft" if job.limit.is_unlimited() => "UNLIMITED".into(),
        "TimeLeft" => {
            let left = job.limit.secs() - job.elapsed(now).secs();
            if left < 0 {
                "INVALID".into()
            } else {
                return (text::short_duration(left).into(), true);
            }
        }
        "MinMemory" => look.memory(facts.min_memory(job).1).into(),
        "TimeUsed" => return (text::short_duration(job.elapsed(now).secs()).into(), true),
        "ReqNodes" => return (text::node_list(&spec.res.nodelist).into(), true),
        "ExcNodes" => return (text::node_list(&spec.res.exclude).into(), true),
        "NodeList" => return (facts.node_list(job).into(), true),
        "Command" => or_null(facts::command(job).as_deref()).into_owned().into(),
        "Priority" => {
            let share = f64::from(facts::priority(job)) / f64::from(u32::MAX);
            format!("{share:.14}").into()
        }
        "PriorityLong" => facts::priority(job).to_string().into(),
        "Partition" => facts.partitions_cow(job),
        "QOS" => facts::qos(job).into(),
        "Reason" => reasons(row).into(),
        "ReasonList" => {
            let waits = matches!(
                job.state,
                JobState::Pending
                    | JobState::Timeout
                    | JobState::OutOfMemory
                    | JobState::Deadline
                    | JobState::Failed
            );
            if waits && job.ending.is_none() {
                format!("({})", reasons(row)).into()
            } else {
                return (facts.node_list(job).into(), true);
            }
        }
        "Reservation" => or_null(spec.res.reservation.as_deref()),
        "Licenses" => or_null(spec.res.licenses()),
        "LicensesAlloc" => or_null(facts::licenses_held(job).as_deref())
            .into_owned()
            .into(),
        "Prefer" => or_null(spec.res.prefer().map(ToString::to_string).as_deref())
            .into_owned()
            .into(),
        "SLUID" | "WCKey" | "Container" | "ContainerId" => "(null)".into(),
        "SchedNodes" => return (facts.planned_node(job).unwrap_or("(null)").into(), true),
        "StartTime" => look.stamp(facts.start(job)),
        "StateCompact" => facts::state(job).1.into(),
        "State" => facts::state(job).0.into(),
        "UserName" => facts.user(spec.cred.uid).to_string().into(),
        "UserId" => spec.cred.uid.to_string().into(),
        "SubmitTime" => look.stamp(Some(job.submit)),
        "Nice" => spec.nice.to_string().into(),
        "SCT" => facts::topology(job).into(),
        "WorkDir" => spec.cwd.as_str().into(),
        "MinTime" => {
            text::short_duration(spec.res.time_min().map_or(0, purr_core::time::Span::secs)).into()
        }
        "DelayBoot" => "0:00".into(),
        "Wait4Switch" => {
            let wait = facts.switches(job).map_or(0, |(_, wait)| wait.secs());
            text::short_duration(wait).into()
        }
        "NumTasks" => facts.tasks(job).to_string().into(),
        "BatchFlag" => u8::from(spec.kind == JobKind::Batch).to_string().into(),
        "EligibleTime" => look.stamp(facts.eligible(job)),
        "AccrueTime" => look.stamp(job.accrue_time()),
        "AccruedSeconds" => job.accrued(now).secs().to_string().into(),
        "Deadline" => look.stamp(spec.deadline),
        "CoreSpec" => spec
            .res
            .specialization()
            .map_or_else(|| "N/A".into(), |r| r.count().to_string().into()),
        "tres-per-socket" | "tres-bind" | "tres-freq" => "N/A".into(),
        "LastSchedEval" => look.stamp(job.start.or(Some(job.submit))),
        "PendingTime" => {
            let waited = job.start.unwrap_or(now) - job.submit;
            waited.secs().max(0).to_string().into()
        }
        "StdIn" | "StdOut" | "StdErr" => {
            let stream = match name {
                "StdIn" => Stream::In,
                "StdOut" => Stream::Out,
                _ => Stream::Err,
            };
            let pattern = facts::stream_pattern(job, stream);
            if pattern.is_empty() {
                "(null)".into()
            } else if look.options.expand {
                facts.expand(job, &pattern).into()
            } else {
                pattern.into()
            }
        }
        "Requeue" => {
            let by_default = facts.config.is_none_or(|c| c.params.requeue);
            u8::from(spec.requeue.unwrap_or(by_default))
                .to_string()
                .into()
        }
        "RestartCnt" => job.attempt.to_string().into(),
        "exit_code" => exit(job.exit),
        "DerivedEC" => exit(facts::derived_exit(job)),
        "tres-alloc" | "Tres" => {
            let tres = match &job.alloc {
                Some(alloc) => facts.held(alloc),
                None => facts.requested(job),
            };
            or_na(tres.listing(true, true))
        }
        "tres-per-task" => or_na(facts::tres_per_task(job)),
        "tres-per-job" => or_na(facts::gres_per(job, Per::Job)),
        "cpus-per-task" | "CPUsPerTask" => facts.asked(job).cpus_per_task.to_string().into(),
        "Cluster" => facts.view.names.cluster.as_str().into(),
        _ => "".into(),
    };
    (text, false)
}

/// Writes `name` directly into `buffer`, avoiding per-cell `String` allocations on hot columns.
pub(super) fn write_job_value(
    name: &str,
    row: &Row<'_>,
    look: &Look<'_>,
    buffer: &mut String,
) -> bool {
    let facts = look.facts;
    let job = row.job;
    let spec = &*job.spec;
    let now = facts.view.now;
    match name {
        "JobArrayId" if row.folded.is_none() => {
            let ok = match job.array {
                Some(a) => write!(buffer, "{}_{}", a.base.0, a.task),
                None => write!(buffer, "{}", job.id.0),
            };
            debug_assert!(ok.is_ok());
            false
        }
        "JobID" => {
            let id = if row.folded.is_some() {
                job.array.map_or(job.id, |a| a.base)
            } else {
                job.id
            };
            let ok = write!(buffer, "{}", id.0);
            debug_assert!(ok.is_ok());
            false
        }
        "Partition" => {
            match facts.partitions_cow(job) {
                Cow::Borrowed(s) => buffer.push_str(s),
                Cow::Owned(s) => buffer.push_str(&s),
            }
            false
        }
        "Name" => {
            buffer.push_str(&spec.name);
            false
        }
        "UserName" => {
            facts
                .people
                .with_user_in(facts.view, spec.cred.uid, |u| buffer.push_str(u));
            false
        }
        "UserId" => {
            let ok = write!(buffer, "{}", spec.cred.uid);
            debug_assert!(ok.is_ok());
            false
        }
        "StateCompact" => {
            buffer.push_str(facts::state(job).1);
            false
        }
        "State" => {
            buffer.push_str(facts::state(job).0);
            false
        }
        "TimeUsed" => {
            text::write_short_duration(buffer, job.elapsed(now).secs());
            true
        }
        "NumNodes" => {
            let ok = write!(buffer, "{}", facts.nodes(job));
            debug_assert!(ok.is_ok());
            false
        }
        "NumCPUs" => {
            let ok = write!(buffer, "{}", facts.cpus(job));
            debug_assert!(ok.is_ok());
            false
        }
        "MinCPUs" => {
            let ok = write!(buffer, "{}", facts.asked(job).node_cpus);
            debug_assert!(ok.is_ok());
            false
        }
        "PriorityLong" => {
            let ok = write!(buffer, "{}", facts::priority(job));
            debug_assert!(ok.is_ok());
            false
        }
        "Reason" if row.folded.is_none() => {
            buffer.push_str(facts::reason(job));
            false
        }
        "ReasonList" => {
            let waits = matches!(
                job.state,
                JobState::Pending
                    | JobState::Timeout
                    | JobState::OutOfMemory
                    | JobState::Deadline
                    | JobState::Failed
            );
            if waits && job.ending.is_none() {
                buffer.push('(');
                match &row.folded {
                    None => buffer.push_str(facts::reason(job)),
                    Some((_, all)) => {
                        for (i, why) in all.iter().enumerate() {
                            if i > 0 {
                                buffer.push(',');
                            }
                            buffer.push_str(why);
                        }
                    }
                }
                buffer.push(')');
                false
            } else {
                buffer.push_str(&facts.node_list(job));
                true
            }
        }
        _ => {
            let (text, keep) = job_value(name, row, look);
            buffer.push_str(&text);
            keep
        }
    }
}
