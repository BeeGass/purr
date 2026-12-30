//! The options of `sbatch`, `srun` and `salloc`: one table for the three commands, and the
//! environment variables that stand for options.
//!
//! An option of Slurm that has no counterpart is either a [`Key::Note`], which is accepted and
//! reported because it only tunes or decorates, or a [`Key::Refuse`], because without it
//! something else would run, or with other resources.

use super::{Cmd, Halt, plugins};
use crate::opts::{Item, Opt, Order, Reader, Takes, flag, maybe, value};

/// Which commands take an option: `sbatch`, `srun`, `salloc` and `purr agent run`, which
/// also takes all of `sbatch`'s but `--wait`.
const B: u8 = 1;
const R: u8 = 2;
const A: u8 = 4;
const N: u8 = 8;
const ALL: u8 = B | R | A;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Key {
    Account,
    Qos,
    Array,
    Bundle,
    BundleCode,
    BundleInput,
    BundleImage,
    Preflight,
    AutoMem,
    SizeHints,
    SaveAndYield,
    Movable,
    StallAfter,
    Cache,
    CacheContext,
    Bcast,
    BroadcastGlob,
    BcastExclude,
    Begin,
    Bell,
    BurstBuffer,
    BurstBufferFile,
    Chdir,
    Clusters,
    Comment,
    Constraint,
    Container,
    ContainerId,
    CoresPerSocket,
    CoreSpec,
    ThreadSpec,
    ExtraNodeInfo,
    MinCpus,
    SocketsPerNode,
    Tmp,
    Contiguous,
    CpuBind,
    CpusPerGpu,
    CpusPerTask,
    Deadline,
    Dependency,
    DisableStatus,
    Error,
    Exact,
    Exclude,
    Exclusive,
    Export,
    ExportFile,
    ExternalLauncher,
    GetUserEnv,
    GiveUp,
    GpuBind,
    HcaBind,
    Gpus,
    GpusPerNode,
    GpusPerSocket,
    GpusPerTask,
    Gres,
    Help,
    Hint,
    Hold,
    IgnorePbs,
    Immediate,
    IndexedLogs,
    Input,
    IoMibps,
    JobId,
    /// `--key`.
    Idempotency,
    JobLabel,
    JobName,
    KillCommand,
    KillOnBadExit,
    KillOnInvalidDep,
    Label,
    Licenses,
    MailType,
    MailUser,
    Mem,
    MemBind,
    MemPerCpu,
    MemPerGpu,
    Mpi,
    MultiProg,
    NetworkMbps,
    MetadataOps,
    NvmeMib,
    Dataset,
    Domains,
    GpuSharing,
    Nice,
    NoBell,
    NoRequeue,
    Nodefile,
    Nodelist,
    Nodes,
    Ntasks,
    NtasksPerCore,
    NtasksPerGpu,
    NtasksPerNode,
    NtasksPerSocket,
    OpenMode,
    Output,
    Overcommit,
    Overlap,
    Parsable,
    Partition,
    HardwareProfile,
    Tenant,
    BatchUid,
    BatchGid,
    PowerWatts,
    Prefer,
    Propagate,
    Pty,
    Quiet,
    QuitOnInterrupt,
    Relative,
    Requeue,
    Reservation,
    Segment,
    Scope,
    RaceGroup,
    CancelLosersOn,
    SendLibs,
    SpreadJob,
    Switches,
    Signal,
    Tail,
    TaskEpilog,
    TaskProlog,
    TestOnly,
    Quote,
    QuoteJson,
    Spot,
    MaxCredits,
    ThreadsPerCore,
    Throwaway,
    Time,
    TimeMin,
    TresBind,
    TresPerTask,
    Unbuffered,
    Verbose,
    Version,
    Wait,
    WaitTime,
    Wckey,
    Wrap,
    /// `--prolog` and `--epilog`: only `none` can be honoured.
    Hook(&'static str),
    /// Tunes or decorates: accepted and reported as ignored.
    Note(&'static str),
    /// Would change what runs or what it may use.
    Refuse(&'static str),
    /// One that a plugin of the site adds, by its place among them.
    Plugin(u16),
}

use Key::{Note, Refuse};

#[rustfmt::skip]
const TABLE: &[(Opt<Key>, u8)] = &[
    (value("account", Some('A'), Key::Account), ALL),
    (value("acctg-freq", None, Note("acctg-freq")), ALL),
    (value("array", Some('a'), Key::Array), B),
    (value("batch", None, Note("batch")), B),
    (value("bb", None, Key::BurstBuffer), ALL),
    (value("bbf", None, Key::BurstBufferFile), ALL),
    (maybe("bcast", None, Key::Bcast), R),
    (flag("glob", None, Key::BroadcastGlob).own(), R),
    (value("bcast-exclude", None, Key::BcastExclude), R),
    (value("begin", Some('b'), Key::Begin), ALL),
    (flag("bell", None, Key::Bell), A),
    (value("chdir", Some('D'), Key::Chdir), ALL),
    (value("cluster-constraint", None, Refuse("cluster-constraint")), ALL),
    (value("clusters", Some('M'), Key::Clusters), ALL),
    (value("comment", None, Key::Comment), ALL),
    (maybe("compress", None, Note("compress")), R),
    (flag("consolidate-segments", None, Note("consolidate-segments")), ALL),
    (value("constraint", Some('C'), Key::Constraint), ALL),
    (maybe("container", None, Key::Container), ALL),
    (value("container-id", None, Key::ContainerId), ALL),
    (flag("contiguous", None, Key::Contiguous), ALL),
    (value("core-spec", Some('S'), Key::CoreSpec), ALL),
    (value("cores-per-socket", None, Key::CoresPerSocket), ALL),
    (value("cpu-bind", None, Key::CpuBind), R),
    (value("cpu-freq", None, Note("cpu-freq")), ALL),
    (value("cpus-per-gpu", None, Key::CpusPerGpu), ALL),
    (value("cpus-per-task", Some('c'), Key::CpusPerTask), ALL),
    (value("deadline", None, Key::Deadline), ALL),
    (value("delay-boot", None, Note("delay-boot")), ALL),
    (value("dependency", Some('d'), Key::Dependency), ALL),
    (flag("disable-status", Some('X'), Key::DisableStatus), R),
    (value("distribution", Some('m'), Note("distribution")), ALL),
    (value("epilog", None, Key::Hook("epilog")), R),
    (value("error", Some('e'), Key::Error), B | R),
    (flag("exact", None, Key::Exact), R),
    (value("exclude", Some('x'), Key::Exclude), ALL),
    (maybe("exclusive", None, Key::Exclusive), ALL),
    (value("export", None, Key::Export), B | R),
    (value("export-file", None, Key::ExportFile), B),
    (flag("external-launcher", None, Key::ExternalLauncher), R),
    (value("extra", None, Note("extra")), ALL),
    (value("extra-node-info", Some('B'), Key::ExtraNodeInfo), ALL),
    (maybe("get-user-env", None, Key::GetUserEnv), B),
    (value("gid", None, Key::BatchGid), B),
    (value("gpu-bind", None, Key::GpuBind), ALL),
    (value("gpu-freq", None, Note("gpu-freq")), ALL),
    (value("gpus", Some('G'), Key::Gpus), ALL),
    (value("gpus-per-node", None, Key::GpusPerNode), ALL),
    (value("gpus-per-socket", None, Key::GpusPerSocket), ALL),
    (value("gpus-per-task", None, Key::GpusPerTask), ALL),
    (value("gres", None, Key::Gres), ALL),
    (value("gres-flags", None, Note("gres-flags")), ALL),
    (flag("help", Some('h'), Key::Help), ALL),
    (value("het-group", None, Refuse("het-group")), R),
    (value("hint", None, Key::Hint), ALL),
    (flag("hold", Some('H'), Key::Hold), ALL),
    (flag("ignore-pbs", None, Key::IgnorePbs), B),
    (maybe("immediate", Some('I'), Key::Immediate), R | A),
    (value("input", Some('i'), Key::Input), B | R),
    (value("job-name", Some('J'), Key::JobName), ALL),
    (value("jobid", None, Key::JobId), R),
    (maybe("kill-command", Some('K'), Key::KillCommand), A),
    (maybe("kill-on-bad-exit", Some('K'), Key::KillOnBadExit), R),
    (value("kill-on-invalid-dep", None, Key::KillOnInvalidDep), B),
    (flag("label", Some('l'), Key::Label), R),
    (value("licenses", Some('L'), Key::Licenses), ALL),
    (value("mail-type", None, Key::MailType), ALL),
    (value("mail-user", None, Key::MailUser), ALL),
    (value("mcs-label", None, Note("mcs-label")), ALL),
    (value("mem", None, Key::Mem), ALL),
    (value("mem-bind", None, Key::MemBind), ALL),
    (value("mem-per-cpu", None, Key::MemPerCpu), ALL),
    (value("mem-per-gpu", None, Key::MemPerGpu), ALL),
    (value("mincpus", None, Key::MinCpus), ALL),
    (value("mpi", None, Key::Mpi), R),
    (value("msg-timeout", None, Note("msg-timeout")), R),
    (flag("multi-prog", None, Key::MultiProg), R),
    (value("network", None, Note("network")), ALL),
    (maybe("nice", None, Key::Nice), ALL),
    (flag("no-allocate", Some('Z'), Refuse("no-allocate")), R),
    (flag("no-bell", None, Key::NoBell), A),
    (maybe("no-kill", Some('k'), Note("no-kill")), ALL),
    (flag("no-requeue", None, Key::NoRequeue), B),
    (flag("no-shell", None, Refuse("no-shell")), A),
    (value("nodefile", Some('F'), Key::Nodefile), ALL),
    (value("nodelist", Some('w'), Key::Nodelist), ALL),
    (value("nodes", Some('N'), Key::Nodes), ALL),
    (value("ntasks", Some('n'), Key::Ntasks), ALL),
    (value("ntasks-per-core", None, Key::NtasksPerCore), ALL),
    (value("ntasks-per-gpu", None, Key::NtasksPerGpu), ALL),
    (value("ntasks-per-node", None, Key::NtasksPerNode), ALL),
    (value("ntasks-per-socket", None, Key::NtasksPerSocket), ALL),
    (maybe("oom-kill-step", None, Note("oom-kill-step")), ALL),
    (value("open-mode", None, Key::OpenMode), B | R),
    (value("output", Some('o'), Key::Output), B | R),
    (flag("overcommit", Some('O'), Key::Overcommit), ALL),
    (flag("overlap", None, Key::Overlap), R),
    (flag("oversubscribe", Some('s'), Note("oversubscribe")), ALL),
    (flag("parsable", None, Key::Parsable), B),
    (value("partition", Some('p'), Key::Partition), ALL),
    (value("prefer", None, Key::Prefer), ALL),
    (flag("preserve-env", Some('E'), Note("preserve-env")), R),
    (value("priority", None, Note("priority")), ALL),
    (value("profile", None, Note("profile")), ALL),
    (value("prolog", None, Key::Hook("prolog")), R),
    (maybe("propagate", None, Key::Propagate), B | R),
    (maybe("pty", None, Key::Pty), R),
    (value("qos", Some('q'), Key::Qos), ALL),
    (flag("quiet", Some('Q'), Key::Quiet), ALL),
    (flag("quit-on-interrupt", None, Key::QuitOnInterrupt), R),
    (flag("reboot", None, Note("reboot")), ALL),
    (value("relative", Some('r'), Key::Relative), R),
    (maybe("requeue", None, Key::Requeue), B),
    (value("reservation", None, Key::Reservation), ALL),
    (value("resources", None, Refuse("resources")), ALL),
    (maybe("resv-ports", None, Refuse("resv-ports")), ALL),
    (value("segment", None, Key::Segment), ALL),
    (maybe("send-libs", None, Key::SendLibs), R),
    (value("signal", None, Key::Signal), ALL),
    (value("slurmd-debug", None, Note("slurmd-debug")), R),
    (value("sockets-per-node", None, Key::SocketsPerNode), ALL),
    (flag("spread-job", None, Key::SpreadJob), ALL),
    (flag("spread-segments", None, Note("spread-segments")), ALL),
    (flag("stepmgr", None, Note("stepmgr")), ALL),
    (value("switches", None, Key::Switches), ALL),
    (value("task-epilog", None, Key::TaskEpilog), R),
    (value("task-prolog", None, Key::TaskProlog), R),
    (flag("test-only", None, Key::TestOnly), B | R),
    (value("thread-spec", None, Key::ThreadSpec), ALL),
    (value("threads", Some('T'), Note("threads")), R),
    (value("threads-per-core", None, Key::ThreadsPerCore), ALL),
    (value("time", Some('t'), Key::Time), ALL),
    (value("time-min", None, Key::TimeMin), ALL),
    (value("tmp", None, Key::Tmp), ALL),
    (value("tres-bind", None, Key::TresBind), ALL),
    (value("tres-per-task", None, Key::TresPerTask), ALL),
    (value("treewidth", None, Note("treewidth")), R),
    (value("uid", None, Key::BatchUid), B),
    (value("user", None, Key::BatchUid), B),
    (flag("unbuffered", Some('u'), Key::Unbuffered), R),
    (flag("usage", None, Key::Help), ALL),
    (flag("use-min-nodes", None, Note("use-min-nodes")), ALL),
    (flag("verbose", Some('v'), Key::Verbose), ALL),
    (flag("version", Some('V'), Key::Version), ALL),
    (flag("wait", Some('W'), Key::Wait), B),
    (value("wait", Some('W'), Key::WaitTime), R),
    (value("wait-all-nodes", None, Note("wait-all-nodes")), B | A),
    (flag("wait-for-children", None, Note("wait-for-children")), R),
    (value("wckey", None, Key::Wckey), ALL),
    (value("wrap", None, Key::Wrap), B),
    (maybe("x11", None, Refuse("x11")), R | A),
    // Only purr has these.
    (flag("indexed-logs", None, Key::IndexedLogs).own(), R | B),
    (flag("quote", None, Key::Quote).own(), B),
    (flag("json", None, Key::QuoteJson).own(), B),
    (flag("spot", None, Key::Spot).own(), ALL),
    (value("max-credits", None, Key::MaxCredits).own(), ALL),
    (value("hca-bind", None, Key::HcaBind).own(), ALL),
    (value("power-watts", None, Key::PowerWatts).own(), ALL),
    (value("hardware-profile", None, Key::HardwareProfile).own(), ALL),
    (value("tenant", None, Key::Tenant).own(), ALL),
    (value("io-mibps", None, Key::IoMibps).own(), ALL),
    (value("network-mbps", None, Key::NetworkMbps).own(), ALL),
    (value("metadata-ops", None, Key::MetadataOps).own(), ALL),
    (value("nvme-mib", None, Key::NvmeMib).own(), ALL),
    (value("dataset", None, Key::Dataset).own(), ALL),
    (value("domains", None, Key::Domains).own(), ALL),
    (value("gpu-sharing",None,Key::GpuSharing).own(),ALL),
    (value("key", None, Key::Idempotency).own(), B),
    (flag("bundle", None, Key::Bundle).own(), B),
    (value("bundle-code", None, Key::BundleCode).own(), B),
    (value("bundle-input", None, Key::BundleInput).own(), B),
    (value("bundle-image", None, Key::BundleImage).own(), B),
    (flag("preflight", None, Key::Preflight).own(), ALL),
    (flag("size-hints", None, Key::SizeHints).own(), B),
    (value("auto-mem", None, Key::AutoMem).own(), B),
    (flag("save-and-yield", None, Key::SaveAndYield).own(), B),
    (flag("movable", None, Key::Movable).own(), B),
    (value("stall-after", None, Key::StallAfter).own(), B),
    (value("label", None, Key::JobLabel).own(), B),
    (value("scope", None, Key::Scope).own(), B),
    (value("race-group", None, Key::RaceGroup).own(), B),
    (value("cancel-losers-on", None, Key::CancelLosersOn).own(), B),
    (flag("throwaway", None, Key::Throwaway).own(), B),
    (flag("pool-sandbox", None, Key::Throwaway).own(), R),
    (value("tail", None, Key::Tail).own(), N),
    (value("cache", None, Key::Cache).own(), N),
    (value("cache-context", None, Key::CacheContext).own(), N),
    (value("wait", None, Key::GiveUp).own(), N),
];

// The variables each command reads: what follows the prefix, and the option it stands for
// where the two differ. Later lists override earlier ones.
const SBATCH_ENV: &str = "ACCOUNT ACCTG_FREQ ARRAY_INX=array BATCH BURST_BUFFER=bb CLUSTERS \
    CONSTRAINT CONTAINER CONTAINER_ID CORE_SPEC CPUS_PER_GPU CPU_FREQ_REQ=cpu-freq DELAY_BOOT \
    DISTRIBUTION ERROR EXCLUSIVE EXPORT GET_USER_ENV GPUS GPUS_PER_NODE GPUS_PER_SOCKET \
    GPUS_PER_TASK GPU_BIND GPU_FREQ GRES GRES_FLAGS HINT IGNORE_PBS INPUT JOB_NAME MEM_BIND \
    MEM_PER_CPU MEM_PER_GPU MEM_PER_NODE=mem NETWORK NO_KILL NO_REQUEUE NTASKS_PER_GPU NTASKS_PER_SOCKET SOCKETS_PER_NODE OPEN_MODE OUTPUT \
    OVERCOMMIT PARTITION PROFILE QOS REQUEUE REQ_SWITCH=switches RESERVATION \
    SEGMENT_SIZE=segment SIGNAL SPREAD_JOB SPREAD_SEGMENTS THREADS_PER_CORE THREAD_SPEC \
    TIMELIMIT=time TRES_BIND TRES_PER_TASK USE_MIN_NODES WAIT WAIT_ALL_NODES WCKEY";
const SRUN_ENV: &str = "ACCOUNT ACCTG_FREQ BCAST BCAST_EXCLUDE BURST_BUFFER=bb CLUSTERS \
    COMPRESS CONSTRAINT CORE_SPEC CPUS_PER_GPU CPUS_PER_TASK CPU_BIND CPU_FREQ_REQ=cpu-freq \
    DELAY_BOOT DEPENDENCY DISABLE_STATUS DISTRIBUTION EPILOG EXACT EXCLUSIVE EXPORT_ENV=export \
    GPUS GPUS_PER_NODE GPUS_PER_SOCKET GPUS_PER_TASK GPU_BIND GPU_FREQ GRES GRES_FLAGS HINT \
    IMMEDIATE JOBID=jobid JOB_ID=jobid JOB_NAME NNODES=nodes JOB_NUM_NODES=nodes \
    KILL_BAD_EXIT=kill-on-bad-exit LABELIO=label MEM_BIND MEM_PER_CPU MEM_PER_GPU \
    MEM_PER_NODE=mem MPI_TYPE=mpi NETWORK NO_KILL NPROCS=ntasks NTASKS NTASKS_PER_CORE \
    NTASKS_PER_GPU NTASKS_PER_NODE NTASKS_PER_SOCKET OOMKILLSTEP=oom-kill-step OPEN_MODE \
    OVERCOMMIT OVERLAP PARTITION PROFILE PROLOG QOS REMOTE_CWD=chdir REQ_SWITCH=switches RESERVATION RESV_PORTS \
    SEND_LIBS SIGNAL SPREAD_JOB STEP_GRES=gres TASK_EPILOG TASK_PROLOG THREADS THREADS_PER_CORE \
    THREAD_SPEC TIMELIMIT=time TRES_BIND TRES_PER_TASK UNBUFFEREDIO=unbuffered USE_MIN_NODES \
    WAIT WCKEY WORKING_DIR=chdir";
const SRUN_OWN_ENV: &str = "CONTAINER CONTAINER_ID ERROR EXPORT_ENV=export INPUT OUTPUT \
    SEGMENT_SIZE=segment";
const SALLOC_ENV: &str = "ACCOUNT ACCTG_FREQ BELL BURST_BUFFER=bb CLUSTERS CONSTRAINT CONTAINER \
    CONTAINER_ID CORE_SPEC CPUS_PER_GPU CPU_FREQ_REQ=cpu-freq DELAY_BOOT EXCLUSIVE GPUS \
    GPUS_PER_NODE GPUS_PER_SOCKET GPUS_PER_TASK GPU_BIND GPU_FREQ GRES GRES_FLAGS HINT IMMEDIATE \
    KILL_CMD=kill-command MEM_BIND MEM_PER_CPU MEM_PER_GPU MEM_PER_NODE=mem NETWORK NO_BELL NTASKS_PER_GPU NTASKS_PER_SOCKET SOCKETS_PER_NODE \
    NO_KILL OVERCOMMIT PARTITION PROFILE QOS REQ_SWITCH=switches RESERVATION SEGMENT_SIZE=segment SIGNAL SPREAD_JOB \
    SPREAD_SEGMENTS THREADS_PER_CORE THREAD_SPEC TIMELIMIT=time TRES_BIND TRES_PER_TASK \
    USE_MIN_NODES WAIT_ALL_NODES WCKEY";

pub(super) fn table(cmd: Cmd) -> Vec<Opt<Key>> {
    let (run, takes) = match cmd {
        Cmd::AgentRun => (true, B | cmd.bit()),
        Cmd::Sbatch | Cmd::Srun | Cmd::Salloc | Cmd::Run | Cmd::Batch => (false, cmd.bit()),
    };
    // There `--wait` says how long to wait.
    let mine = TABLE
        .iter()
        .filter(|(o, m)| m & takes != 0 && !(run && o.id == Key::Wait));
    let mut all: Vec<Opt<Key>> = mine.map(|(o, _)| *o).collect();
    plugins::add_to(&mut all);
    all
}

/// Whether some command has an option of this name already.
pub(super) fn builtin(name: &str) -> bool {
    TABLE.iter().any(|(o, _)| o.long == name)
}

/// An option as it was written, with its value.
pub(crate) type Given = (Key, Option<String>);

/// Reads a command line into options and operands.
pub(crate) fn read_args(
    cmd: Cmd,
    order: Order,
    args: impl IntoIterator<Item = String>,
) -> Result<(Vec<Given>, Vec<String>), Halt> {
    let table = table(cmd);
    let (mut options, mut operands) = (Vec::new(), Vec::new());
    for item in Reader::new(&table, order, args) {
        match item.map_err(|mistake| cmd.getopt(&mistake))? {
            Item::Opt(Key::Container, None) => {
                return Err(cmd.usage("use --container=PATH with an absolute bundle directory"));
            }
            Item::Opt(key, value) => options.push((key, value)),
            // To Slurm this begins the second of two requests, wherever it stands.
            Item::Operand(word) if word == ":" && cmd != Cmd::AgentRun => {
                let why =
                    "Heterogeneous jobs (\":\" between two requests) are not supported by purr";
                return Err(cmd.fail(why));
            }
            Item::Operand(word) => operands.push(word),
        }
    }
    Ok((options, operands))
}

/// The options that environment variables stand for.
pub(crate) fn read_env(cmd: Cmd, var: impl Fn(&str) -> Option<String>) -> Vec<Given> {
    let lists: &[(&str, &str)] = match cmd {
        // Slurm's order: `SLURM_CLUSTERS` wins over the command's own variable.
        Cmd::Sbatch | Cmd::Batch | Cmd::AgentRun => &[
            ("SLURM_", "HINT"),
            ("SLURM_", "WCKEY"),
            ("SBATCH_", SBATCH_ENV),
            ("SLURM_", "CLUSTERS"),
        ],
        Cmd::Srun | Cmd::Run => &[("SLURM_", SRUN_ENV), ("SRUN_", SRUN_OWN_ENV)],
        Cmd::Salloc => &[
            ("SLURM_", "HINT"),
            ("SALLOC_", SALLOC_ENV),
            ("SLURM_", "CLUSTERS"),
        ],
    };
    let table = table(cmd);
    let mut out = Vec::new();
    for (prefix, list) in lists {
        for entry in list.split_ascii_whitespace() {
            let (suffix, long) = entry.split_once('=').unwrap_or((entry, ""));
            let Some(text) = var(&format!("{prefix}{suffix}")) else {
                continue;
            };
            let long = if long.is_empty() {
                suffix.to_ascii_lowercase().replace('_', "-")
            } else {
                long.to_owned()
            };
            let Some(opt) = table.iter().find(|o| o.long == long) else {
                continue;
            };
            // A variable switches a flag on if it is empty, "yes" or a number other than zero.
            let on = text.is_empty() || text == "yes" || text.parse::<i64>().is_ok_and(|n| n != 0);
            match opt.takes {
                Takes::Nothing if on => out.push((opt.id, None)),
                Takes::Nothing => {}
                Takes::Value => out.push((opt.id, Some(text))),
                Takes::Maybe => out.push((opt.id, Some(text).filter(|t| !t.is_empty()))),
            }
        }
    }
    // A new job takes none from the job that it is submitted in: those are that job's.
    if let Some(value) = var("PURR_HCA_BIND") {
        out.push((Key::HcaBind, Some(value)));
    }
    if matches!(cmd, Cmd::Srun | Cmd::Run) || var("SLURM_JOB_ID").is_none() {
        plugins::from_env(&var, &mut out);
    }
    out
}

/// The options a command acts on, for `--help`.
pub(crate) fn offered(cmd: Cmd) -> Vec<Opt<Key>> {
    let acted = |o: &Opt<Key>| !matches!(o.id, Note(_) | Refuse(_));
    let listed = |o: &Opt<Key>| {
        !o.own
            || cmd == Cmd::AgentRun
            || matches!(
                o.id,
                Key::PowerWatts
                    | Key::IoMibps
                    | Key::NetworkMbps
                    | Key::HcaBind
                    | Key::GpuSharing
                    | Key::MetadataOps
                    | Key::NvmeMib
                    | Key::Dataset
                    | Key::Domains
                    | Key::HardwareProfile
                    | Key::Tenant
                    | Key::RaceGroup
                    | Key::CancelLosersOn
                    | Key::Quote
                    | Key::QuoteJson
                    | Key::Spot
                    | Key::MaxCredits
            )
    };
    let mut all = table(cmd);
    all.retain(|o| acted(o) && listed(o));
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oci_requires_attached_path_and_reads_command_specific_variables() {
        for (cmd, prefix) in [
            (Cmd::Sbatch, "SBATCH"),
            (Cmd::Srun, "SRUN"),
            (Cmd::Salloc, "SALLOC"),
        ] {
            let list = read_env(cmd, |name| {
                if name == format!("{prefix}_CONTAINER") {
                    Some("/images/example".into())
                } else if name == format!("{prefix}_CONTAINER_ID") {
                    Some("run-1".into())
                } else {
                    None
                }
            });
            assert!(list.contains(&(Key::Container, Some("/images/example".into()))));
            assert!(list.contains(&(Key::ContainerId, Some("run-1".into()))));
            let args = ["--container", "/image", "test"].map(str::to_owned);
            assert!(read_args(cmd, Order::OptionsFirst, args).is_err());
            let args = ["--container=/image", "test"].map(str::to_owned);
            let (options, rest) = read_args(cmd, Order::OptionsFirst, args).unwrap();
            assert_eq!(options, [(Key::Container, Some("/image".into()))]);
            assert_eq!(rest, ["test"]);
        }
    }

    #[test]
    fn every_variable_names_an_option_of_its_command() {
        for (cmd, lists) in [
            (Cmd::Sbatch, &[SBATCH_ENV][..]),
            (Cmd::Srun, &[SRUN_ENV, SRUN_OWN_ENV][..]),
            (Cmd::Salloc, &[SALLOC_ENV][..]),
        ] {
            let table = table(cmd);
            for entry in lists.iter().flat_map(|l| l.split_ascii_whitespace()) {
                let (suffix, long) = entry.split_once('=').unwrap_or((entry, ""));
                let derived = suffix.to_ascii_lowercase().replace('_', "-");
                let long = if long.is_empty() { &derived } else { long };
                assert!(table.iter().any(|o| o.long == long), "{cmd:?} {entry}");
            }
        }
    }

    #[test]
    fn a_second_request_is_refused_and_not_passed_to_the_command() {
        for cmd in [Cmd::Sbatch, Cmd::Srun, Cmd::Salloc] {
            let read = |line: &str| {
                let args = line.split_whitespace().map(str::to_owned);
                read_args(cmd, Order::OptionsFirst, args)
            };
            assert!(read("-c1 a : -c2 b").is_err(), "{cmd:?}");
            assert!(read("-c1 a :b c:").is_ok(), "{cmd:?}");
        }
    }

    #[test]
    fn no_command_has_a_name_twice() {
        for cmd in [Cmd::Sbatch, Cmd::Srun, Cmd::Salloc, Cmd::AgentRun] {
            let table = table(cmd);
            for (i, a) in table.iter().enumerate() {
                for b in &table[i + 1..] {
                    assert_ne!(a.long, b.long, "{cmd:?}");
                    assert!(
                        a.short.is_none() || a.short != b.short,
                        "{cmd:?} {}",
                        a.long
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod own_options {
    use super::*;
    use crate::launch::{Settings, Source};
    use purr_core::time::Span;

    fn read(cmd: Cmd, line: &str) -> Result<Settings, Halt> {
        let args = line.split_whitespace().map(str::to_owned);
        let (given, _) = read_args(cmd, Order::OptionsFirst, args)?;
        let mut set = Settings::default();
        set.apply_all(cmd, Source::Cli, &given)?;
        Ok(set)
    }

    #[test]
    fn an_invalid_allocation_never_falls_back_to_a_different_job() {
        for bad in ["x", "0", "4294967296", "12_junk", "12_4", "12.1", "+12"] {
            assert!(
                read(Cmd::Srun, &format!("--jobid={bad} true")).is_err(),
                "{bad}"
            );
        }
        let ok = read(Cmd::Srun, "--jobid=12 true").unwrap();
        assert_eq!(ok.job_id, Some(purr_core::ids::JobId(12)));
    }

    #[test]
    fn hardware_profiles_are_names_and_never_executable_paths() {
        for cmd in [Cmd::Srun, Cmd::Sbatch, Cmd::Salloc, Cmd::AgentRun] {
            let set = read(cmd, "--hardware-profile=gpu-2x").unwrap();
            assert_eq!(
                set.extras().unwrap().hardware_profile.as_deref(),
                Some("gpu-2x")
            );
            for value in ["", ".", "../driver", "name,args", "/path", "a=b"] {
                assert!(read(cmd, &format!("--hardware-profile={value}")).is_err());
            }
        }
    }

    #[test]
    fn packing_needs_a_named_workload_and_is_never_an_environment_default() {
        for cmd in [Cmd::Srun, Cmd::Sbatch, Cmd::Salloc, Cmd::AgentRun] {
            for class in ["inference", "dev", "eval", "backfill"] {
                let set = read(cmd, &format!("--gpu-sharing={class} --gpus=1")).unwrap();
                assert_eq!(
                    set.extras().unwrap().gpu_sharing.unwrap().class.name(),
                    class
                );
            }
            for bad in [
                "--gpu-sharing=training",
                "--gpu-sharing=auto",
                "--gpu-sharing=yes",
                "--gpu-shar=eval",
            ] {
                assert!(read(cmd, bad).is_err(), "{cmd:?} {bad}");
            }
            let values = read_env(cmd, |name| {
                name.ends_with("GPU_SHARING").then(|| "eval".into())
            });
            assert!(!values.iter().any(|given| given.0 == Key::GpuSharing));
        }
    }

    #[test]
    fn capacity_is_a_positive_u32_and_requires_the_full_option_name() {
        let args = "-N3 -n6 --power-watts=160 --io-mibps=20 --network-mbps=4294967295";
        for cmd in [Cmd::Srun, Cmd::Sbatch, Cmd::Salloc, Cmd::AgentRun] {
            let set = read(cmd, args).unwrap();
            let demand = set.extras().unwrap().budget;
            assert_eq!(
                (demand.watts, demand.io_mibps, demand.network_mbps),
                (160, 20, u32::MAX)
            );
            let set = read(
                cmd,
                "--power-watts=.2505kW --io-mibps=1.5GiB/s --network-mbps=1.5Gbps",
            )
            .unwrap();
            let d = set.extras().unwrap().budget;
            assert_eq!((d.watts, d.io_mibps, d.network_mbps), (251, 1536, 1500));
            for name in ["power-watts", "io-mibps", "network-mbps"] {
                assert!(offered(cmd).iter().any(|o| o.long == name));
                for bad in ["", "0", "-1", "1.5", "4294967296", "4G"] {
                    assert!(
                        read(cmd, &format!("--{name}={bad}")).is_err(),
                        "{cmd:?} {name} {bad}"
                    );
                }
            }
        }
        assert!(read(Cmd::Sbatch, "--power-w=2").is_err());
        assert!(read(Cmd::Srun, "").unwrap().extras().is_none());
    }

    #[test]
    fn hca_binding_is_opt_in_and_invalid_policy_is_refused() {
        for cmd in [Cmd::Sbatch, Cmd::Srun, Cmd::Salloc, Cmd::AgentRun] {
            assert!(offered(cmd).iter().any(|o| o.long == "hca-bind"));
            assert!(!read(cmd, "").unwrap().vars.contains_key("PURR_HCA_BIND"));
            for value in ["closest", "verbose,closest", "none"] {
                let s = read(cmd, &format!("--hca-bind={value}")).unwrap();
                assert_eq!(s.vars["PURR_HCA_BIND"], value);
            }
            for bad in ["", "all", "closest,none", "unknown"] {
                assert!(read(cmd, &format!("--hca-bind={bad}")).is_err());
            }
        }
    }

    #[test]
    fn specialization_is_exclusive_and_honours_precedence_including_zero() {
        use purr_core::specialization::Request;
        for cmd in [Cmd::Srun, Cmd::Sbatch, Cmd::Salloc, Cmd::AgentRun] {
            for (arg, expected) in [
                ("-S0", Request::Cores(0)),
                ("--core-spec=7", Request::Cores(7)),
                ("--thread-spec=4", Request::Threads(4)),
            ] {
                let set = read(cmd, arg).unwrap();
                assert!(set.exclusive);
                assert_eq!(set.extras().unwrap().specialization, Some(expected));
            }
            for bad in [
                "--thread-spec=-1",
                "-S1 --thread-spec=2",
                "--core-spec=4294967296",
            ] {
                assert!(read(cmd, bad).is_err(), "{cmd:?} {bad}");
            }
            let mut set = Settings::default();
            set.apply_all(cmd, Source::Env, &[(Key::ThreadSpec, Some("3".into()))])
                .unwrap();
            set.apply_all(cmd, Source::Cli, &[(Key::CoreSpec, Some("2".into()))])
                .unwrap();
            assert_eq!(
                set.extras().unwrap().specialization,
                Some(Request::Cores(2))
            );
        }
    }

    #[test]
    fn socket_counts_normalize_gres_and_disable_implicit_b_tasks() {
        for cmd in [Cmd::Srun, Cmd::Sbatch, Cmd::Salloc, Cmd::AgentRun] {
            let resolve = |s| {
                let mut set = read(cmd, s)?;
                set.gpu_counts(cmd)?;
                Ok::<_, Halt>(set)
            };
            let set =
                resolve("-N1 -B2:8:2 --ntasks-per-socket=2 --gpus-per-socket=a:2,b:1 --mincpus=5")
                    .unwrap();
            assert_eq!(set.ntasks, None);
            assert_eq!(set.min_cpus, 5);
            let socket = set.extras().unwrap().socket.unwrap();
            assert_eq!((socket.tasks, socket.gpu_sockets), (2, 2));
            assert_eq!(
                set.gres().iter().map(|g| g.count).collect::<Vec<_>>(),
                [4, 2]
            );
            assert_eq!(set.vars["SLURM_GPUS_PER_SOCKET"], "a:2,b:1");
            for bad in [
                "--ntasks-per-socket=0",
                "--gpus-per-socket=1",
                "--sockets-per-node=2 --gpus-per-socket=0",
                "-B2 --gpus-per-socket=4294967295",
                "-B2 --gpus-per-socket=1 --ntasks-per-gpu=2",
                "-B2 --gpus-per-socket=1 --gpus=2",
                "--ntasks-per-socket=1 --overcommit",
            ] {
                assert!(resolve(bad).is_err(), "{cmd:?} {bad}");
            }
        }
    }

    #[test]
    fn gpu_ratios_infer_devices_or_tasks_and_reject_conflicts() {
        let resolve = |line| {
            let mut set = read(Cmd::Srun, line)?;
            set.gpu_counts(Cmd::Srun)?;
            Ok::<_, Halt>(set)
        };
        let tasks = resolve("-N2 -n12 --ntasks-per-gpu=3").unwrap();
        assert_eq!(tasks.gres()[0].count, 4);
        assert_eq!(tasks.ntasks_per_node, Some(6));
        let gpus = resolve("--gres=gpu:2 --ntasks-per-gpu=3 --gpu-bind=none").unwrap();
        assert_eq!(gpus.ntasks, Some(6));
        assert_eq!(gpus.vars["SLURM_TRES_BIND"], "gres/gpu:none");
        for bad in [
            "--cpus-per-gpu=1 -c2 --gpus=2",
            "--cpus-per-gpu=2",
            "--ntasks-per-gpu=0 -n2",
            "--ntasks-per-gpu=2",
            "--ntasks-per-gpu=2 -N1-2 --gpus=2",
            "--ntasks-per-gpu=2 --ntasks-per-node=2 --gpus=1",
            "--ntasks-per-gpu=2 --gpus-per-task=2 -n2",
            "--ntasks-per-gpu=2 -n2 --gpus=2",
            "--ntasks-per-gpu=4294967295 --gpus=2",
        ] {
            assert!(resolve(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn abbreviations_and_help_are_as_without_them() {
        // `--l` still means `--licenses`, and `--sc` still nothing.
        let args = ["--l=x".to_owned()];
        let (given, _) = read_args(Cmd::Sbatch, Order::OptionsFirst, args).unwrap();
        assert_eq!(given[0].0, Key::Licenses);
        assert!(read(Cmd::Sbatch, "--sc=s").is_err());
        let offers = |cmd| offered(cmd).iter().any(|o| o.long == "key");
        assert!(!offers(Cmd::Sbatch) && offers(Cmd::AgentRun));
    }

    #[test]
    fn they_are_read() {
        let set = read(
            Cmd::Sbatch,
            "--key k --label a=1 --label=b= --label a=2 --throwaway --scope s",
        )
        .unwrap();
        assert_eq!(set.key.as_deref(), Some("k"));
        assert_eq!(
            set.labels,
            [("b".into(), String::new()), ("a".into(), "2".into())]
        );
        assert!(set.throwaway && set.scope.as_deref() == Some("s"));
        for wrong in ["--label=novalue", "--label==x", "--tail=1", "--wait=1"] {
            assert!(read(Cmd::Sbatch, wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn agent_run_waits_as_long_as_it_is_told() {
        let sizes = read(Cmd::AgentRun, "--wait 2h30m --tail 1.5KiB").unwrap();
        assert_eq!(
            (sizes.give_up, sizes.tail),
            (Some(Span::from_secs(9000)), Some(1536))
        );
        let intervals = read(Cmd::Srun, "--wait=1m30s --immediate=1.5m").unwrap();
        assert_eq!(
            (intervals.wait_time, intervals.immediate),
            (Some(90), Some(90))
        );
        let set = read(Cmd::AgentRun, "--wait 90s --tail 32k -c 2").unwrap();
        assert_eq!(set.give_up, Some(Span::from_secs(90)));
        assert_eq!((set.tail, set.cpus_per_task), (Some(32 * 1024), Some(2)));
        assert_eq!(
            read(Cmd::AgentRun, "--wait 2").unwrap().give_up,
            Some(Span::from_mins(2))
        );
        // Its `--wait` is not the one of `sbatch`, whose letter means nothing here.
        assert!(read(Cmd::AgentRun, "-W").is_err());
        for wrong in ["--tail=65k", "--tail=x", "--wait=soon"] {
            assert!(read(Cmd::AgentRun, wrong).is_err(), "{wrong}");
        }
    }
}
