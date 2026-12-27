//! What the options of one command said, and what each option means here.

use std::collections::BTreeMap;

use purr_conf::grammar;
use purr_core::hostlist;
use purr_core::ids::JobId;
use purr_core::spec::{ArraySpec, Constraint, Dependency, GresReq, MemReq, Per, WarnSignal};
use purr_core::time::{Span, Time};

use super::options::{Given, Key};
use super::{Cmd, Halt, print};
use crate::agent;
use crate::text;

/// The most of the end of an output that a record keeps.
const LONGEST_TAIL: u32 = 64 * 1024;

/// The `SLURM_*` variables that record what some ignored options said.
const NOTED_VARS: [(&str, &str); 6] = [
    ("acctg-freq", "SLURM_ACCTG_FREQ"),
    ("distribution", "SLURM_DISTRIBUTION"),
    ("gpu-freq", "SLURM_GPU_FREQ"),
    ("network", "SLURM_NETWORK"),
    ("profile", "SLURM_PROFILE"),
    ("tres-bind", "SLURM_TRES_BIND"),
];

/// Where an option was written; later ones in this order override earlier ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Source {
    Script,
    Env,
    Cli,
}

/// Everything the options of one command said.
#[derive(Clone, Debug, Default)]
pub(crate) struct Settings {
    pub(crate) account: Option<String>,
    pub(crate) append: Option<bool>,
    pub(crate) array: Option<ArraySpec>,
    pub(crate) begin: Option<Time>,
    pub(crate) bell: Option<bool>,
    pub(crate) chdir: Option<String>,
    pub(crate) clusters: Option<String>,
    pub(crate) comment: Option<String>,
    pub(crate) constraint: Option<Constraint>,
    pub(crate) cpus_per_task: Option<u32>,
    pub(crate) dependency: Option<Dependency>,
    pub(crate) disable_status: bool,
    /// `--exact`: a step takes no more CPUs than it names, one per task if it names none.
    pub(crate) exact: bool,
    pub(crate) exclude: Vec<String>,
    pub(crate) exclusive: bool,
    pub(crate) export: Option<String>,
    pub(crate) export_file: Option<String>,
    pub(crate) get_user_env: bool,
    gres: Vec<(Key, Source, Vec<GresReq>)>,
    pub(crate) hold: bool,
    pub(crate) immediate: Option<u64>,
    pub(crate) job_id: Option<JobId>,
    pub(crate) kill_command: Option<i32>,
    pub(crate) kill_on_bad_exit: Option<bool>,
    pub(crate) kill_on_invalid_dep: Option<bool>,
    pub(crate) label: bool,
    pub(crate) limit: Option<Span>,
    mem: Option<(Key, Source, MemReq)>,
    pub(crate) name: Option<String>,
    pub(crate) nice: i32,
    pub(crate) nodelist: Vec<String>,
    pub(crate) nodes: Option<(u32, Option<u32>)>,
    pub(crate) ntasks: Option<u32>,
    pub(crate) ntasks_per_node: Option<u32>,
    pub(crate) one_thread: bool,
    pub(crate) overcommit: bool,
    pub(crate) overlap: bool,
    pub(crate) parsable: bool,
    pub(crate) partitions: Vec<String>,
    pub(crate) propagate: Option<String>,
    pub(crate) qos: Option<String>,
    pub(crate) pty: bool,
    pub(crate) quiet: bool,
    pub(crate) quit_on_interrupt: bool,
    pub(crate) requeue: Option<bool>,
    pub(crate) reservation: Option<String>,
    pub(crate) stderr: Option<String>,
    pub(crate) stdin: Option<String>,
    pub(crate) stdout: Option<String>,
    pub(crate) test_only: bool,
    pub(crate) unbuffered: bool,
    pub(crate) wait: bool,
    pub(crate) wait_time: Option<u64>,
    pub(crate) warn: Option<WarnSignal>,
    pub(crate) wrap: Option<String>,
    /// `--key`: the same key names the same job.
    pub(crate) key: Option<String>,
    /// `--label`, the last value of each name.
    pub(crate) labels: Vec<(String, String)>,
    pub(crate) throwaway: bool,
    /// `--scope` as typed, and after [`Settings::place`] the full path.
    pub(crate) scope: Option<String>,
    /// `agent run --wait`.
    pub(crate) give_up: Option<Span>,
    /// `agent run --tail`, in bytes.
    pub(crate) tail: Option<u32>,
    /// `SLURM_*` variables that say what was asked for.
    pub(crate) vars: BTreeMap<&'static str, String>,
    /// Options that were accepted and have no effect.
    pub(crate) ignored: Vec<&'static str>,
    /// A value that fails the submission, as Slurm's controller would fail it: its message
    /// and what exactly is wrong.
    pub(crate) invalid: Option<(&'static str, String)>,
}

/// A stream given as `all` belongs to the client, one given as `none` to nobody.
fn stream(value: String) -> Option<String> {
    match value.as_str() {
        "all" => None,
        "none" => Some("/dev/null".into()),
        _ => Some(value),
    }
}

/// True if an ignored option asks for what happens anyway, so that nothing is lost by it.
fn moot(name: &str, value: &str) -> bool {
    match name {
        // Nothing is rebooted or broadcast, `srun` has nothing of its own to tune, the first
        // node manages the steps and a job gets the fewest nodes anyway.
        "compress" | "delay-boot" | "mail-user" | "msg-timeout" | "oversubscribe" | "stepmgr"
        | "threads" | "treewidth" | "use-min-nodes" | "wait-all-nodes" => true,
        // Tasks have all the GPUs and memory of their step.
        "gpu-bind" | "mem-bind" | "tres-bind" => value.rsplit([',', ':']).next() == Some("none"),
        // Tasks fill one node after the other.
        "distribution" => matches!(value.split([':', ',']).next(), Some("block" | "*")),
        "gres-flags" => value == "disable-binding",
        "mail-type" | "profile" => value.eq_ignore_ascii_case("none"),
        "no-kill" => value == "off",
        // Out of memory, the kernel ends one process and leaves the others.
        "oom-kill-step" => value == "0",
        _ => false,
    }
}

const CPU_BIND_HELP: &str = "CPU bind options:\n\
    \x20   --cpu-bind=[{quiet|verbose},]<type>\n\
    \x20       none              do not bind tasks to CPUs\n\
    \x20       cores             bind tasks to cores\n\
    \x20       threads           bind tasks to threads\n\
    \x20       map_cpu:<list>    bind each task to a CPU, <list> as in 0,4*2,0x6\n\
    \x20       mask_cpu:<list>   bind each task to the CPUs of a hexadecimal mask\n\
    Without it tasks are bound where they fit their cores or threads exactly.";

/// Checks a `--cpu-bind` value, in lower case, against what a node can do; the node reads it
/// from `SLURM_CPU_BIND`.
fn check_cpu_bind(cmd: Cmd, value: &str) -> Result<(), Halt> {
    let bad = |why: String| {
        cmd.complain(&why);
        Err(cmd.fatal("Failed to parse --cpu-bind= values."))
    };
    let mut rest = value;
    while !rest.is_empty() {
        // A list takes all that follows it.
        for (kind, radix) in [("map_cpu", 10), ("mask_cpu", 16)] {
            let Some(list) = rest.strip_prefix(kind) else {
                continue;
            };
            let Some(list) = list.strip_prefix(':').filter(|l| !l.is_empty()) else {
                return bad(format!("missing list for \"--cpu-bind={kind}:<list>\""));
            };
            for item in list.split(',') {
                let (number, times) = item.split_once('*').unwrap_or((item, "1"));
                let digits = number.strip_prefix("0x");
                let radix = digits.map_or(radix, |_| 16);
                let digits = digits.unwrap_or(number);
                let number_ok = !digits.is_empty() && digits.chars().all(|c| c.is_digit(radix));
                // A mask of no CPU binds nothing.
                let empty = kind == "mask_cpu" && digits.chars().all(|c| c == '0');
                if !number_ok || empty || times.parse::<u32>().is_err() {
                    return bad(format!("Failed to validate number: {item}"));
                }
            }
            return Ok(());
        }
        let (word, after) = rest.split_once(',').unwrap_or((rest, ""));
        rest = after;
        match word {
            "v" | "verbose" | "q" | "quiet" | "no" | "none" | "core" | "cores" | "thread"
            | "threads" => {}
            "help" => {
                print(CPU_BIND_HELP);
                return Err(Halt(0));
            }
            "rank_ldom" | "sockets" | "ldoms" => {
                return Err(cmd.refuse(&format!("cpu-bind={word}")));
            }
            _ if word.starts_with("map_ldom:") || word.starts_with("mask_ldom:") => {
                let kind = word.split(':').next().unwrap_or(word);
                return Err(cmd.refuse(&format!("cpu-bind={kind}")));
            }
            _ => return bad(format!("unrecognized --cpu-bind argument \"{word}\"")),
        }
    }
    Ok(())
}

/// What is wrong with a `--nodes` that cannot be read.
fn node_complaint(value: &str) -> String {
    let bounds = value.split_once('-');
    let bounds = bounds.and_then(|(a, b)| Some((a.parse::<u32>().ok()?, b.parse::<u32>().ok()?)));
    match bounds {
        Some((min, max)) if min > max => {
            format!("Maximum node count {max} is less than minimum node count {min}")
        }
        _ => format!("\"{value}\" is not a valid node count"),
    }
}

fn hosts(list: &str) -> Option<Vec<String>> {
    hostlist::expand(list).filter(|h| !h.is_empty())
}

impl Settings {
    /// Takes over the options of one source.
    pub(crate) fn apply_all(
        &mut self,
        cmd: Cmd,
        from: Source,
        options: &[Given],
    ) -> Result<(), Halt> {
        for (key, value) in options {
            self.apply(cmd, from, *key, value.clone())?;
        }
        Ok(())
    }

