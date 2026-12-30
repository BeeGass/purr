//! What the options of one command said, and what each option means here.

use std::collections::BTreeMap;

use purr_conf::grammar;
use purr_core::binding::{Gpu, List, Memory};
use purr_core::budget::Demand;
use purr_core::hostlist;
use purr_core::ids::JobId;
use purr_core::mpi::Mpi;
use purr_core::spec::{
    ArraySpec, Constraint, Dependency, Extras, GresReq, MemReq, Per, WarnSignal,
};
use purr_core::time::{Span, Time};

use super::options::{Given, Key};
use super::plugins::Sourced;
use super::{Cmd, Halt, mpi, print};
use crate::agent;
use crate::text;

mod gpu;

/// The most of the end of an output that a record keeps.
const LONGEST_TAIL: u32 = 64 * 1024;

/// The `SLURM_*` variables that record what some ignored options said.
const NOTED_VARS: [(&str, &str); 5] = [
    ("acctg-freq", "SLURM_ACCTG_FREQ"),
    ("distribution", "SLURM_DISTRIBUTION"),
    ("gpu-freq", "SLURM_GPU_FREQ"),
    ("network", "SLURM_NETWORK"),
    ("profile", "SLURM_PROFILE"),
];

/// Where an option was written; later ones in this order override earlier ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Source {
    /// A default of a plugin of the site.
    Default,
    Script,
    Env,
    Cli,
    /// What a plugin made of all the rest.
    Plugin,
}

