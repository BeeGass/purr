//! What a plugin of the controller is told of a job, and what it may change of it. The names
//! are those of the options of `sbatch` where there is one.

use std::fmt::Write as _;

use purr_conf::grammar;
use purr_core::hostlist;
use purr_core::job::{Job, JobState};
use purr_core::msg::JobChange;
use purr_core::plugin::{PluginOption, option_variable};
use purr_core::spec::{ArraySpec, DepTerm, Dependency, GresReq, JobKind, JobSpec, MemReq, Per};
use purr_core::state::State;
use purr_core::time::{Span, Time};
use purr_plugin::Value;

#[cfg(test)]
mod tests;

/// A job that is being submitted, as the plugins see and change it.
#[derive(Clone, Debug)]
pub(crate) struct Submission {
    pub(crate) spec: Box<JobSpec>,
    pub(crate) script: Option<Vec<u8>>,
    pub(crate) env: Vec<u8>,
}

/// The variables of an environment block, in order.
fn variables(env: &[u8]) -> impl Iterator<Item = (&[u8], &[u8])> {
    env.split(|&b| b == 0).filter_map(|entry| {
        let at = entry.iter().position(|&b| b == b'=')?;
        (at > 0).then(|| (&entry[..at], &entry[at + 1..]))
    })
}

/// An environment as `NAME=value` strings.
pub(crate) fn environment(env: &[u8]) -> Value {
    let entries = variables(env).map(|(name, value)| {
        let mut entry = String::from_utf8_lossy(name).into_owned();
        entry.push('=');
        entry.push_str(&String::from_utf8_lossy(value));
        Value::Str(entry)
    });
    Value::Arr(entries.collect())
}

/// Sets and removes variables of an environment block. What is set comes last.
pub(crate) fn change_environment(env: &mut Vec<u8>, changes: &[(String, Option<String>)]) {
    if changes.is_empty() {
        return;
    }
    let changed = |name: &[u8]| changes.iter().any(|c| c.0.as_bytes() == name);
    let mut out = Vec::with_capacity(env.len());
    for (name, value) in variables(env).filter(|(name, _)| !changed(name)) {
        out.extend_from_slice(name);
        out.push(b'=');
        out.extend_from_slice(value);
        out.push(0);
    }
    for (name, value) in changes {
        if let Some(value) = value {
            out.extend_from_slice(name.as_bytes());
            out.push(b'=');
            out.extend_from_slice(value.as_bytes());
            out.push(0);
        }
    }
    *env = out;
}

/// The values that the options of plugins were given.
pub(crate) fn options(env: &[u8], declared: &[PluginOption]) -> Value {
    let given = declared.iter().filter_map(|option| {
        let variable = option_variable(&option.name);
        let (_, value) = variables(env).find(|(name, _)| *name == variable.as_bytes())?;
        let value = match option.value {
            Some(_) => Value::Str(String::from_utf8_lossy(value).into_owned()),
            None => Value::Bool(true),
        };
        Some((option.name.clone(), value))
    });
    Value::Obj(given.collect())
}

fn time_limit(limit: Option<Span>) -> Value {
    match limit {
        None => Value::Null,
        Some(limit) if limit.is_unlimited() => "unlimited".into(),
        Some(limit) => Value::Int(limit.secs()),
    }
}

fn count(n: u32) -> Value {
    (n > 0).then_some(n).into()
}

fn gres(list: &[GresReq]) -> Value {
    let one = |g: &GresReq| {
        let per = match g.per {
            Per::Node => "node",
            Per::Task => "task",
            Per::Job => "job",
        };
        Value::object([
            ("name", Value::from(&g.kind)),
            ("type", g.model.as_ref().into()),
            ("count", g.count.into()),
            ("per", per.into()),
        ])
    };
    Value::Arr(list.iter().map(one).collect())
}

/// `--dependency` as it was written.
pub(crate) fn dependency_text(dependency: &Dependency) -> String {
    let term = |t: &DepTerm| match t {
        DepTerm::After(job, delay) if delay.secs() > 0 => {
            format!("after:{job}+{}", delay.secs() / 60)
        }
        DepTerm::After(job, _) => format!("after:{job}"),
        DepTerm::AfterAny(job) => format!("afterany:{job}"),
        DepTerm::AfterOk(job) => format!("afterok:{job}"),
        DepTerm::AfterNotOk(job) => format!("afternotok:{job}"),
        DepTerm::AfterCorr(job) => format!("aftercorr:{job}"),
        DepTerm::AfterIf(job, conditions) => {
            format!("afterif:{job}:{}", purr_core::outcome::written(conditions))
        }
        DepTerm::Singleton => "singleton".to_owned(),
    };
    let terms: Vec<String> = dependency.terms.iter().map(term).collect();
    terms.join(if dependency.all { "," } else { "?" })
}