    /// The memory request.
    pub(crate) fn mem(&self) -> Option<MemReq> {
        self.mem.map(|m| m.2)
    }

    /// Puts the job into its scope: the one of `--scope`, below that of this process, or else
    /// that of this process.
    pub(crate) fn place(&mut self) {
        let named = self.scope.as_deref().map(agent::within);
        self.scope = named.or_else(agent::scope);
    }

    /// Generic resources, from all the options that ask for some.
    pub(crate) fn gres(&self) -> Vec<GresReq> {
        let gpu = |list: &[GresReq]| list.iter().any(|g| g.kind == "gpu" || g.kind == "shard");
        // GPUs asked for on the command line replace those inherited from the environment.
        let typed = self
            .gres
            .iter()
            .any(|(_, s, l)| *s == Source::Cli && gpu(l));
        let kept = self
            .gres
            .iter()
            .filter(|(_, s, l)| !(typed && *s == Source::Env && gpu(l)));
        kept.flat_map(|g| g.2.clone()).collect()
    }

    /// True if any option said which generic resources to use, `none` included.
    pub(crate) fn gres_given(&self) -> bool {
        !self.gres.is_empty()
    }

    fn put_gres(&mut self, key: Key, from: Source, list: Vec<GresReq>) {
        self.gres.retain(|g| g.0 != key);
        self.gres.push((key, from, list));
    }

