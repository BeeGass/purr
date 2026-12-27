//! What `--help` says about the options of `sbatch`, `srun` and `salloc`.

use std::fmt::Write as _;

use super::Cmd;
use super::options::{Key, offered};
use crate::opts::{Opt, Takes};

/// Column in which the explanations begin, and the width of a line.
const COLUMN: usize = 32;
const WIDTH: usize = 80;

/// What the value of an option is called, and what the option does. None if it does nothing.
#[rustfmt::skip]
const fn about(key: Key) -> Option<(&'static str, &'static str)> {
    Some(match key {
        Key::Account => ("NAME", "the account it is charged to"),
        Key::Array => ("TASKS", "a job for each of these, as in 0-9 or 1-99%10"),
        Key::Begin => ("TIME", "start no sooner: 16:00, tomorrow, now+1hour"),
        Key::Bell => ("", "ring the bell when the job has started"),
        Key::Chdir => ("DIR", "run there instead of here"),
        Key::Clusters => ("NAMES", "the one of these where it starts first"),
        Key::Comment => ("TEXT", "recorded with the job"),
        Key::Constraint => ("FEATURES", "what its nodes must have, as in ib&a100"),
        Key::CpuBind => ("HOW", "none, cores, threads; see --cpu-bind=help"),
        Key::CpusPerTask => ("N", "CPUs for each task"),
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
        Key::Gpus => ("[MODEL:]N", "GPUs for the job"),
        Key::GpusPerNode => ("[MODEL:]N", "GPUs on each node"),
        Key::GpusPerTask => ("[MODEL:]N", "GPUs for each task"),
        Key::Gres => ("NAME:N", "devices on each node, as in gpu:2 or shard:8"),
        Key::Help => ("", "this text"),
        Key::Hint => ("HOW", "nomultithread and others; see --hint=help"),
        Key::Hold => ("", "do not start it before it is released"),
        Key::Idempotency => ("KEY", "the same key gets the same job again"),
        Key::Immediate => ("SECONDS", "give up if it has not started by then"),
        Key::Input => ("FILE", "standard input"),
        Key::JobId => ("ID", "a step in this job"),
        Key::JobLabel => ("NAME=VALUE", "recorded with the job"),
        Key::JobName => ("NAME", "what the job is called"),
        Key::KillCommand => ("SIGNAL", "sent to the command when the job is over"),
        Key::KillOnBadExit => ("0|1", "end the step when one of its tasks fails"),
        Key::KillOnInvalidDep => ("yes|no", "cancel it if it can never start"),
        Key::Label => ("", "put the number of the task before each line"),
        Key::Mem => ("SIZE", "memory on each node, 0 for all of it"),
        Key::MemPerCpu => ("SIZE", "memory for each CPU"),
        Key::MemPerGpu => ("SIZE", "memory for each GPU"),
        Key::Mpi => ("none", "how MPI is started; there is only this"),
        Key::Nice => ("N", "lower its priority by this"),
        Key::NoBell => ("", "do not ring the bell"),
        Key::NoRequeue => ("", "do not run it again if its node fails"),
        Key::Nodefile => ("FILE", "like --nodelist, from a file"),
        Key::Nodelist => ("NODES", "nodes that it must use, as in n[1-3],n7"),
        Key::Nodes => ("N[-N]", "how many nodes"),
        Key::Ntasks => ("N", "how many tasks"),
        Key::NtasksPerCore => ("1|2", "how many tasks may share a core"),
        Key::NtasksPerNode => ("N", "how many tasks on each node"),
        Key::OpenMode => ("append|truncate", "what to do with output files that exist"),
        Key::Output => ("FILE", "where output goes; %j is the id of the job"),
        Key::Overcommit => ("", "allow more tasks than CPUs"),
        Key::Overlap => ("", "a step that shares CPUs with others"),
        Key::Parsable => ("", "print only the job's id"),
        Key::Partition => ("NAMES", "the partition, or several to choose from"),
        Key::Qos => ("NAME", "the quality of service it runs with"),
        Key::Propagate => ("LIMITS", "resource limits that it takes from this shell"),
        Key::Pty => ("", "a terminal for the first task"),
        Key::Quiet => ("", "say nothing but errors"),
        Key::QuitOnInterrupt => ("", "Ctrl-C ends the tasks at once"),
        Key::Requeue => ("", "run it again if its node fails"),
        Key::Reservation => ("NAME", "use what is reserved under this name"),
        Key::Scope => ("NAME", "the scope it belongs to, see docs/agents.md"),
        Key::Signal => ("[B:]SIG[@SEC]", "a signal so many seconds before the time limit"),
        Key::Tail => ("SIZE", "how much of the output to show, as in 8K"),
        Key::TestOnly => ("", "only say when it would start"),
        Key::ThreadsPerCore => ("1|2", "how many threads of each core to use"),
        Key::Throwaway => ("", "what it writes in its directory is not kept"),
        Key::Time => ("LIMIT", "the longest it may run: 30, 2:00:00, 2h30m"),
        Key::TresPerTask => ("LIST", "for each task, as in cpu=2,gres/gpu=1"),
        Key::Unbuffered => ("", "show unfinished lines at once"),
        Key::Version => ("", "print the version"),
        Key::Wait => ("", "wait until it is over and end with its status"),
        Key::WaitTime => ("SECONDS", "how long tasks may outlive the first to end"),
        Key::Wrap => ("COMMAND", "run this in place of a script"),
        Key::IgnorePbs | Key::Verbose | Key::Hook(_) | Key::Note(_) | Key::Refuse(_) => {
            return None;
        }
    })
}

fn line(option: &Opt<Key>) -> Option<String> {
    let (value, text) = about(option.id)?;
    let short = option.short.map_or("   ".to_owned(), |c| format!("-{c},"));
    let mut line = format!("  {short} --{}", option.long);
    match option.takes {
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
    Some(line)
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