/// `--array` as it was written.
pub(crate) fn array_text(array: &ArraySpec) -> String {
    let mut text = String::new();
    for (i, r) in array.ranges.iter().enumerate() {
        if i > 0 {
            text.push(',');
        }
        let _ = write!(text, "{}", r.first);
        if r.last > r.first {
            let _ = write!(text, "-{}", r.last);
        }
        if r.step > 1 {
            let _ = write!(text, ":{}", r.step);
        }
    }
    if let Some(max) = array.max_running {
        let _ = write!(text, "%{max}");
    }
    text
}

fn switches(wanted: Option<(u32, Option<Span>)>) -> Value {
    match wanted {
        Some((n, Some(wait))) => format!("{n}@{}s", wait.secs()).into(),
        Some((n, None)) => n.to_string().into(),
        None => Value::Null,
    }
}

/// The `job` member of a question about a submission.
pub(crate) fn describe(spec: &JobSpec, env: &[u8], declared: &[PluginOption]) -> Value {
    let res = &spec.res;
    let kind = match spec.kind {
        JobKind::Batch => "batch",
        JobKind::Run => "run",
        JobKind::Alloc => "alloc",
    };
    let mem = |per: fn(u64) -> MemReq| match res.mem {
        Some(m) if std::mem::discriminant(&m) == std::mem::discriminant(&per(0)) => match m {
            MemReq::PerNode(mb) | MemReq::PerCpu(mb) | MemReq::PerGpu(mb) => mb.into(),
            MemReq::WholeNode => Value::Null,
        },
        _ => Value::Null,
    };
    let per_node = match res.mem {
        Some(MemReq::WholeNode) => Value::Int(0),
        _ => mem(MemReq::PerNode),
    };
    let names =
        |list: &[String]| -> Value { list.iter().map(Value::from).collect::<Vec<_>>().into() };
    let labels = spec
        .labels
        .iter()
        .map(|(n, v)| Value::Str(format!("{n}={v}")));
    Value::object([
        ("kind", Value::from(kind)),
        ("name", (&spec.name).into()),
        ("partition", spec.partitions.join(",").into()),
        ("account", spec.account.as_ref().into()),
        ("qos", spec.qos.as_ref().into()),
        ("comment", spec.comment.as_ref().into()),
        ("time_limit_s", time_limit(spec.limit)),
        ("min_nodes", count(res.min_nodes)),
        ("max_nodes", res.max_nodes.into()),
        ("ntasks", res.ntasks.into()),
        ("ntasks_per_node", res.ntasks_per_node.into()),
        ("cpus_per_task", res.cpus_per_task.into()),
        ("mem_mib", per_node),
        ("mem_per_cpu_mib", mem(MemReq::PerCpu)),
        ("mem_per_gpu_mib", mem(MemReq::PerGpu)),
        ("gres", gres(&res.gres)),
        ("licenses", res.licenses().map(str::to_owned).into()),
        ("switches", switches(res.switches())),
        ("exclusive", res.exclusive.into()),
        (
            "constraint",
            res.constraint.as_ref().map(ToString::to_string).into(),
        ),
        ("nodelist", names(&res.nodelist)),
        ("exclude", names(&res.exclude)),
        ("reservation", res.reservation.as_ref().into()),
        (
            "dependency",
            spec.dependency.as_ref().map(dependency_text).into(),
        ),
        ("array", spec.array.as_ref().map(array_text).into()),
        ("begin", spec.begin.map(Time::secs).into()),
        ("deadline", spec.deadline.map(Time::secs).into()),
        ("hold", spec.hold.into()),
        ("nice", spec.nice.into()),
        ("requeue", spec.requeue.into()),
        ("cwd", (&spec.cwd).into()),
        ("argv", names(&spec.argv)),
        ("script_path", (&spec.script_path).into()),
        ("stdin", spec.stdio.stdin.as_ref().into()),
        ("stdout", spec.stdio.stdout.as_ref().into()),
        ("stderr", spec.stdio.stderr.as_ref().into()),
        ("submit_line", (&spec.submit_line).into()),
        ("submit_host", (&spec.submit_host).into()),
        ("scope", spec.scope.as_ref().into()),
        ("key", spec.key.as_ref().into()),
        ("labels", Value::Arr(labels.collect())),
        ("options", options(env, declared)),
    ])
}

