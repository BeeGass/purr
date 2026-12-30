//! What `--help` says about the options of `sbatch`, `srun` and `salloc`.

use std::fmt::Write as _;

use super::Cmd;
use super::options::{Key, offered};
use super::plugins;
use crate::opts::{Opt, Takes};

/// Column in which the explanations begin, and the width of a line.
const COLUMN: usize = 32;
const WIDTH: usize = 80;

/// What the value of an option is called, and what the option does. None if it does nothing.
#[rustfmt::skip]
const fn about(key: Key) -> Option<(&'static str, &'static str)> {
    Some(match key {
        Key::Account => ("NAME", "the account it is charged to"),
        Key::CoresPerSocket => ("N", "select nodes with at least N cores per socket"),
        Key::CoreSpec => ("N", "reserve N cores on each exclusive node"),
        Key::ThreadSpec => ("N", "reserve N threads on each exclusive node"),
        Key::BatchUid => ("USER", "submit as this user (local root only)"),
        Key::BatchGid => ("GROUP", "set the primary group (local root only)"),
        Key::ExtraNodeInfo => ("S[:C[:T]]", "socket, core and thread minima, * for any"),
        Key::MinCpus => ("N","reserve at least N logical CPUs on each node"),
        Key::SocketsPerNode => ("N", "select nodes with at least N sockets"),
        Key::Tmp => ("SIZE", "minimum configured TmpDisk per node"),
        Key::Cache => ("SOURCE", "share pure work from git or dir:PATH"),
        Key::CacheContext => ("ID", "version of the toolchain and external inputs"),
        Key::Array => ("TASKS", "a job for each of these, as in 0-9 or 1-99%10"),
        Key::Bcast => ("PATH", "send the program to the nodes and run it there"),
        Key::BroadcastGlob => ("", "permit wildcard targets with --bcast"),
        Key::BcastExclude => ("DIRS", "libraries under these are not sent; NONE for all"),
        Key::Begin => ("TIME", "start no sooner: 16:00, tomorrow, now+1hour"),
        Key::BurstBuffer => ("SPEC", "burst-buffer capacity or persistent directive"),
        Key::BurstBufferFile => ("FILE", "read burst-buffer directives from a file"),
        Key::Bundle => ("", "keep its script and environment for purr rerun"),
        Key::BundleCode => ("PATH", "pin a code file or directory with --bundle"),
        Key::BundleInput => ("PATH", "pin a data file or directory with --bundle"),
        Key::BundleImage => ("PATH", "pin an image manifest file with --bundle"),
        Key::Preflight => ("", "require local paths and strict admission"),
        Key::AutoMem => ("MIN", "right-size --mem, never below this minimum"),
        Key::SizeHints => ("", "compare CPU, memory, GPU and time with history"),
        Key::SaveAndYield => ("", "require a checkpoint to resume after a yield"),
        Key::Movable => ("", "allow checkpoint migration for defragmentation"),
        Key::StallAfter => ("TIME", "request a checkpoint if progress stops"),
        Key::Bell => ("", "ring the bell when the job has started"),
        Key::Chdir => ("DIR", "run there instead of here"),
        Key::Clusters => ("NAMES", "the one of these where it starts first"),
        Key::Comment => ("TEXT", "recorded with the job"),
        Key::MailType => ("EVENTS", "notify on BEGIN, END, FAIL, REQUEUE, ..."),
        Key::MailUser => ("LIST", "recipient login or email addresses"),
        Key::Constraint => ("FEATURES", "what its nodes must have, as in ib&a100"),
        Key::Container => ("PATH", "rootless OCI bundle on execution nodes"),
        Key::ContainerId => ("NAME", "OCI name in each task's runtime directory"),
        Key::Contiguous => ("", "nodes next to each other in the configuration"),
        Key::CpuBind => ("HOW", "bind to cores, threads, sockets or NUMA domains"),
        Key::CpusPerGpu => ("N", "CPUs for each allocated GPU"),
        Key::CpusPerTask => ("N", "CPUs for each task"),
        Key::Deadline => ("TIME", "last possible finish for a new job to start"),
        Key::Dependency => ("WHEN:JOB", "wait for a job, as in afterok:123"),
        Key::DisableStatus => ("", "Ctrl-C goes to the tasks at once"),
        Key::Error => ("FILE", "where errors go, if not with the output"),
        Key::Exact => ("", "a step takes no more CPUs than it names"),
        Key::Exclude => ("NODES", "nodes that it must not use"),
        Key::Exclusive => ("", "whole nodes, shared with nobody"),
        Key::Export => ("NAMES", "variables it gets: ALL, NONE or A=1,B"),
        Key::ExportFile => ("FILE", "variables it gets, from a file"),
        Key::ExternalLauncher => ("", "a step for a launcher that starts the tasks"),
        Key::GetUserEnv => ("", "variables as after a login"),
        Key::GiveUp => ("TIME", "stop waiting after this and cancel the job"),
        Key::GpuBind => ("HOW", "none, closest, single:N, per_task:N, map or mask"),
        Key::HcaBind => ("HOW", "IB/RoCE port: closest, verbose,closest or none"),
        Key::Gpus => ("[MODEL:]N", "GPUs for the job"),
        Key::GpusPerNode => ("[MODEL:]N", "GPUs on each node"),
        Key::GpusPerSocket => ("[MODEL:]N", "GPUs per socket (-B or --sockets-per-node)"),
        Key::GpusPerTask => ("[MODEL:]N", "GPUs for each task"),
        Key::Gres => ("NAME:N", "devices on each node, as in gpu:2 or shard:8"),
        Key::Help => ("", "this text"),
        Key::Hint => ("HOW", "nomultithread and others; see --hint=help"),
        Key::Hold => ("", "do not start it before it is released"),
        Key::Idempotency => ("KEY", "the same key gets the same job again"),
        Key::Immediate => ("SECONDS", "give up if it has not started by then"),
        Key::IndexedLogs => ("", "index srun output by step, node and rank"),
        Key::Input => ("FILE", "standard input"),
        Key::IoMibps => ("N", "storage I/O in MiB/s for the whole job"),
        Key::JobId => ("ID", "a step in this job"),
        Key::JobLabel => ("NAME=VALUE", "recorded with the job"),
        Key::JobName => ("NAME", "what the job is called"),
        Key::KillCommand => ("SIGNAL", "sent to the command when the job is over"),
        Key::KillOnBadExit => ("0|1", "end the step when one of its tasks fails"),
        Key::KillOnInvalidDep => ("yes|no", "cancel it if it can never start"),
        Key::Label => ("", "put the number of the task before each line"),
        Key::Licenses => ("NAME[:N],...", "licences it holds while it runs; a|b takes one"),
        Key::Mem => ("SIZE", "memory on each node, 0 for all of it"),
        Key::MemBind => ("HOW", "none, local, rank, map_mem or mask_mem"),
        Key::MemPerCpu => ("SIZE", "memory for each CPU"),
        Key::MemPerGpu => ("SIZE", "memory for each GPU"),
        Key::Mpi => ("TYPE", "how MPI ranks are connected; see --mpi=list"),
        Key::MultiProg => ("", "the command is a file that says what tasks run"),
        Key::NetworkMbps => ("N", "network megabits/s for the whole job"),
        Key::MetadataOps => ("N", "storage metadata operations/s for the whole job"),
        Key::NvmeMib => ("N", "reserve NVMe scratch capacity in MiB for the job"),
        Key::Dataset => ("TAG", "prefer nodes already caching this dataset"),
        Key::Domains => ("L:N,...", "at most N distinct locations in each named layer"),
        Key::GpuSharing=>("CLASS","share for inference, dev, eval or backfill"),
        Key::Nice => ("N", "lower its priority by this"),
        Key::NoBell => ("", "do not ring the bell"),
        Key::NoRequeue => ("", "no retry on node loss or configured exit codes"),
        Key::Nodefile => ("FILE", "like --nodelist, from a file"),
        Key::Nodelist => ("NODES", "nodes that it must use, as in n[1-3],n7"),
        Key::Nodes => ("N[-N]", "how many nodes"),
        Key::Ntasks => ("N", "how many tasks"),
        Key::NtasksPerCore => ("1|2", "how many tasks may share a core"),
        Key::NtasksPerGpu => ("N", "tasks on each GPU, implies single:N GPU binding"),
        Key::NtasksPerNode => ("N", "how many tasks on each node"),
        Key::NtasksPerSocket => ("N", "at most N tasks per physical socket"),
        Key::OpenMode => ("append|truncate", "what to do with output files that exist"),
        Key::Output => ("FILE", "where output goes; %j is the id of the job"),
        Key::Overcommit => ("", "allow more tasks than CPUs"),
        Key::Overlap => ("", "a step that shares CPUs with others"),
        Key::Parsable => ("", "print only the job's id"),
        Key::Partition => ("NAMES", "the partition, or several to choose from"),
        Key::Qos => ("NAME", "the quality of service it runs with"),
        Key::PowerWatts => ("N", "power in watts for the whole job"),
        Key::HardwareProfile => ("NAME", "site hardware profile for an exclusive partition"),
        Key::Tenant => ("NAME", "require this protected tenant policy"),
        Key::Prefer => ("FEATURES", "features it takes first, if it can at once"),
        Key::Propagate => ("LIMITS", "resource limits that it takes from this shell"),
        Key::Pty => ("", "a terminal for the first task"),
        Key::Quiet => ("", "say nothing but errors"),
        Key::QuitOnInterrupt => ("", "Ctrl-C ends the tasks at once"),
        Key::Relative => ("N", "a step from the job's node N on, from 0"),
        Key::Requeue => ("", "retry on node loss or configured exit codes"),
        Key::Segment => ("N", "nodes of each block of N go together"),
        Key::SpreadJob => ("", "as many nodes as it may, tasks spread evenly"),
        Key::Switches => ("N[@TIME]", "at most N leaf switches, if it waits no longer"),
        Key::Reservation => ("NAME", "use what is reserved under this name"),
        Key::Scope => ("NAME", "the scope it belongs to, see docs/agents.md"),
        Key::RaceGroup => ("NAME", "join an existing race below PURR_SCOPE"),
        Key::CancelLosersOn => ("RULE", "require pass or the race's NAME.OP.VALUE tests"),
        Key::SendLibs => ("yes|no", "with --bcast, send its shared libraries too"),
        Key::Signal => ("[B:]SIG[@SEC]", "a signal so many seconds before the time limit"),
        Key::Tail => ("SIZE", "how much of the output to show, as in 8K"),
        Key::TaskEpilog => ("PATH", "a program to run after each task"),
        Key::TaskProlog => ("PATH", "a program to run before each task"),
        Key::TestOnly => ("", "only say when it would start"),
        Key::Quote => ("", "estimate start and cost without submitting"),
        Key::QuoteJson => ("", "write --quote or --test-only results as JSON"),
        Key::Spot => ("", "wait for the site's next cheap credit window"),
        Key::MaxCredits => ("N", "cap the reservation for all tasks together"),
        Key::ThreadsPerCore => ("1|2", "how many threads of each core to use"),
        Key::Throwaway => ("", "what it writes in its directory is not kept"),
        Key::Time => ("LIMIT", "the longest it may run: 30, 2:00:00, 2h30m"),
        Key::TimeMin => ("DURATION", "minimum run time accepted to start earlier"),
        Key::TresBind => ("BIND", "bind tasks to GPUs, as in gres/gpu:closest"),
        Key::TresPerTask => ("LIST", "for each task, as in cpu=2,gres/gpu=1"),
        Key::Unbuffered => ("", "show unfinished lines at once"),
        Key::Version => ("", "print the version"),
        Key::Wait => ("", "wait until it is over and end with its status"),
        Key::WaitTime => ("SECONDS", "how long tasks may outlive the first to end"),
        Key::Wckey => ("KEY", "workload characterization key for accounting"),
        Key::Wrap => ("COMMAND", "run this in place of a script"),
        Key::IgnorePbs | Key::Verbose | Key::Hook(_) | Key::Note(_) | Key::Refuse(_) => {
            return None;
        }
        // Listed on their own.
        Key::Plugin(_) => return None,
    })
}