/// Everything the options of one command said.
// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal CLI flags (contiguous, spread, disable_status, exact, exclusive, get_user_env, hold, indexed_logs, label, extra_node, one_thread, overcommit, overlap, parsable, pty, quiet, quit_on_interrupt, test_only, spot, unbuffered, wait, throwaway, bundle, preflight, size_hints, save_and_yield, movable, multi_prog, broadcast_glob)
#[derive(Clone, Debug, Default)]
pub(crate) struct Settings {
    pub(crate) account: Option<String>,
    pub(crate) append: Option<bool>,
    pub(crate) array: Option<ArraySpec>,
    pub(crate) begin: Option<Time>,
    pub(crate) bell: Option<bool>,
    pub(crate) burst_buffer: Option<String>,
    /// A single declared amount for the entire allocation.
    pub(crate) budget: Demand,
    pub(crate) hardware_profile: Option<String>,
    pub(crate) require_tenant: Option<String>,
    pub(crate) run_as: Option<Box<purr_core::spec::BatchIdentity>>,
    pub(crate) dataset: Option<String>,
    pub(crate) domains: Vec<purr_core::domains::Bound>,
    pub(crate) gpu_sharing: Option<purr_core::gpu_mode::Workload>,
    pub(crate) chdir: Option<String>,
    pub(crate) clusters: Option<String>,
    pub(crate) comment: Option<String>,
    pub(crate) mail_type: Option<String>,
    pub(crate) mail_user: Option<String>,
    pub(crate) container: Option<String>,
    pub(crate) container_id: Option<String>,
    pub(crate) constraint: Option<Constraint>,
    pub(crate) contiguous: bool,
    pub(crate) spread: bool,
    pub(crate) segment: Option<u32>,
    /// `--switches`: the most leaf switches and the longest wait for that.
    pub(crate) switches: Option<(u32, Option<Span>)>,
    pub(crate) cpus_per_task: Option<u32>,
    pub(crate) cpus_per_gpu: Option<u32>,
    pub(crate) deadline: Option<Time>,
    pub(crate) dependency: Option<Dependency>,
    pub(crate) disable_status: bool,
    /// `--exact`: a step takes no more CPUs than it names, one per task if it names none.
    pub(crate) exact: bool,
    pub(crate) exclude: Vec<String>,
    pub(crate) exclusive: bool,
    pub(crate) specialization: Option<(Source, purr_core::specialization::Request)>,
    pub(crate) export: Option<String>,
    pub(crate) export_file: Option<String>,
    pub(crate) get_user_env: bool,
    gres: Vec<(Key, Source, Vec<GresReq>)>,
    pub(crate) hold: bool,
    pub(crate) immediate: Option<u64>,
    pub(crate) indexed_logs: bool,
    pub(crate) job_id: Option<JobId>,
    pub(crate) kill_command: Option<i32>,
    pub(crate) kill_on_bad_exit: Option<bool>,
    pub(crate) kill_on_invalid_dep: Option<bool>,
    pub(crate) label: bool,
    pub(crate) licenses: Option<String>,
    pub(crate) limit: Option<Span>,
    pub(crate) time_min: Option<Span>,
    mem: Option<(Key, Source, MemReq)>,
    /// `--mpi` or `SLURM_MPI_TYPE`.
    pub(crate) mpi: Option<Mpi>,
    pub(crate) name: Option<String>,
    pub(crate) nice: i32,
    pub(crate) nodelist: Vec<String>,
    pub(crate) nodes: Option<(u32, Option<u32>)>,
    pub(crate) node_minimum: purr_core::spec::NodeMinimum,
    pub(crate) min_cpus: u32,
    pub(crate) extra_node: bool,
    pub(crate) ntasks: Option<u32>,
    pub(crate) ntasks_per_gpu: Option<u32>,
    pub(crate) ntasks_per_node: Option<u32>,
    pub(crate) ntasks_per_socket: Option<u32>,
    pub(crate) gpus_per_socket: Option<(Source, String)>,
    pub(crate) one_thread: bool,
    pub(crate) overcommit: bool,
    pub(crate) overlap: bool,
    pub(crate) parsable: bool,
    pub(crate) partitions: Vec<String>,
    pub(crate) prefer: Option<Constraint>,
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
    pub(crate) spot: bool,
    pub(crate) max_credits: Option<u64>,
    /// The job's file mode mask, where it is not that of this process.
    pub(crate) umask: Option<u32>,
    pub(crate) unbuffered: bool,
    pub(crate) wait: bool,
    pub(crate) wait_time: Option<u64>,
    pub(crate) warn: Option<WarnSignal>,
    pub(crate) wckey: Option<String>,
    pub(crate) wrap: Option<String>,
    /// `--key`: the same key names the same job.
    pub(crate) key: Option<String>,
    pub(crate) cache: Option<String>,
    pub(crate) cache_context: Option<String>,
    /// `--label`, the last value of each name.
    pub(crate) labels: Vec<(String, String)>,
    pub(crate) throwaway: bool,
    /// `--bundle`: keep the script and environment, for `purr rerun`.
    pub(crate) bundle: bool,
    pub(crate) inputs: Vec<(purr_net::bundle::Kind, String)>,
    pub(crate) preflight: bool,
    pub(crate) size_hints: bool,
    pub(crate) auto_mem: Option<u64>,
    pub(crate) save_and_yield: bool,
    pub(crate) movable: bool,
    pub(crate) stall_after: Option<Span>,
    pub(crate) multi_prog: bool,
    /// `--bcast`, with the destination if one was given.
    pub(crate) bcast: Option<String>,
    pub(crate) broadcast_glob: bool,
    pub(crate) bcast_exclude: Option<String>,
    pub(crate) send_libs: Option<bool>,
    pub(crate) relative: Option<u32>,
    pub(crate) task_prolog: Option<String>,
    pub(crate) task_epilog: Option<String>,
    /// `--scope` as typed, and after [`Settings::place`] the full path.
    pub(crate) scope: Option<String>,
    pub(crate) race_group: Option<String>,
    pub(crate) cancel_losers_on: Option<purr_core::scope::Race>,
    /// `agent run --wait`.
    pub(crate) give_up: Option<Span>,
    /// `agent run --tail`, in bytes.
    pub(crate) tail: Option<u32>,
    /// `SLURM_*` variables that say what was asked for.
    pub(crate) vars: BTreeMap<&'static str, String>,
    /// Options that were accepted and have no effect.
    pub(crate) ignored: Vec<&'static str>,
    /// What the options of plugins were given, by their places in the list of them.
    pub(crate) plugin_options: BTreeMap<u16, String>,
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
        "compress" | "delay-boot" | "msg-timeout" | "oversubscribe" | "stepmgr" | "threads"
        | "treewidth" | "use-min-nodes" | "wait-all-nodes" => true,
        // Tasks fill one node after the other.
        "distribution" => matches!(value.split([':', ',']).next(), Some("block" | "*")),
        "gres-flags" => value == "disable-binding",
        "profile" => value.eq_ignore_ascii_case("none"),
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
    \x20       sockets           bind tasks to allocated CPUs on a socket\n\
    \x20       ldoms, rank_ldom  bind tasks to NUMA domains\n\
    \x20       map_ldom:<list>   bind each task to a NUMA domain\n\
    \x20       mask_ldom:<list>  bind to the domains of a hexadecimal mask\n\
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
        for kind in ["map_cpu", "mask_cpu", "map_ldom", "mask_ldom"] {
            let Some(list) = rest.strip_prefix(kind) else {
                continue;
            };
            let Some(list) = list.strip_prefix(':').filter(|l| !l.is_empty()) else {
                return bad(format!("missing list for \"--cpu-bind={kind}:<list>\""));
            };
            if let Err(item) = List::parse(list, kind.starts_with("mask")) {
                return bad(format!("Failed to validate number: {item}"));
            }
            return Ok(());
        }
        let (word, after) = rest.split_once(',').unwrap_or((rest, ""));
        rest = after;
        match word {
            "v" | "verbose" | "q" | "quiet" | "no" | "none" | "core" | "cores" | "thread"
            | "threads" | "sockets" | "ldoms" | "rank_ldom" => {}
            "help" => {
                print(CPU_BIND_HELP);
                return Err(Halt(0));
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
    hostlist::patterns(list, 1 << 16, false)
}

impl Settings {
    pub(crate) fn oci(&self, cmd: Cmd) -> Result<Option<purr_core::oci::Bundle>, Halt> {
        purr_core::oci::Bundle::parse(self.container.as_deref(), self.container_id.as_deref())
            .map_err(|why| cmd.fail(why))
    }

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

    /// Takes over options in their order, wherever each was written.
    pub(crate) fn apply_sourced(&mut self, cmd: Cmd, options: &[Sourced]) -> Result<(), Halt> {
        for (from, key, value) in options {
            // `purr batch` and `purr agent run` report what a script or variable says as
            // `sbatch` does.
            let by = match (from, cmd) {
                (Source::Script | Source::Env, Cmd::Batch | Cmd::AgentRun) => Cmd::Sbatch,
                _ => cmd,
            };
            self.apply(by, *from, *key, value.clone())?;
        }
        if self.extra_node {
            if options.iter().any(|(_, key, _)| {
                matches!(key, Key::ThreadsPerCore | Key::NtasksPerCore | Key::Hint)
            }) {
                return Err(cmd.usage("--extra-node-info conflicts with --threads-per-core, --ntasks-per-core and --hint"));
            }
            self.finish_topology(cmd)?;
        }
        Ok(())
    }

    fn finish_topology(&mut self, cmd: Cmd) -> Result<(), Halt> {
        let minimum = self.node_minimum;
        if minimum.threads != 0 {
            self.one_thread = minimum.threads == 1;
            self.var("SLURM_THREADS_PER_CORE", &minimum.threads.to_string());
        }
        let level = if minimum.threads > 0 {
            "threads"
        } else if minimum.cores > 0 {
            "cores"
        } else if minimum.sockets > 0 {
            "sockets"
        } else {
            return Ok(());
        };
        self.vars
            .entry("SLURM_CPU_BIND")
            .or_insert_with(|| level.into());
        if self.ntasks.is_none()
            && self.ntasks_per_node.is_none()
            && self.ntasks_per_gpu.is_none()
            && self.ntasks_per_socket.is_none()
            && let Some((n, Some(max))) = self.nodes
            && n == max
            && minimum.sockets > 0
            && minimum.cores > 0
            && minimum.threads > 0
        {
            let each = u32::from(minimum.sockets)
                .checked_mul(minimum.cores.into())
                .and_then(|x| x.checked_mul(minimum.threads.into()));
            let count = each
                .and_then(|x| x.checked_mul(n))
                .ok_or_else(|| cmd.usage("task count from --extra-node-info overflows"))?;
            self.ntasks = Some(count);
            self.ntasks_per_node = each;
            self.var("SLURM_NTASKS", &count.to_string());
            self.var("SLURM_NPROCS", &count.to_string());
        }
        Ok(())
    }

    /// The memory request.
    pub(crate) fn mem(&self) -> Option<MemReq> {
        self.mem.map(|m| m.2)
    }

    /// What was asked for besides what most jobs ask for.
    pub(crate) fn extras(&self) -> Option<Box<Extras>> {
        let extras = Extras {
            specialization: self.specialization.map(|(_, request)| request),
            licenses: self.licenses.clone(),
            prefer: self.prefer.clone(),
            contiguous: self.contiguous,
            spread: self.spread,
            segment: self.segment,
            switches: self.switches,
            cpus_per_gpu: self.cpus_per_gpu,
            time_min: self.time_min,
            budget: self.budget,
            hardware_profile: self.hardware_profile.clone(),
            require_tenant: self.require_tenant.clone(),
            run_as: self.run_as.clone(),
            dataset: self.dataset.clone(),
            learned_watts: 0,
            domains: self.domains.clone(),
            policy_nodes: None,
            node_minimum: self.node_minimum,
            min_cpus: self.min_cpus,
            socket: (self.ntasks_per_socket.is_some() || self.gpus_per_socket.is_some()).then_some(
                purr_core::spec::SocketPlacement {
                    tasks: self.ntasks_per_socket.unwrap_or(0),
                    bind_cores: self
                        .vars
                        .get("SLURM_CPU_BIND")
                        .is_some_and(|v| v.split(',').any(|k| matches!(k, "core" | "cores"))),
                    gpu_sockets: if self.gpus_per_socket.is_some() {
                        self.node_minimum.sockets
                    } else {
                        0
                    },
                },
            ),
            gpu_sharing: self
                .gpu_sharing
                .map(|class| purr_core::gpu_mode::Consent { class, uid: 0 }),
        };
        (extras != Extras::default()).then(|| Box::new(extras))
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
        // GPUs asked for on the command line replace those inherited from the environment,
        // and any request at all replaces a default.
        let any =
            |wanted: fn(Source) -> bool| self.gres.iter().any(|(_, s, l)| wanted(*s) && gpu(l));
        let typed = any(|s| s >= Source::Cli);
        let asked = any(|s| s > Source::Default);
        let replaced = |s| typed && s == Source::Env || asked && s == Source::Default;
        let kept = self
            .gres
            .iter()
            .filter(|(_, s, l)| !(replaced(*s) && gpu(l)));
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
        // Nor is the user to hear about what a plugin of the site chose.
        if matches!(from, Source::Script | Source::Cli) && !self.ignored.contains(&name) {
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
        if let Key::Plugin(option) = key {
            let value = value.unwrap_or_else(|| "1".to_owned());
            self.plugin_options.insert(option, value);
            return Ok(());
        }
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
            Key::BurstBuffer => {
                if v.contains('\0') {
                    return Err(cmd.usage("Invalid --bb specification"));
                }
                let trimmed = v.trim();
                if trimmed.is_empty() {
                    return Err(cmd.usage("Invalid --bb specification"));
                }
                self.burst_buffer = Some(trimmed.to_owned());
                self.var("SLURM_BURST_BUFFER", trimmed);
            }
            Key::BurstBufferFile => {
                let raw = std::fs::read_to_string(&v)
                    .map_err(|err| cmd.fail(&format!("Unable to open --bbf file {v}: {err}")))?;
                if raw.len() > purr_core::machine::ecosystem::MAX_BB_DIRECTIVE_BYTES {
                    return Err(cmd.usage("--bbf file exceeds 64 KiB limit"));
                }
                if raw.contains('\0') || raw.trim().is_empty() {
                    return Err(cmd.usage("Invalid --bbf file contents"));
                }
                let trimmed = raw.trim();
                self.burst_buffer = Some(trimmed.to_owned());
                self.var("SLURM_BURST_BUFFER", trimmed);
            }
            Key::Chdir => self.chdir = Some(v),
            Key::CpuBind => {
                let value = v.to_ascii_lowercase();
                if from != Source::Env {
                    check_cpu_bind(cmd, &value)?;
                }
                self.var("SLURM_CPU_BIND", &value);
            }
            Key::Clusters => self.clusters = Some(v),
            Key::Comment => self.comment = Some(v),
            Key::MailType => self.mail_type = Some(v),
            Key::MailUser => self.mail_user = Some(v),
            Key::Container => self.container = Some(v),
            Key::ContainerId => self.container_id = Some(v),
            Key::Constraint => match grammar::constraint(&v) {
                Ok(c) => self.constraint = Some(c),
                Err(e) => self.fail_later("Invalid feature specification", e.0),
            },
            Key::CpusPerTask => {
                self.cpus_per_task = Some(number("cpus-per-task", 1)?);
                self.var("SLURM_CPUS_PER_TASK", &v);
            }
            Key::MultiProg => self.multi_prog = true,
            Key::Bcast => self.bcast = Some(v),
            Key::BroadcastGlob if from == Source::Cli => self.broadcast_glob = true,
            Key::BroadcastGlob => return Err(cmd.fail("--glob requires command-line consent")),
            Key::BcastExclude => self.bcast_exclude = Some(v),
            Key::SendLibs => match v.to_ascii_lowercase().as_str() {
                "" | "yes" => self.send_libs = Some(true),
                "no" => self.send_libs = Some(false),
                _ => return Err(cmd.fail(&format!("Invalid --send-libs value: {v}"))), // exhaustive-ok: string slice match
            },
            Key::Relative => self.relative = Some(number("relative", 0)?),
            Key::TaskEpilog => self.task_epilog = Some(v),
            Key::TaskProlog => self.task_prolog = Some(v),
            Key::CpusPerGpu => {
                self.cpus_per_gpu = Some(number("cpus-per-gpu", 1)?);
                self.var("SLURM_CPUS_PER_GPU", &v);
            }
            Key::Deadline => match grammar::instant(&v, text::now(), false) {
                Ok(at) => self.deadline = Some(at),
                Err(e) => {
                    print(&e.0);
                    return Err(cmd.usage("Invalid --deadline specification"));
                }
            },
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
            Key::IndexedLogs => self.indexed_logs = true,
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
            Key::CoreSpec | Key::ThreadSpec => {
                use purr_core::specialization::Request;
                let request = if key == Key::CoreSpec {
                    Request::Cores(number("core-spec", 0)?)
                } else {
                    Request::Threads(number("thread-spec", 0)?)
                };
                if self
                    .specialization
                    .is_some_and(|(source, old)| source == from && old.name() != request.name())
                {
                    return Err(cmd.usage("--core-spec and --thread-spec are mutually exclusive"));
                }
                self.specialization = Some((from, request));
                self.exclusive = true;
            }
            Key::Exclusive => match v.as_str() {
                "" => self.exclusive = true,
                "user" | "mcs" | "topo" => self.note("exclusive=user|mcs|topo", from),
                _ => return Err(cmd.usage("Invalid --exclusive specification")), // exhaustive-ok: string slice match
            },
            Key::Export => self.export = Some(v),
            Key::ExportFile => self.export_file = Some(v),
            Key::ExternalLauncher | Key::Overlap => self.overlap = true,
            Key::GetUserEnv => self.get_user_env = true,
            Key::GpusPerSocket => self.gpus_per_socket = Some((from, v)),
            Key::Gres | Key::Gpus | Key::GpusPerNode | Key::GpusPerTask => {
                let list = match key {
                    Key::Gres => grammar::gres(&v, Per::Node),
                    Key::Gpus => grammar::gpus(&v, Per::Job),
                    Key::GpusPerNode => grammar::gpus(&v, Per::Node),
                    _ => grammar::gpus(&v, Per::Task), // exhaustive-ok: narrowed by outer Gres|Gpus|GpusPerNode|GpusPerTask arm
                };
                let list =
                    list.map_err(|_| cmd.fail("Invalid generic resource (gres) specification"))?;
                self.put_gres(key, from, list);
                match key {
                    Key::Gpus => self.var("SLURM_GPUS", &v),
                    Key::GpusPerNode => self.var("SLURM_GPUS_PER_NODE", &v),
                    Key::GpusPerTask => self.var("SLURM_GPUS_PER_TASK", &v),
                    _ => {} // exhaustive-ok: narrowed by outer Gres|Gpus|GpusPerNode|GpusPerTask arm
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
                    // exhaustive-ok: string slice match
                    let why = format!("unrecognized --hint argument \"{v}\", see --hint=help");
                    return Err(cmd.fail(&why));
                }
            },
            Key::Hold => self.hold = true,
            // What plugins add was taken above.
            Key::IgnorePbs | Key::Verbose | Key::Plugin(_) => {}
            Key::Immediate => {
                self.immediate = Some(if v.is_empty() {
                    1
                } else {
                    grammar::seconds(&v)
                        .filter(|s| u32::try_from(*s).is_ok())
                        .ok_or_else(|| cmd.numeric("immediate", &v))?
                });
            }
            Key::JobId => {
                if !v.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(cmd.usage("--jobid needs the numeric allocation ID"));
                }
                self.job_id = Some(JobId(number("jobid", 1)?));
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
                    _ => return Err(cmd.usage("Invalid --kill-on-invalid-dep specification")), // exhaustive-ok: string slice match
                });
            }
            Key::Label => self.label = true,
            Key::Licenses => self.licenses = Some(v).filter(|v| !v.is_empty()),
            Key::Contiguous => self.contiguous = true,
            Key::SpreadJob => self.spread = true,
            Key::Segment => self.segment = Some(number("segment", 0)?).filter(|s| *s > 0),
            Key::Switches => {
                let (count, wait) = v
                    .split_once('@')
                    .map_or((v.as_str(), None), |(count, wait)| (count, Some(wait)));
                let count = count.parse().ok().filter(|n: &u32| *n > 0);
                let count = count.ok_or_else(|| cmd.numeric("switches", &v))?;
                let wait = wait.map(grammar::duration).transpose();
                let wait = wait.map_err(|_| cmd.usage("Invalid --switches specification"))?;
                self.switches = Some((count, wait));
            }
            Key::Mem | Key::MemPerCpu | Key::MemPerGpu => {
                let name = match key {
                    Key::Mem => "mem",
                    Key::MemPerCpu => "mem-per-cpu",
                    _ => "mem-per-gpu", // exhaustive-ok: narrowed by outer Mem|MemPerCpu|MemPerGpu arm
                };
                let mb = grammar::memory_mb(&v)
                    .map_err(|_| cmd.usage(&format!("Invalid --{name} specification")))?;
                let mem = match (mb, key) {
                    (0, _) => MemReq::WholeNode,
                    (_, Key::Mem) => MemReq::PerNode(mb),
                    (_, Key::MemPerCpu) => MemReq::PerCpu(mb),
                    _ => MemReq::PerGpu(mb), // exhaustive-ok: tuple narrowed by outer Mem|MemPerCpu|MemPerGpu arm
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
            Key::Mpi => {
                if v.eq_ignore_ascii_case("list") {
                    crate::emit(&mpi::list());
                    return Err(Halt(0));
                }
                self.mpi = Some(mpi::named(cmd, &v)?);
            }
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
                    _ => ("threads-per-core", "SLURM_THREADS_PER_CORE"), // exhaustive-ok: narrowed by outer NtasksPerCore|ThreadsPerCore arm
                };
                let count = number(name, 1)?;
                if key == Key::ThreadsPerCore {
                    self.node_minimum.threads =
                        u16::try_from(count).map_err(|_| cmd.numeric(name, &v))?;
                }
                match count {
                    1 => self.one_thread = true,
                    2 => {}
                    _ => self.fail_later("Requested node configuration is not available", name), // exhaustive-ok: integer match
                }
                self.var(var, &v);
            }
            Key::MinCpus => self.min_cpus = number("mincpus", 1)?,
            Key::ExtraNodeInfo => {
                let mut parts = v.split(':');
                let invalid = || {
                    cmd.usage("expected -B sockets[:cores[:threads]], with * for an unrestricted dimension")
                };
                let dimension = |part: Option<&str>| match part {
                    None | Some("*") => Ok(0u16),
                    Some(s) => s.parse::<u16>().ok().filter(|n| *n > 0).ok_or_else(invalid),
                };
                self.node_minimum.sockets = dimension(parts.next())?;
                self.node_minimum.cores = dimension(parts.next())?;
                self.node_minimum.threads = dimension(parts.next())?;
                if parts.next().is_some() {
                    return Err(invalid());
                }
                self.extra_node = true;
            }
            Key::SocketsPerNode | Key::CoresPerSocket => {
                let option = if key == Key::SocketsPerNode {
                    "sockets-per-node"
                } else {
                    "cores-per-socket"
                };
                let n = u16::try_from(number(option, 1)?).map_err(|_| cmd.numeric(option, &v))?;
                if key == Key::SocketsPerNode {
                    self.node_minimum.sockets = n;
                } else {
                    self.node_minimum.cores = n;
                }
            }
            Key::Tmp => {
                self.node_minimum.tmp_mb =
                    grammar::memory_mb(&v).map_err(|_| cmd.usage("Invalid --tmp specification"))?;
            }
            Key::NtasksPerNode => {
                self.ntasks_per_node = Some(number("ntasks-per-node", 1)?);
                self.var("SLURM_NTASKS_PER_NODE", &v);
            }
            Key::NtasksPerSocket => {
                self.ntasks_per_socket = Some(number("ntasks-per-socket", 1)?);
                self.var("SLURM_NTASKS_PER_SOCKET", &v);
            }
            Key::NtasksPerGpu => {
                self.ntasks_per_gpu = Some(number("ntasks-per-gpu", 1)?);
                self.var("SLURM_NTASKS_PER_GPU", &v);
            }
            Key::OpenMode => {
                let append = match v.chars().next() {
                    Some('a') => true,
                    Some('t') => false,
                    _ => return Err(cmd.usage("Invalid --open-mode specification")), // exhaustive-ok: Option<char> match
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
                self.partitions = hostlist::patterns(&v, 64, false)
                    .ok_or_else(|| cmd.usage("Invalid or excessive partition list"))?;
            }
            Key::Prefer => match grammar::constraint(&v) {
                Ok(c) => self.prefer = Some(c),
                Err(e) => self.fail_later("Invalid preferred feature specification", e.0),
            },
            Key::Propagate => self.propagate = Some(if v.is_empty() { "ALL".into() } else { v }),
            Key::Pty => self.pty = true,
            Key::Reservation => {
                if !v.is_empty() && purr_core::reserve::parse_list(&v).is_none() {
                    return Err(cmd.usage("Invalid --reservation specification"));
                }
                self.reservation = Some(v).filter(|name| !name.is_empty());
            }
            Key::Quiet => self.quiet = true,
            Key::QuitOnInterrupt => self.quit_on_interrupt = true,
            Key::Signal => {
                let warn = grammar::warn_signal(&v);
                self.warn = Some(warn.map_err(|_| cmd.usage("Invalid --signal specification"))?);
            }
            Key::TestOnly | Key::Quote => self.test_only = true,
            Key::QuoteJson => {
                if !matches!(from, Source::Cli) {
                    return Err(cmd.usage("--json must be on the command line with --quote"));
                }
            }
            Key::Spot => self.spot = true,
            Key::MaxCredits => {
                self.max_credits = Some(
                    v.parse::<u64>()
                        .ok()
                        .filter(|&n| n > 0)
                        .ok_or_else(|| cmd.usage("--max-credits needs a positive integer"))?,
                );
            }
            Key::Time => {
                let limit = grammar::duration(&v);
                self.limit = Some(limit.map_err(|_| cmd.usage("Invalid --time specification"))?);
            }
            Key::TimeMin => {
                let min = grammar::duration(&v)
                    .ok()
                    .filter(|m| !m.is_unlimited() && m.0 > 0);
                self.time_min =
                    Some(min.ok_or_else(|| cmd.usage("Invalid --time-min specification"))?);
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
            Key::WaitTime => {
                self.wait_time = Some(
                    grammar::seconds(&v)
                        .filter(|s| u32::try_from(*s).is_ok())
                        .ok_or_else(|| cmd.numeric("wait", &v))?,
                );
            }
            Key::Wckey => {
                if v.contains('\0') {
                    return Err(cmd.usage("Invalid --wckey specification"));
                }
                let trimmed = v.trim();
                if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
                    return Err(cmd.usage("Invalid --wckey specification"));
                }
                self.wckey = Some(trimmed.to_owned());
                self.var("SLURM_WCKEY", trimmed);
            }
            Key::Wrap => self.wrap = Some(v),
            Key::PowerWatts | Key::IoMibps | Key::NetworkMbps | Key::MetadataOps | Key::NvmeMib => {
                let (name, amount) = match key {
                    Key::PowerWatts => ("power-watts", &mut self.budget.watts),
                    Key::IoMibps => ("io-mibps", &mut self.budget.io_mibps),
                    Key::MetadataOps => ("metadata-ops", &mut self.budget.metadata_ops),
                    Key::NvmeMib => ("nvme-mib", &mut self.budget.nvme_mib),
                    _ => ("network-mbps", &mut self.budget.network_mbps), // exhaustive-ok: narrowed by outer capacity Key arm
                };
                *amount = grammar::capacity(name, &v, false)
                    .filter(|n| *n > 0)
                    .ok_or_else(|| cmd.numeric(name, &v))?;
            }
            Key::BatchUid | Key::BatchGid => {
                if cmd != Cmd::Sbatch || from != Source::Cli {
                    return Err(cmd
                        .usage("--uid and --gid must appear directly on the sbatch command line"));
                }
                if v.is_empty() || v.len() > 255 || v.chars().any(char::is_control) {
                    return Err(cmd.usage("invalid batch user or group"));
                }
                let identity = self.run_as.get_or_insert_with(Box::default);
                if key == Key::BatchUid {
                    identity.user = Some(v);
                } else {
                    identity.group = Some(v);
                }
            }
            Key::Tenant => {
                if !purr_core::tenant::name(&v) {
                    return Err(cmd.usage("invalid --tenant policy name"));
                }
                self.require_tenant = Some(v);
            }
            Key::HardwareProfile => {
                if !purr_core::equipment::name(&v) {
                    return Err(cmd.usage("invalid --hardware-profile name"));
                }
                self.hardware_profile = Some(v);
            }
            Key::Dataset => {
                if !purr_core::pressure::dataset(&v) {
                    return Err(cmd.usage("invalid --dataset tag"));
                }
                self.dataset = Some(v);
            }
            Key::Domains => {
                self.domains = purr_core::domains::parse(&v).ok_or_else(|| {
                    cmd.usage("expected --domains=layer:count,... with distinct layers")
                })?;
            }
            Key::GpuSharing => {
                if !matches!(from, Source::Cli | Source::Script) {
                    return Err(cmd.usage(
                        "GPU sharing requires explicit consent in the command or batch script",
                    ));
                }
                self.gpu_sharing =
                    Some(purr_core::gpu_mode::Workload::parse(&v).ok_or_else(|| {
                        cmd.usage("--gpu-sharing needs inference, dev, eval or backfill")
                    })?);
            }
            Key::Idempotency => self.key = Some(v).filter(|key| !key.is_empty()),
            Key::Cache => self.cache = Some(v),
            Key::CacheContext => self.cache_context = Some(v),
            Key::JobLabel => {
                let Some((name, value)) = v.split_once('=').filter(|label| !label.0.is_empty())
                else {
                    return Err(cmd.fail(&format!("--label takes NAME=VALUE, not \"{v}\"")));
                };
                self.labels.retain(|label| label.0 != name);
                self.labels.push((name.to_owned(), value.to_owned()));
            }
            Key::Throwaway => self.throwaway = true,
            Key::Bundle => self.bundle = true,
            Key::BundleCode | Key::BundleInput | Key::BundleImage => {
                use purr_net::bundle::Kind;
                if from != Source::Cli {
                    return Err(cmd.fail("bundle input paths must be supplied on the command line"));
                }
                let kind = match key {
                    Key::BundleCode => Kind::Code,
                    Key::BundleImage => Kind::Image,
                    _ => Kind::Input, // exhaustive-ok: narrowed by outer BundleCode|BundleInput|BundleImage arm
                };
                self.inputs.push((kind, v));
            }
            Key::Preflight => self.preflight = true,
            Key::SizeHints => self.size_hints = true,
            Key::AutoMem => {
                if from != Source::Cli || self.auto_mem.is_some() {
                    return Err(cmd.fail("--auto-mem must be supplied once on the command line"));
                }
                let floor = grammar::memory_mb(&v)
                    .ok()
                    .filter(|m| *m > 0)
                    .ok_or_else(|| cmd.fail("--auto-mem needs a positive memory floor"))?;
                self.auto_mem = Some(floor);
            }
            Key::SaveAndYield => self.save_and_yield = true,
            Key::Movable => self.movable = true,
            Key::StallAfter => {
                self.stall_after = Some(
                    grammar::duration(&v)
                        .map_err(|_| cmd.fail("invalid --stall-after duration"))?,
                );
            }
            Key::Scope => self.scope = Some(v).filter(|scope| !scope.is_empty()),
            Key::RaceGroup | Key::CancelLosersOn => {
                if from != Source::Cli {
                    return Err(cmd.fail(
                        "--race-group and --cancel-losers-on are command-line options only",
                    ));
                }
                if key == Key::RaceGroup {
                    if self.race_group.is_some()
                        || v.split('/').any(|s| matches!(s, "." | ".."))
                        || purr_core::scope::check(&agent::within(&v)).is_err()
                    {
                        return Err(cmd.fail("--race-group requires one valid relative scope name"));
                    }
                    self.race_group = Some(v);
                } else {
                    if self.cancel_losers_on.is_some() {
                        return Err(
                            cmd.fail("supply --cancel-losers-on once, joining tests with ':'")
                        );
                    }
                    self.cancel_losers_on = Some(if v == "pass" {
                        purr_core::scope::Race::FirstSuccess
                    } else {
                        agent::winning_rule(std::iter::once(v.as_str()))
                            .map_err(|_| cmd.fail("--cancel-losers-on requires pass or 1 to 32 valid NAME.OP.VALUE conditions"))?
                    });
                }
            }
            Key::GiveUp => {
                let span = grammar::exact(&v).map_err(|_| cmd.usage("Invalid --wait value"))?;
                self.give_up = Some(span);
            }
            Key::Tail => {
                let bytes = grammar::bytes(&v).and_then(|n| u32::try_from(n).ok());
                let bytes = bytes.filter(|bytes| *bytes <= LONGEST_TAIL);
                self.tail = Some(bytes.ok_or_else(|| cmd.usage("Invalid --tail value"))?);
            }
            Key::Hook(name) => {
                if !v.eq_ignore_ascii_case("none") {
                    return Err(cmd.refuse(name));
                }
            }
            Key::HcaBind => {
                let value = v.to_ascii_lowercase();
                if !matches!(value.as_str(), "none" | "closest" | "verbose,closest") {
                    return Err(
                        cmd.usage("Invalid --hca-bind (use closest, verbose,closest or none)")
                    );
                }
                self.var("PURR_HCA_BIND", &value);
            }
            Key::GpuBind | Key::TresBind => {
                let value = v.to_ascii_lowercase();
                let value = if key == Key::GpuBind {
                    format!("gres/gpu:{value}")
                } else {
                    value
                };
                let mut gpu = false;
                for item in value.split('+') {
                    if let Some(how) = item.strip_prefix("gres/gpu:") {
                        if gpu || Gpu::parse(how).is_none() {
                            return Err(cmd.usage("Invalid GPU binding specification"));
                        }
                        gpu = true;
                    } else if !item.ends_with(":none") && item != "none" {
                        self.note("tres-bind", from);
                    }
                }
                self.var("SLURM_TRES_BIND", &value);
            }
            Key::MemBind => {
                let value = v.to_ascii_lowercase();
                if value == "help" && from != Source::Env {
                    print(
                        "Memory bind options: [quiet|verbose,][prefer,]none|local|rank|map_mem:<list>|mask_mem:<list>",
                    );
                    return Err(Halt(0));
                }
                if Memory::parse(&value).is_none() {
                    return Err(cmd.usage("Invalid --mem-bind specification"));
                }
                self.var("SLURM_MEM_BIND", &value);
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