// --- changes ------------------------------------------------------------------------------

/// A value of `set` with its name, for complaints.
#[derive(Clone, Copy)]
struct Given<'a> {
    name: &'a str,
    value: &'a Value,
}

impl Given<'_> {
    fn wrong(&self, expected: &str) -> String {
        format!("{} is not {expected}: {}", self.name, self.value)
    }

    fn flag(&self) -> Result<bool, String> {
        self.value
            .as_bool()
            .ok_or_else(|| self.wrong("true or false"))
    }

    /// A string, none for `null` and, unless `empty` counts, for `""`.
    fn optional(&self) -> Result<Option<String>, String> {
        match self.value {
            Value::Null => Ok(None),
            Value::Str(s) => Ok(Some(s.clone()).filter(|s| !s.is_empty())),
            _ => Err(self.wrong("a string")),
        }
    }

    fn string(&self) -> Result<String, String> {
        let value = self.value.as_str().map(str::to_owned);
        value.ok_or_else(|| self.wrong("a string"))
    }

    fn number<T: TryFrom<i64>>(&self, expected: &str) -> Result<Option<T>, String> {
        match self.value {
            Value::Null => Ok(None),
            Value::Int(n) => T::try_from(*n).map(Some).map_err(|_| self.wrong(expected)),
            _ => Err(self.wrong(expected)),
        }
    }

    /// A count of at least one.
    fn count(&self) -> Result<Option<u32>, String> {
        let n: Option<u32> = self.number("a count of one or more")?;
        match n {
            Some(0) => Err(self.wrong("a count of one or more")),
            n => Ok(n),
        }
    }

    fn instant(&self) -> Result<Option<Time>, String> {
        self.number::<i64>("a time in seconds")?
            .map(|s| {
                s.checked_mul(1000)
                    .map(Time)
                    .filter(|t| t.0 >= 0 && !t.is_far())
                    .ok_or_else(|| self.wrong("a finite Unix time"))
            })
            .transpose()
    }

    fn limit(&self) -> Result<Option<Span>, String> {
        if self.value.as_str() == Some("unlimited") {
            return Ok(Some(Span::UNLIMITED));
        }
        let secs: Option<u32> = self.number("a number of seconds or \"unlimited\"")?;
        Ok(secs.map(|s| Span::from_secs(s.into())))
    }

    /// Host names, as a list or as one expression such as `n[1-4]`.
    fn hosts(&self) -> Result<Vec<String>, String> {
        let wrong = || self.wrong("a list of node names");
        let listed: Vec<String> = match self.value {
            Value::Null => Vec::new(),
            Value::Str(s) => vec![s.clone()],
            Value::Arr(items) => items
                .iter()
                .map(|v| v.as_str().map(str::to_owned).ok_or_else(wrong))
                .collect::<Result<_, _>>()?,
            _ => return Err(wrong()),
        };
        let listed: Vec<&str> = listed
            .iter()
            .map(String::as_str)
            .filter(|s| !s.is_empty())
            .collect();
        if listed.is_empty() {
            return Ok(Vec::new());
        }
        hostlist::expand(&listed.join(",")).ok_or_else(wrong)
    }

    fn gres(&self) -> Result<Vec<GresReq>, String> {
        let wrong = || self.wrong("a list of {\"name\", \"type\", \"count\", \"per\"}");
        let items = match self.value {
            Value::Null => &[][..],
            value => value.as_array().ok_or_else(wrong)?,
        };
        let one = |item: &Value| {
            let members = item.as_object().ok_or_else(wrong)?;
            let mut gres = GresReq {
                kind: String::new(),
                model: None,
                count: 1,
                per: Per::Node,
            };
            for (name, value) in members {
                let field = Given { name, value };
                match name.as_str() {
                    "name" => gres.kind = field.string()?,
                    "type" => gres.model = field.optional()?,
                    "count" => gres.count = field.number("a count")?.ok_or_else(wrong)?,
                    "per" => {
                        gres.per = match value.as_str() {
                            Some("node") => Per::Node,
                            Some("task") => Per::Task,
                            Some("job") => Per::Job,
                            _ => return Err(field.wrong("\"node\", \"task\" or \"job\"")),
                        }
                    }
                    _ => return Err(format!("{name} is not part of a resource")),
                }
            }
            (!gres.kind.is_empty()).then_some(gres).ok_or_else(wrong)
        };
        items.iter().map(one).collect()
    }

    /// A value of the grammar of an option.
    fn read<T>(
        &self,
        parse: impl Fn(&str) -> Result<T, grammar::Bad>,
    ) -> Result<Option<T>, String> {
        let text = self.optional()?;
        let read = text.map(|t| parse(&t).map_err(|e| format!("{}: {e}", self.name)));
        read.transpose()
    }
}