fn line(option: &Opt<Key>) -> Option<String> {
    let (value, text) = about(option.id)?;
    // --container requires an attached argument. The reader uses Maybe
    // to leave the next word untouched before rejecting a missing value.
    let takes = if option.id == Key::Container {
        Takes::Value
    } else {
        option.takes
    };
    Some(entry(option.short, option.long, takes, value, text))
}

fn entry(short: Option<char>, long: &str, takes: Takes, value: &str, text: &str) -> String {
    let short = short.map_or("   ".to_owned(), |c| format!("-{c},"));
    let mut line = format!("  {short} --{long}");
    match takes {
        Takes::Value => _ = write!(line, "={value}"),
        Takes::Maybe if !value.is_empty() => _ = write!(line, "[={value}]"),
        Takes::Nothing | Takes::Maybe => {}
    }
    let pad = COLUMN.saturating_sub(line.len());
    if pad < 2 || COLUMN + text.len() > WIDTH {
        line.push('\n');
        line.push_str(&" ".repeat(COLUMN));
    } else {
        line.push_str(&" ".repeat(pad));
    }
    line.push_str(text);
    line
}

/// The whole text.
pub(super) fn text(cmd: Cmd) -> String {
    let operands = match cmd {
        Cmd::Sbatch => "[script [args...]]",
        Cmd::Srun | Cmd::Run | Cmd::Batch => "command [args...]",
        Cmd::Salloc => "[command [args...]]",
        Cmd::AgentRun => "[script [args...] | -- command [args...]]",
    };
    let manual = if cmd == Cmd::AgentRun {
        "sbatch"
    } else {
        cmd.name()
    };
    let mut out = format!(
        "Usage: {} [options...] {operands}\n\nOptions:\n",
        cmd.name()
    );
    for line in offered(cmd).iter().filter_map(line) {
        let _ = writeln!(out, "{line}");
    }
    let added = plugins::help();
    if !added.is_empty() {
        out.push_str("\nOptions that plugins of this cluster add:\n");
    }
    for (long, value, text) in added {
        let takes = value.map_or(Takes::Nothing, |_| Takes::Value);
        let value = value.unwrap_or_default();
        let _ = writeln!(out, "{}", entry(None, long, takes, value, text));
    }
    let _ = write!(
        out,
        "\nThey mean what they mean in {manual}(1), where there is more about them. Options\n\
         of {manual} that are missing here are refused, or only named if nothing depends\n\
         on them. Sizes may be written as in 1.5T.\n"
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_option_is_explained_within_the_width() {
        for cmd in [Cmd::Sbatch, Cmd::Srun, Cmd::Salloc, Cmd::AgentRun] {
            let text = text(cmd);
            for option in offered(cmd) {
                let silent = matches!(option.id, Key::IgnorePbs | Key::Verbose | Key::Hook(_));
                let named = text.contains(&format!(" --{}", option.long));
                assert_eq!(named, !silent, "{} {}", cmd.name(), option.long);
                if let Some((value, _)) = about(option.id) {
                    let takes = option.takes == Takes::Value;
                    assert!(!takes || !value.is_empty(), "{} takes one", option.long);
                    let flag = option.takes == Takes::Nothing;
                    assert!(!flag || value.is_empty(), "{} takes none", option.long);
                }
            }
            assert!(
                text.lines().all(|l| l.len() <= WIDTH && !l.ends_with(' ')),
                "{text}"
            );
        }
        let text = text(Cmd::Sbatch);
        let expected = "  -c, --cpus-per-task=N         CPUs for each task\n";
        assert!(text.contains(expected), "{text}");
        assert!(
            !text.contains("--key"),
            "what Slurm does not have is in the documentation"
        );
    }
}
