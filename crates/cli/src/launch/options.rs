//! The options of `sbatch`, `srun` and `salloc`: one table for the three commands, and the
//! environment variables that stand for options.
//!
//! An option of Slurm that has no counterpart is either a [`Key::Note`], which is accepted and
//! reported because it only tunes or decorates, or a [`Key::Refuse`], because without it
//! something else would run, or with other resources.

use super::{Cmd, Halt};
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
    Begin,
    Bell,
    Chdir,
    Clusters,
    Comment,
    Constraint,
    CpuBind,
    CpusPerTask,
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
    Gpus,
    GpusPerNode,
    GpusPerTask,
    Gres,
    Help,
    Hint,
    Hold,
    IgnorePbs,
    Immediate,
    Input,
    JobId,
    /// `--key`.
    Idempotency,
    JobLabel,
    JobName,
    KillCommand,
    KillOnBadExit,
    KillOnInvalidDep,
    Label,
    Mem,
    MemPerCpu,
    MemPerGpu,
    Mpi,
    Nice,
    NoBell,
    NoRequeue,
    Nodefile,
    Nodelist,
    Nodes,
    Ntasks,
    NtasksPerCore,
    NtasksPerNode,
    OpenMode,
    Output,
    Overcommit,
    Overlap,
    Parsable,
    Partition,
    Propagate,
    Pty,
    Quiet,
    QuitOnInterrupt,
    Requeue,
    Reservation,
    Scope,
    Signal,
    Tail,
    TestOnly,
    ThreadsPerCore,
    Throwaway,
    Time,
    TresPerTask,
    Unbuffered,
    Verbose,
    Version,
    Wait,
    WaitTime,
    Wrap,
    /// `--prolog` and `--epilog`: only `none` can be honoured.
    Hook(&'static str),
    /// Tunes or decorates: accepted and reported as ignored.
    Note(&'static str),
    /// Would change what runs or what it may use.
    Refuse(&'static str),
}

use Key::{Note, Refuse};

#[rustfmt::skip]
const TABLE: &[(Opt<Key>, u8)] = &[
    (value("account", Some('A'), Key::Account), ALL),
    (value("acctg-freq", None, Note("acctg-freq")), ALL),
    (value("array", Some('a'), Key::Array), B),
    (value("batch", None, Note("batch")), B),
    (value("bb", None, Refuse("bb")), ALL),
    (value("bbf", None, Refuse("bbf")), ALL),
    (maybe("bcast", None, Refuse("bcast")), R),
    (value("bcast-exclude", None, Refuse("bcast-exclude")), R),
    (value("begin", Some('b'), Key::Begin), ALL),
    (flag("bell", None, Key::Bell), A),
    (value("chdir", Some('D'), Key::Chdir), ALL),
    (value("cluster-constraint", None, Refuse("cluster-constraint")), ALL),
    (value("clusters", Some('M'), Key::Clusters), ALL),
    (value("comment", None, Key::Comment), ALL),
    (maybe("compress", None, Note("compress")), R),
    (flag("consolidate-segments", None, Note("consolidate-segments")), ALL),
    (value("constraint", Some('C'), Key::Constraint), ALL),
    (value("container", None, Refuse("container")), ALL),
    (value("container-id", None, Refuse("container-id")), ALL),
    (flag("contiguous", None, Note("contiguous")), ALL),
    (value("core-spec", Some('S'), Refuse("core-spec")), ALL),
    (value("cores-per-socket", None, Refuse("cores-per-socket")), ALL),
    (value("cpu-bind", None, Key::CpuBind), R),
    (value("cpu-freq", None, Note("cpu-freq")), ALL),
    (value("cpus-per-gpu", None, Refuse("cpus-per-gpu")), ALL),
    (value("cpus-per-task", Some('c'), Key::CpusPerTask), ALL),
    (value("deadline", None, Refuse("deadline")), ALL),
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
    (value("extra-node-info", Some('B'), Refuse("extra-node-info")), ALL),
    (maybe("get-user-env", None, Key::GetUserEnv), B),
    (value("gid", None, Refuse("gid")), B),
    (value("gpu-bind", None, Note("gpu-bind")), ALL),
    (value("gpu-freq", None, Note("gpu-freq")), ALL),
    (value("gpus", Some('G'), Key::Gpus), ALL),
    (value("gpus-per-node", None, Key::GpusPerNode), ALL),
    (value("gpus-per-socket", None, Refuse("gpus-per-socket")), ALL),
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
    (value("licenses", Some('L'), Refuse("licenses")), ALL),
    (value("mail-type", None, Note("mail-type")), ALL),
    (value("mail-user", None, Note("mail-user")), ALL),
    (value("mcs-label", None, Note("mcs-label")), ALL),
    (value("mem", None, Key::Mem), ALL),
    (value("mem-bind", None, Note("mem-bind")), ALL),
    (value("mem-per-cpu", None, Key::MemPerCpu), ALL),
    (value("mem-per-gpu", None, Key::MemPerGpu), ALL),
    (value("mincpus", None, Refuse("mincpus")), ALL),
    (value("mpi", None, Key::Mpi), R),
    (value("msg-timeout", None, Note("msg-timeout")), R),
    (flag("multi-prog", None, Refuse("multi-prog")), R),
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
    (value("ntasks-per-gpu", None, Refuse("ntasks-per-gpu")), ALL),
    (value("ntasks-per-node", None, Key::NtasksPerNode), ALL),
    (value("ntasks-per-socket", None, Refuse("ntasks-per-socket")), ALL),
    (maybe("oom-kill-step", None, Note("oom-kill-step")), ALL),
    (value("open-mode", None, Key::OpenMode), B | R),
    (value("output", Some('o'), Key::Output), B | R),
    (flag("overcommit", Some('O'), Key::Overcommit), ALL),
    (flag("overlap", None, Key::Overlap), R),
    (flag("oversubscribe", Some('s'), Note("oversubscribe")), ALL),
    (flag("parsable", None, Key::Parsable), B),
    (value("partition", Some('p'), Key::Partition), ALL),
    (value("prefer", None, Note("prefer")), ALL),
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
    (value("relative", Some('r'), Refuse("relative")), R),
    (maybe("requeue", None, Key::Requeue), B),
    (value("reservation", None, Key::Reservation), ALL),
    (value("resources", None, Refuse("resources")), ALL),
    (maybe("resv-ports", None, Refuse("resv-ports")), ALL),
    (value("segment", None, Note("segment")), ALL),
    (maybe("send-libs", None, Refuse("send-libs")), R),
    (value("signal", None, Key::Signal), ALL),
    (value("slurmd-debug", None, Note("slurmd-debug")), R),
    (value("sockets-per-node", None, Refuse("sockets-per-node")), ALL),
    (flag("spread-job", None, Note("spread-job")), ALL),
    (flag("spread-segments", None, Note("spread-segments")), ALL),
    (flag("stepmgr", None, Note("stepmgr")), ALL),
    (value("switches", None, Note("switches")), ALL),
    (value("task-epilog", None, Refuse("task-epilog")), R),
    (value("task-prolog", None, Refuse("task-prolog")), R),
    (flag("test-only", None, Key::TestOnly), B | R),
    (value("thread-spec", None, Refuse("thread-spec")), ALL),
    (value("threads", Some('T'), Note("threads")), R),
    (value("threads-per-core", None, Key::ThreadsPerCore), ALL),
    (value("time", Some('t'), Key::Time), ALL),
    (value("time-min", None, Note("time-min")), ALL),
    (value("tmp", None, Refuse("tmp")), ALL),
    (value("tres-bind", None, Note("tres-bind")), ALL),
    (value("tres-per-task", None, Key::TresPerTask), ALL),
    (value("treewidth", None, Note("treewidth")), R),
    (value("uid", None, Refuse("uid")), B),
    (flag("unbuffered", Some('u'), Key::Unbuffered), R),
    (flag("usage", None, Key::Help), ALL),
    (flag("use-min-nodes", None, Note("use-min-nodes")), ALL),
    (flag("verbose", Some('v'), Key::Verbose), ALL),
    (flag("version", Some('V'), Key::Version), ALL),
    (flag("wait", Some('W'), Key::Wait), B),
    (value("wait", Some('W'), Key::WaitTime), R),
    (value("wait-all-nodes", None, Note("wait-all-nodes")), B | A),
    (flag("wait-for-children", None, Note("wait-for-children")), R),
    (value("wckey", None, Note("wckey")), ALL),
    (value("wrap", None, Key::Wrap), B),
    (maybe("x11", None, Refuse("x11")), R | A),
    // Only purr has these.
    (value("key", None, Key::Idempotency).own(), B),
    (value("label", None, Key::JobLabel).own(), B),
    (value("scope", None, Key::Scope).own(), B),
    (flag("throwaway", None, Key::Throwaway).own(), B),
    (value("tail", None, Key::Tail).own(), N),
    (value("wait", None, Key::GiveUp).own(), N),
];

// The variables each command reads: what follows the prefix, and the option it stands for
// where the two differ. Later lists override earlier ones.
const SBATCH_ENV: &str = "ACCOUNT ACCTG_FREQ ARRAY_INX=array BATCH BURST_BUFFER=bb CLUSTERS \
    CONSTRAINT CONTAINER CONTAINER_ID CORE_SPEC CPUS_PER_GPU CPU_FREQ_REQ=cpu-freq DELAY_BOOT \
    DISTRIBUTION ERROR EXCLUSIVE EXPORT GET_USER_ENV GPUS GPUS_PER_NODE GPUS_PER_SOCKET \
    GPUS_PER_TASK GPU_BIND GPU_FREQ GRES GRES_FLAGS HINT IGNORE_PBS INPUT JOB_NAME MEM_BIND \
    MEM_PER_CPU MEM_PER_GPU MEM_PER_NODE=mem NETWORK NO_KILL NO_REQUEUE OPEN_MODE OUTPUT \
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
    OVERCOMMIT OVERLAP PARTITION PROFILE PROLOG QOS REMOTE_CWD=chdir RESERVATION RESV_PORTS \
    SEND_LIBS SIGNAL SPREAD_JOB STEP_GRES=gres TASK_EPILOG TASK_PROLOG THREADS THREADS_PER_CORE \
    THREAD_SPEC TIMELIMIT=time TRES_BIND TRES_PER_TASK UNBUFFEREDIO=unbuffered USE_MIN_NODES \
    WAIT WCKEY WORKING_DIR=chdir";
const SRUN_OWN_ENV: &str = "CONTAINER CONTAINER_ID ERROR EXPORT_ENV=export INPUT OUTPUT \
    SEGMENT_SIZE=segment";
const SALLOC_ENV: &str = "ACCOUNT ACCTG_FREQ BELL BURST_BUFFER=bb CLUSTERS CONSTRAINT CONTAINER \
    CONTAINER_ID CORE_SPEC CPUS_PER_GPU CPU_FREQ_REQ=cpu-freq DELAY_BOOT EXCLUSIVE GPUS \
    GPUS_PER_NODE GPUS_PER_SOCKET GPUS_PER_TASK GPU_BIND GPU_FREQ GRES GRES_FLAGS HINT IMMEDIATE \
    KILL_CMD=kill-command MEM_BIND MEM_PER_CPU MEM_PER_GPU MEM_PER_NODE=mem NETWORK NO_BELL \
    NO_KILL OVERCOMMIT PARTITION PROFILE QOS RESERVATION SEGMENT_SIZE=segment SIGNAL SPREAD_JOB \
    SPREAD_SEGMENTS THREADS_PER_CORE THREAD_SPEC TIMELIMIT=time TRES_BIND TRES_PER_TASK \
    USE_MIN_NODES WAIT_ALL_NODES WCKEY";

fn table(cmd: Cmd) -> Vec<Opt<Key>> {
    let (run, takes) = match cmd {
        Cmd::AgentRun => (true, B | cmd.bit()),
        _ => (false, cmd.bit()),
    };
    // There `--wait` says how long to wait.
    let mine = TABLE
        .iter()
        .filter(|(o, m)| m & takes != 0 && !(run && o.id == Key::Wait));
    mine.map(|(o, _)| *o).collect()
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
    out
}

/// The options a command acts on, for `--help`.
pub(crate) fn offered(cmd: Cmd) -> Vec<Opt<Key>> {
    let acted = |o: &Opt<Key>| !matches!(o.id, Note(_) | Refuse(_));
    let listed = |o: &Opt<Key>| !o.own || cmd == Cmd::AgentRun;
    let mut all = table(cmd);
    all.retain(|o| acted(o) && listed(o));
    all
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn abbreviations_and_help_are_as_without_them() {
        // `--l` still means `--licenses`, and `--sc` still nothing.
        let args = ["--l=x".to_owned()];
        let (given, _) = read_args(Cmd::Sbatch, Order::OptionsFirst, args).unwrap();
        assert_eq!(given[0].0, Refuse("licenses"));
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