/// Applies `set` of an answer to a submission.
pub(crate) fn change(job: &mut Submission, set: &[(String, Value)]) -> Result<(), String> {
    let mut memory: Option<&str> = None;
    for (name, value) in set {
        let given = Given { name, value };
        let spec = &mut *job.spec;
        match name.as_str() {
            "name" => spec.name = given.string()?,
            "partition" => {
                let names = given.optional()?.unwrap_or_default();
                let names = names.split(',').filter(|p| !p.is_empty());
                spec.partitions = names.map(str::to_owned).collect();
            }
            "account" => spec.account = given.optional()?,
            "qos" => spec.qos = given.optional()?,
            "comment" => spec.comment = given.optional()?,
            "time_limit_s" => spec.limit = given.limit()?,
            "min_nodes" => spec.res.min_nodes = given.count()?.unwrap_or(0),
            "max_nodes" => spec.res.max_nodes = given.count()?,
            "ntasks" => spec.res.ntasks = given.count()?,
            "ntasks_per_node" => spec.res.ntasks_per_node = given.count()?,
            "cpus_per_task" => spec.res.cpus_per_task = given.count()?,
            "mem_mib" | "mem_per_cpu_mib" | "mem_per_gpu_mib" => {
                let mb: Option<u64> = given.number("a number of MiB")?;
                let kind = match (name.as_str(), mb) {
                    (_, None) => None,
                    ("mem_mib", Some(0)) => Some(MemReq::WholeNode),
                    ("mem_mib", Some(mb)) => Some(MemReq::PerNode(mb)),
                    ("mem_per_cpu_mib", Some(mb)) => Some(MemReq::PerCpu(mb)),
                    (_, Some(mb)) => Some(MemReq::PerGpu(mb)),
                };
                match (kind, memory) {
                    (Some(_), Some(other)) => {
                        return Err(format!("{other} and {name} cannot both be set"));
                    }
                    (Some(kind), None) => {
                        spec.res.mem = Some(kind);
                        memory = Some(name);
                    }
                    // Unsetting a kind that the job does not have changes nothing.
                    (None, None) => {
                        let has = match spec.res.mem {
                            Some(MemReq::PerCpu(_)) => "mem_per_cpu_mib",
                            Some(MemReq::PerGpu(_)) => "mem_per_gpu_mib",
                            _ => "mem_mib",
                        };
                        if has == name {
                            spec.res.mem = None;
                        }
                    }
                    (None, Some(_)) => {}
                }
            }
            "gres" => spec.res.gres = given.gres()?,
            "licenses" => {
                let licenses = given.optional()?;
                if licenses
                    .as_deref()
                    .is_some_and(|s| purr_core::license::parse(s).is_none())
                {
                    return Err(given.wrong("a licence request"));
                }
                spec.res.set_extras(|e| e.licenses = licenses);
            }
            "switches" => {
                let wanted = given
                    .optional()?
                    .map(|text| {
                        let (n, delay) = text
                            .split_once('@')
                            .map_or((text.as_str(), None), |(n, delay)| (n, Some(delay)));
                        let n = n
                            .parse::<u32>()
                            .ok()
                            .filter(|&v| v > 0)
                            .ok_or_else(|| given.wrong("a positive switch count"))?;
                        let wait = delay
                            .map(grammar::duration)
                            .transpose()
                            .map_err(|_| given.wrong("a switch count and duration"))?;
                        Ok::<_, String>((n, wait))
                    })
                    .transpose()?;
                spec.res.set_extras(|e| e.switches = wanted);
            }
            "exclusive" => spec.res.exclusive = given.flag()?,
            "constraint" => spec.res.constraint = given.read(grammar::constraint)?,
            "nodelist" => spec.res.nodelist = given.hosts()?,
            "exclude" => spec.res.exclude = given.hosts()?,
            "reservation" => spec.res.reservation = given.optional()?,
            "dependency" => spec.dependency = given.read(grammar::dependency)?.flatten(),
            "array" => spec.array = given.read(grammar::array)?,
            "begin" => spec.begin = given.instant()?,
            "deadline" => spec.deadline = given.instant()?,
            "hold" => spec.hold = given.flag()?,
            "nice" => spec.nice = given.number("a nice value")?.unwrap_or(0),
            "requeue" => {
                spec.requeue = match value {
                    Value::Null => None,
                    _ => Some(given.flag()?),
                }
            }
            "cwd" => {
                let cwd = given.string()?;
                if !cwd.starts_with('/') {
                    return Err(given.wrong("an absolute path"));
                }
                spec.cwd = cwd;
            }
            "stdin" => spec.stdio.stdin = given.optional()?,
            "stdout" => spec.stdio.stdout = given.optional()?,
            "stderr" => spec.stdio.stderr = given.optional()?,
            "script" => {
                if spec.kind != JobKind::Batch {
                    return Err("only a batch job has a script".to_owned());
                }
                job.script = Some(given.string()?.into_bytes());
            }
            "kind" | "argv" | "script_path" | "submit_line" | "submit_host" | "scope" | "key"
            | "labels" | "options" => return Err(format!("{name} cannot be changed")),
            _ => return Err(format!("there is no {name:?} to set")),
        }
    }
    Ok(())
}