    fn var(&mut self, name: &'static str, value: &str) {
        self.vars.insert(name, value.to_owned());
    }

    fn note(&mut self, name: &'static str, from: Source) {
        // Variables are often inherited from a job that had the option; they pass in silence.
        if from != Source::Env && !self.ignored.contains(&name) {
            self.ignored.push(name);
        }
    }

    fn fail_later(&mut self, message: &'static str, detail: impl Into<String>) {
        self.invalid = Some((message, detail.into()));
    }

    fn apply(
        &mut self,
        cmd: Cmd,
        from: Source,
        key: Key,
        value: Option<String>,
    ) -> Result<(), Halt> {
        let v = value.unwrap_or_default();
        let number = |name: &str, least: u32| {
            let n = v.parse::<u32>().ok().filter(|n| *n >= least);
            n.ok_or_else(|| cmd.numeric(name, &v))
        };
        match key {
            Key::Account => self.account = Some(v),
            Key::Qos => self.qos = Some(v),
            Key::Array => match grammar::array(&v) {
                Ok(array) => self.array = Some(array),
                Err(e) => self.fail_later("Invalid job array specification", e.0),
            },
            Key::Begin => match grammar::instant(&v, text::now(), false) {
                Ok(at) => self.begin = Some(at),
                Err(e) => {
                    print(&e.0);
                    return Err(cmd.usage("Invalid --begin specification"));
                }
            },
            Key::Bell => self.bell = Some(true),
            Key::NoBell => self.bell = Some(false),
            Key::Chdir => self.chdir = Some(v),
            Key::CpuBind => {
                // The variable of a job around this one is inherited as it is, and the node
                // binds what it knows of it.
                if from != Source::Env {
                    let value = v.to_ascii_lowercase();
                    check_cpu_bind(cmd, &value)?;
                    self.var("SLURM_CPU_BIND", &value);
                }
            }
            Key::Clusters => self.clusters = Some(v),
            Key::Comment => self.comment = Some(v),
            Key::Constraint => match grammar::constraint(&v) {
                Ok(c) => self.constraint = Some(c),
                Err(e) => self.fail_later("Invalid feature specification", e.0),
            },
            Key::CpusPerTask => {
                self.cpus_per_task = Some(number("cpus-per-task", 1)?);
                self.var("SLURM_CPUS_PER_TASK", &v);
            }
            Key::Dependency => match grammar::dependency(&v) {
                Ok(d) => {
                    self.dependency = d;
                    self.var("SLURM_JOB_DEPENDENCY", &v);
                }
                Err(e) => self.fail_later("Job dependency problem", e.0),
            },
            Key::DisableStatus => self.disable_status = true,
            Key::Error => self.stderr = stream(v),
            Key::Exact => self.exact = true,
            Key::Input => self.stdin = stream(v),
            Key::Output => self.stdout = stream(v),
            Key::Exclude => match hosts(&v) {
                Some(h) => self.exclude = h,
                None => self.fail_later("Invalid node name specified", v),
            },
            Key::Nodelist if !v.contains('/') => match hosts(&v) {
                Some(h) => self.nodelist = h,
                None => self.fail_later("Invalid node name specified", v),
            },
            Key::Nodelist | Key::Nodefile => {
                let file = std::fs::read_to_string(&v)
                    .map_err(|_| cmd.fail(&format!("Unable to open file {v}")))?;
                let names: Vec<&str> = file.split_whitespace().collect();
                match hosts(&names.join(",")) {
                    Some(h) => self.nodelist = h,
                    None => self.fail_later("Invalid node name specified", v),
                }
            }
            Key::Exclusive => match v.as_str() {
                "" => self.exclusive = true,
                "user" | "mcs" | "topo" => self.note("exclusive=user|mcs|topo", from),
                _ => return Err(cmd.usage("Invalid --exclusive specification")),
            },
            Key::Export => self.export = Some(v),
            Key::ExportFile => self.export_file = Some(v),
            Key::ExternalLauncher | Key::Overlap => self.overlap = true,
            Key::GetUserEnv => self.get_user_env = true,
            Key::Gres | Key::Gpus | Key::GpusPerNode | Key::GpusPerTask => {
                let list = match key {
                    Key::Gres => grammar::gres(&v, Per::Node),
                    Key::Gpus => grammar::gpus(&v, Per::Job),
                    Key::GpusPerNode => grammar::gpus(&v, Per::Node),
                    _ => grammar::gpus(&v, Per::Task),
                };
                let list =
                    list.map_err(|_| cmd.fail("Invalid generic resource (gres) specification"))?;
                self.put_gres(key, from, list);
                match key {
                    Key::Gpus => self.var("SLURM_GPUS", &v),
                    Key::GpusPerNode => self.var("SLURM_GPUS_PER_NODE", &v),
                    Key::GpusPerTask => self.var("SLURM_GPUS_PER_TASK", &v),
                    _ => {}
                }
            }
            Key::Help => return Err(cmd.help()),
            Key::Version => return Err(Cmd::version()),
            Key::Hint => match v.as_str() {
                "nomultithread" => self.one_thread = true,
                // All threads of a core are the job's already.
                "multithread" => {}
                "compute_bound" | "memory_bound" => self.note("hint", from),
                "help" => {
                    print("hints: compute_bound memory_bound multithread nomultithread");
                    return Err(Halt(0));
                }
                _ => {
                    let why = format!("unrecognized --hint argument \"{v}\", see --hint=help");
                    return Err(cmd.fail(&why));
                }
            },
            Key::Hold => self.hold = true,
            Key::IgnorePbs | Key::Verbose => {}
            Key::Immediate => {
                self.immediate = Some(if v.is_empty() {
                    1
                } else {
                    number("immediate", 0)?.into()
                });
            }
            Key::JobId => {
                let id = v.split(['.', '_']).next().and_then(|s| s.parse().ok());
                self.job_id = Some(JobId(id.unwrap_or(0)));
            }
            Key::JobName => self.name = Some(v),
            Key::KillCommand => {
                let signal = if v.is_empty() {
                    Ok(0)
                } else {
                    grammar::signal(&v)
                };
                let signal = signal.map_err(|_| cmd.usage("Invalid --kill-command signal"))?;
                self.kill_command = Some(signal);
            }
            Key::KillOnBadExit => {
                self.kill_on_bad_exit = Some(v.is_empty() || number("kill-on-bad-exit", 0)? != 0);
            }
            Key::KillOnInvalidDep => {
                self.kill_on_invalid_dep = Some(match v.as_str() {
                    "yes" => true,
                    "no" => false,
                    _ => return Err(cmd.usage("Invalid --kill-on-invalid-dep specification")),
                });
            }
            Key::Label => self.label = true,
            Key::Mem | Key::MemPerCpu | Key::MemPerGpu => {
                let name = match key {
                    Key::Mem => "mem",
                    Key::MemPerCpu => "mem-per-cpu",
                    _ => "mem-per-gpu",
                };
                let mb = grammar::memory_mb(&v)
                    .map_err(|_| cmd.usage(&format!("Invalid --{name} specification")))?;
                let mem = match (mb, key) {
                    (0, _) => MemReq::WholeNode,
                    (_, Key::Mem) => MemReq::PerNode(mb),
                    (_, Key::MemPerCpu) => MemReq::PerCpu(mb),
                    _ => MemReq::PerGpu(mb),
                };
                if self.mem.is_some_and(|m| m.1 == from && m.0 != key) {
                    let why = "--mem, --mem-per-cpu, and --mem-per-gpu are mutually exclusive.";
                    return Err(cmd.fatal(why));
                }
                self.mem = Some((key, from, mem));
                if key == Key::MemPerGpu {
                    self.var("SLURM_MEM_PER_GPU", &mb.to_string());
                }
            }
            Key::Mpi => match v.as_str() {
                "none" => {}
                "list" => {
                    print("MPI plugin types are...\n\tnone");
                    return Err(Halt(0));
                }
                _ => return Err(cmd.fail(&format!("MPI type '{v}' is not supported"))),
            },
            Key::Nice => {
                let nice = if v.is_empty() {
                    Some(100)
                } else {
                    v.parse::<i32>()
                        .ok()
                        .filter(|n| n.unsigned_abs() <= 2_147_483_645)
                };
                self.nice = nice.ok_or_else(|| cmd.numeric("nice", &v))?;
            }
            Key::NoRequeue => self.requeue = Some(false),
            Key::Requeue => {
                self.requeue = Some(true);
                if v == "expedited" {
                    self.note("requeue=expedited", from);
                }
            }
            Key::Nodes => {
                let nodes = grammar::node_count(&v);
                self.nodes = Some(nodes.map_err(|_| cmd.usage(&node_complaint(&v)))?);
            }
            Key::Ntasks => {
                self.ntasks = Some(number("ntasks", 1)?);
                self.var("SLURM_NTASKS", &v);
                self.var("SLURM_NPROCS", &v);
            }
            Key::NtasksPerCore | Key::ThreadsPerCore => {
                let (name, var) = match key {
                    Key::NtasksPerCore => ("ntasks-per-core", "SLURM_NTASKS_PER_CORE"),
                    _ => ("threads-per-core", "SLURM_THREADS_PER_CORE"),
                };
                match number(name, 1)? {
                    1 => self.one_thread = true,
                    2 => {}
                    _ => self.fail_later("Requested node configuration is not available", name),
                }
                self.var(var, &v);
            }
            Key::NtasksPerNode => {
                self.ntasks_per_node = Some(number("ntasks-per-node", 1)?);
                self.var("SLURM_NTASKS_PER_NODE", &v);
            }
            Key::OpenMode => {
                let append = match v.chars().next() {
                    Some('a') => true,
                    Some('t') => false,
                    _ => return Err(cmd.usage("Invalid --open-mode specification")),
                };
                self.append = Some(append);
                self.var("SLURM_OPEN_MODE", if append { "a" } else { "t" });
            }
            Key::Overcommit => {
                self.overcommit = true;
                self.var("SLURM_OVERCOMMIT", "1");
            }
            Key::Parsable => self.parsable = true,
            Key::Partition => {
                let names = v.split(',').filter(|s| !s.is_empty());
                self.partitions = names.map(str::to_owned).collect();
            }
            Key::Propagate => self.propagate = Some(if v.is_empty() { "ALL".into() } else { v }),
            Key::Pty => self.pty = true,
            Key::Reservation => {
                // Slurm takes the first of several that can; a job here names one.
                if v.contains(',') {
                    return Err(cmd.refuse(&format!("reservation={v}")));
                }
                self.reservation = Some(v).filter(|name| !name.is_empty());
            }
            Key::Quiet => self.quiet = true,
            Key::QuitOnInterrupt => self.quit_on_interrupt = true,
            Key::Signal => {
                let warn = grammar::warn_signal(&v);
                self.warn = Some(warn.map_err(|_| cmd.usage("Invalid --signal specification"))?);
            }
            Key::TestOnly => self.test_only = true,
            Key::Time => {
                let limit = grammar::duration(&v);
                self.limit = Some(limit.map_err(|_| cmd.usage("Invalid --time specification"))?);
            }
            Key::TresPerTask => {
                let mut gres = Vec::new();
                for item in v.split(',') {
                    let cpus = item
                        .strip_prefix("cpu=")
                        .or_else(|| item.strip_prefix("cpu:"));
                    if let Some(n) = cpus {
                        let n = n.parse().ok().filter(|n| *n > 0);
                        let n: u32 = n.ok_or_else(|| cmd.numeric("tres-per-task", item))?;
                        self.cpus_per_task = Some(n);
                        self.var("SLURM_CPUS_PER_TASK", &n.to_string());
                    } else if item.starts_with("gres/") || item.starts_with("gres:") {
                        let list = grammar::gres(item, Per::Task).map_err(|_| {
                            cmd.fail("Invalid generic resource (gres) specification")
                        })?;
                        gres.extend(list);
                    } else {
                        return Err(cmd.refuse(&format!("tres-per-task={item}")));
                    }
                }
                if !gres.is_empty() {
                    self.put_gres(key, from, gres);
                }
                self.var("SLURM_TRES_PER_TASK", &v);
            }
            Key::Unbuffered => self.unbuffered = true,
            Key::Wait => self.wait = true,
            Key::WaitTime => self.wait_time = Some(number("wait", 0)?.into()),
            Key::Wrap => self.wrap = Some(v),
            Key::Idempotency => self.key = Some(v).filter(|key| !key.is_empty()),
            Key::JobLabel => {
                let Some((name, value)) = v.split_once('=').filter(|label| !label.0.is_empty())
                else {
                    return Err(cmd.fail(&format!("--label takes NAME=VALUE, not \"{v}\"")));
                };
                self.labels.retain(|label| label.0 != name);
                self.labels.push((name.to_owned(), value.to_owned()));
            }
            Key::Throwaway => self.throwaway = true,
            Key::Scope => self.scope = Some(v).filter(|scope| !scope.is_empty()),
            Key::GiveUp => {
                let span = grammar::exact(&v).map_err(|_| cmd.usage("Invalid --wait value"))?;
                self.give_up = Some(span);
            }
            Key::Tail => {
                let (number, unit) = match v.strip_suffix(['k', 'K']) {
                    Some(number) => (number, 1024),
                    None => (v.as_str(), 1),
                };
                let bytes = number.parse::<u32>().ok().and_then(|n| n.checked_mul(unit));
                let bytes = bytes.filter(|bytes| *bytes <= LONGEST_TAIL);
                self.tail = Some(bytes.ok_or_else(|| cmd.usage("Invalid --tail value"))?);
            }
            Key::Hook(name) => {
                if !v.eq_ignore_ascii_case("none") {
                    return Err(cmd.refuse(name));
                }
            }
            Key::Note(name) => {
                if !moot(name, &v) {
                    self.note(name, from);
                }
                if let Some((_, var)) = NOTED_VARS.iter().find(|n| n.0 == name) {
                    self.var(var, &v);
                }
            }
            Key::Refuse(name) => return Err(cmd.refuse(name)),
        }
        Ok(())
    }
}
