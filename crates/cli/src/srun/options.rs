//! `srun`-specific option parsing helpers layered ahead of the shared launcher option table.

use std::fmt;

/// Which tasks receive X11 forwarding under `srun --x11`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum X11Mode {
    /// Forward X11 connections for every task (the default when `--x11` has no value).
    #[default]
    All,
    /// Forward only for the first task.
    First,
    /// Forward only for the last task.
    Last,
    /// Forward only for the batch task.
    Batch,
}

impl X11Mode {
    /// Canonical lowercase mode string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::First => "first",
            Self::Last => "last",
            Self::Batch => "batch",
        }
    }

    /// Parses an `--x11=<mode>` value.
    ///
    /// # Errors
    /// Returns [`SrunOptionError::InvalidX11Mode`] if `value` is not one of `all`, `first`,
    /// `last`, or `batch`.
    pub fn parse(value: &str) -> Result<Self, SrunOptionError> {
        match value {
            "all" => Ok(Self::All),
            "first" => Ok(Self::First),
            "last" => Ok(Self::Last),
            "batch" => Ok(Self::Batch),
            other => Err(SrunOptionError::InvalidX11Mode(other.to_owned())),
        }
    }
}

impl fmt::Display for X11Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Errors produced while parsing `srun`-specific options.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SrunOptionError {
    /// `--x11=<mode>` carried an unrecognized forwarding target mode.
    InvalidX11Mode(String),
}

impl fmt::Display for SrunOptionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidX11Mode(value) => write!(
                f,
                "invalid --x11 mode '{value}': expected all, first, last, or batch"
            ),
        }
    }
}

impl std::error::Error for SrunOptionError {}

/// Extracts `--x11` / `--x11=<mode>` from an `srun` argument slice while honoring
/// options-first ordering (`--` and the first positional operand stop scanning).
///
/// The last occurrence wins, matching `getopt_long` conventions used by `srun`.
///
/// # Errors
/// Returns [`SrunOptionError::InvalidX11Mode`] if `--x11=` carries an invalid mode value.
pub fn extract_x11(args: &[String]) -> Result<(Option<X11Mode>, Vec<String>), SrunOptionError> {
    let mut mode = None;
    let mut filtered = Vec::with_capacity(args.len().min(1024));
    let mut idx = 0;
    let mut expect_value = false;

    while let Some(arg) = args.get(idx) {
        if expect_value {
            filtered.push(arg.clone());
            expect_value = false;
            idx += 1;
            continue;
        }
        if arg == "--" {
            filtered.extend(args[idx..].iter().cloned());
            break;
        }
        if arg == "--x11" {
            mode = Some(X11Mode::All);
            idx += 1;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--x11=") {
            mode = Some(X11Mode::parse(value)?);
            idx += 1;
            continue;
        }
        if let Some(long) = arg.strip_prefix("--") {
            filtered.push(arg.clone());
            if !long.contains('=') && srun_long_takes_value(long) {
                expect_value = true;
            }
            idx += 1;
            continue;
        }
        if let Some(group) = arg.strip_prefix('-')
            && !group.is_empty()
        {
            filtered.push(arg.clone());
            if short_group_expects_value(group) {
                expect_value = true;
            }
            idx += 1;
            continue;
        }
        // First positional operand ends option scanning (Order::OptionsFirst).
        filtered.extend(args[idx..].iter().cloned());
        break;
    }

    Ok((mode, filtered))
}

fn srun_long_takes_value(name: &str) -> bool {
    matches!(
        name,
        "account"
            | "acctg-freq"
            | "bcast-exclude"
            | "begin"
            | "chdir"
            | "cluster-constraint"
            | "clusters"
            | "comment"
            | "constraint"
            | "container-id"
            | "core-spec"
            | "cores-per-socket"
            | "cpu-bind"
            | "cpu-freq"
            | "cpus-per-gpu"
            | "cpus-per-task"
            | "deadline"
            | "delay-boot"
            | "dependency"
            | "distribution"
            | "epilog"
            | "error"
            | "exclude"
            | "export"
            | "gpu-bind"
            | "gpu-freq"
            | "gpus"
            | "gpus-per-node"
            | "gpus-per-socket"
            | "gpus-per-task"
            | "gres"
            | "gres-flags"
            | "het-group"
            | "hint"
            | "input"
            | "job-name"
            | "jobid"
            | "licenses"
            | "mail-type"
            | "mail-user"
            | "mcs-label"
            | "mem"
            | "mem-bind"
            | "mem-per-cpu"
            | "mem-per-gpu"
            | "mincpus"
            | "mpi"
            | "msg-timeout"
            | "network"
            | "nodefile"
            | "nodelist"
            | "nodes"
            | "ntasks"
            | "ntasks-per-core"
            | "ntasks-per-gpu"
            | "ntasks-per-node"
            | "ntasks-per-socket"
            | "open-mode"
            | "output"
            | "partition"
            | "prefer"
            | "priority"
            | "profile"
            | "prolog"
            | "qos"
            | "relative"
            | "reservation"
            | "resources"
            | "segment"
            | "signal"
            | "slurmd-debug"
            | "sockets-per-node"
            | "switches"
            | "task-epilog"
            | "task-prolog"
            | "thread-spec"
            | "threads"
            | "threads-per-core"
            | "time"
            | "time-min"
            | "tmp"
            | "tres-bind"
            | "tres-per-task"
            | "treewidth"
            | "wait"
            | "wckey"
            | "hca-bind"
            | "power-watts"
            | "hardware-profile"
            | "tenant"
            | "io-mibps"
            | "network-mbps"
            | "metadata-ops"
            | "nvme-mib"
            | "dataset"
            | "domains"
            | "gpu-sharing"
    )
}

fn short_group_expects_value(group: &str) -> bool {
    let mut chars = group.chars();
    for ch in chars.by_ref() {
        if matches!(
            ch,
            'A' | 'b'
                | 'D'
                | 'M'
                | 'C'
                | 'S'
                | 'c'
                | 'd'
                | 'm'
                | 'e'
                | 'x'
                | 'G'
                | 'i'
                | 'J'
                | 'L'
                | 'F'
                | 'w'
                | 'N'
                | 'n'
                | 'o'
                | 'p'
                | 'r'
                | 'T'
                | 't'
                | 'W'
        ) {
            // If characters follow in the same bundle, they form the attached value.
            return chars.as_str().is_empty();
        }
        // `I` and `K` take optional attached values only and stop short-option scanning.
        if matches!(ch, 'I' | 'K') {
            return false;
        }
    }
    false
}