/// The `changes` of a question about `scontrol update`: cleared values are `""`.
pub(crate) fn changes(list: &[JobChange]) -> Value {
    let one = |change: &JobChange| -> (&str, Value) {
        let text = |t: Option<String>| Value::Str(t.unwrap_or_default());
        match change {
            JobChange::Limit(limit) => ("time_limit_s", time_limit(Some(*limit))),
            JobChange::Priority(p) => ("priority", (*p).into()),
            JobChange::Nice(n) => ("nice", (*n).into()),
            JobChange::Name(name) => ("name", name.into()),
            JobChange::Account { name, .. } => ("account", name.into()),
            JobChange::Qos(qos) => ("qos", qos.into()),
            JobChange::Comment(c) => ("comment", text(c.clone())),
            JobChange::Begin(at) => ("begin", at.secs().into()),
            JobChange::Deadline(at) => ("deadline", at.map(Time::secs).into()),
            JobChange::Specialization(request) => (field(change), request.count().into()),
            JobChange::Dependency(d) => ("dependency", text(d.as_ref().map(dependency_text))),
            JobChange::Partitions(names) => ("partition", names.join(",").into()),
            JobChange::Requeue(r) => ("requeue", (*r).into()),
            JobChange::Throttle(n) => ("array_throttle", (*n).into()),
            JobChange::Reservation(r) => ("reservation", text(r.clone())),
            JobChange::Licenses(l) => ("licenses", text(l.clone())),
            JobChange::Switches(s) => ("switches", switches(*s)),
            JobChange::Outcome(entries) => (
                "outcome",
                Value::object(entries.iter().map(|(k, v)| (k, v.into()))),
            ),
            JobChange::NumNodes { min, max } => {
                let s = if *min == u32::MAX {
                    "ALL".to_owned()
                } else if let Some(m) = max {
                    format!("{min}-{m}")
                } else {
                    min.to_string()
                };
                ("num_nodes", s.into())
            }
        }
    };
    Value::object(list.iter().map(one))
}

