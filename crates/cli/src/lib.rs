//! The Slurm commands of purr.
//!
//! Each command is a module with a `run` function that takes the arguments after the command
//! name and returns the exit status. What they print follows Slurm to the letter, because
//! scripts read it.

pub mod args;
pub mod ctl;
pub mod facts;
mod follow;
mod glob;
mod help;
mod hint;
mod indexed;
pub mod jobjson;
pub mod json;
pub mod limits;
pub mod multi;
pub mod nodes;
pub mod opts;
mod phases;
mod reach;
pub mod read_route;
mod running;
mod send;
pub mod table;
pub mod text;

// Asking and controlling.
pub mod sacct;
pub mod sacctmgr;
pub mod sattach;
pub mod sbcast;
pub mod scancel;
pub mod scontrol;
pub mod scrontab;
pub mod sdiag;
pub mod sinfo;
pub mod sprio;
pub mod squeue;
pub mod sreport;
pub mod sshare;
pub mod sstat;
pub mod strigger;

// The REST interface.
#[cfg(target_os = "linux")]
pub mod rest;

// What only purr has.
pub mod agent;
pub mod artifact;
pub mod completions;
pub mod events;
pub mod federation;
pub mod fit;
pub mod gpus;
pub mod image;
pub mod outcome;
pub mod plain;
pub mod pool;
pub mod provenance;
pub mod rerun;
pub mod service;
pub mod stacks;
pub mod sweep;
pub mod top;
pub mod undo;
pub mod why;
pub mod work;

// Launching.
mod launch;
pub mod salloc;
pub mod sbatch;
pub mod srun;

/// Prints an error the way every command does: `squeue: error: ...`.
#[macro_export]
macro_rules! complain {
    ($cmd:expr, $($arg:tt)*) => {
        eprintln!("{}: error: {}", $cmd, format_args!($($arg)*))
    };
}

/// Why a command ends before it does its work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stop {
    /// Help, usage or the version, for standard output; the status is 0.
    Print(String),
    /// Lines for standard error; the status is 1.
    Fail(String),
}

impl Stop {
    /// `squeue: error: ...` for standard error, the way every command words a mistake.
    #[must_use]
    pub fn error(cmd: &str, what: impl std::fmt::Display) -> Self {
        Self::Fail(format!("{cmd}: error: {what}\n"))
    }

    /// Writes what there is to say and returns the exit status.
    #[must_use]
    pub fn report(&self) -> i32 {
        match self {
            Self::Print(text) => {
                emit(text);
                0
            }
            Self::Fail(text) => {
                eprint!("{text}");
                1
            }
        }
    }
}

/// A mistake of `getopt_long`, followed by the pointer to `--help`.
#[must_use]
pub fn bad_option(cmd: &str, mistake: &opts::Mistake) -> Stop {
    Stop::Fail(format!(
        "{cmd}: {mistake}\nTry \"{cmd} --help\" for more information\n"
    ))
}

/// Writes to standard output. A reader that went away, as in `squeue | head`, is no reason
/// to fail.
pub fn emit(text: &str) {
    use std::io::Write;
    let mut out = std::io::stdout().lock();
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=broken pipe on stdout (e.g. squeue | head) is not a failure
    let _ = out.write_all(text.as_bytes()).and_then(|()| out.flush());
}