/// The field a change is about.
fn field(change: &JobChange) -> &'static str {
    match change {
        JobChange::Limit(_) => "time_limit_s",
        JobChange::Priority(_) => "priority",
        JobChange::Nice(_) => "nice",
        JobChange::Name(_) => "name",
        JobChange::Account { .. } => "account",
        JobChange::Qos(_) => "qos",
        JobChange::Comment(_) => "comment",
        JobChange::Begin(_) => "begin",
        JobChange::Deadline(_) => "deadline",
        JobChange::Specialization(purr_core::specialization::Request::Cores(_)) => "core_spec",
        JobChange::Specialization(purr_core::specialization::Request::Threads(_)) => "thread_spec",
        JobChange::Dependency(_) => "dependency",
        JobChange::Partitions(_) => "partition",
        JobChange::Requeue(_) => "requeue",
        JobChange::Throttle(_) => "array_throttle",
        JobChange::Reservation(_) => "reservation",
        JobChange::Licenses(_) => "licenses",
        JobChange::Switches(_) => "switches",
        JobChange::Outcome(_) => "outcome",
        JobChange::NumNodes { .. } => "num_nodes",
    }
}

/// What `scontrol update` of a job can change, as plugins name it.
const CHANGEABLE: [&str; 14] = [
    "account",
    "qos",
    "time_limit_s",
    "priority",
    "nice",
    "name",
    "comment",
    "begin",
    "deadline",
    "dependency",
    "partition",
    "requeue",
    "array_throttle",
    "reservation",
];

/// Applies `set` of an answer to the changes that are asked for: `null` drops one, anything
/// else replaces it or adds one.
pub(crate) fn rechange(list: &mut Vec<JobChange>, set: &[(String, Value)]) -> Result<(), String> {
    for (name, value) in set {
        let given = Given { name, value };
        if !CHANGEABLE.contains(&name.as_str()) {
            return Err(format!("there is no {name:?} to change"));
        }
        let new = match name.as_str() {
            _ if *value == Value::Null => None,
            "time_limit_s" => given.limit()?.map(JobChange::Limit),
            "priority" => given.number("a priority")?.map(JobChange::Priority),
            "nice" => given.number("a nice value")?.map(JobChange::Nice),
            "name" => Some(JobChange::Name(given.string()?)),
            "account" => Some(JobChange::Account {
                name: given.string()?,
                assoc: 0,
            }),
            "qos" => Some(JobChange::Qos(given.string()?)),
            "comment" => Some(JobChange::Comment(given.optional()?)),
            "begin" => given.instant()?.map(JobChange::Begin),
            "deadline" => Some(JobChange::Deadline(given.instant()?)),
            "dependency" => Some(JobChange::Dependency(
                given.read(grammar::dependency)?.flatten(),
            )),
            "partition" => {
                let names = given.string()?;
                let names = names.split(',').filter(|p| !p.is_empty());
                Some(JobChange::Partitions(names.map(str::to_owned).collect()))
            }
            "requeue" => Some(JobChange::Requeue(given.flag()?)),
            "array_throttle" => given.number("a count")?.map(JobChange::Throttle),
            _ => Some(JobChange::Reservation(given.optional()?)),
        };
        match list.iter().position(|c| field(c) == name) {
            Some(at) => match new {
                Some(new) => list[at] = new,
                None => {
                    list.remove(at);
                }
            },
            None => list.extend(new),
        }
    }
    Ok(())
}

/// The `job` member of a question about `scontrol update`: the job as it is.
pub(crate) fn record(job: &Job, st: &State, user: &str) -> Value {
    let spec = &job.spec;
    let partition = if job.holds_resources() {
        job.parts
            .first()
            .and_then(|p| st.part_names.get(p.idx()))
            .cloned()
    } else {
        None
    };
    let partition = partition.unwrap_or_else(|| spec.partitions.join(","));
    let state = match job.state {
        JobState::Pending => "PENDING",
        JobState::Running => "RUNNING",
        JobState::Suspended => "SUSPENDED",
        _ => "OTHER",
    };
    Value::object([
        ("id", Value::from(job.id.0)),
        ("name", (&spec.name).into()),
        ("state", state.into()),
        ("uid", spec.cred.uid.into()),
        ("user", user.into()),
        ("partition", partition.into()),
        ("account", spec.account.as_ref().into()),
        ("qos", spec.qos.as_ref().into()),
        ("comment", spec.comment.as_ref().into()),
        ("time_limit_s", time_limit(Some(job.limit))),
        ("priority", job.priority.into()),
        ("nice", spec.nice.into()),
        ("reservation", spec.res.reservation.as_ref().into()),
        ("submit", job.submit.secs().into()),
        ("array", job.array.map(|a| a.task).into()),
    ])
}
