//! purr on Windows: hands its arguments to the purr in the Windows Subsystem for Linux, where jobs
//! run.
//!
//! Called as `sbatch.exe` it is `sbatch`, and so on. Paths like `C:\work\job.sh` become
//! `/mnt/c/work/job.sh`, and variables such as `SBATCH_PARTITION` go with it. `PURR_DISTRO` names the
//! Linux distribution if it is not the default one.

use std::env;
use std::path::Path;
use std::process::Command;

/// The commands that can use this launcher.
const COMMANDS: [&str; 20] = [
    "sacct",
    "sacctmgr",
    "salloc",
    "sattach",
    "sbatch",
    "sbcast",
    "scancel",
    "scontrol",
    "scrontab",
    "sdebug",
    "sdiag",
    "sinfo",
    "slurmrestd",
    "sprio",
    "squeue",
    "sreport",
    "sshare",
    "srun",
    "sstat",
    "strigger",
];

/// Variables that begin like this mean something to the commands.
const VARIABLES: [&str; 16] = [
    "PURR_",
    "SACCT_",
    "SALLOC_",
    "SBATCH_",
    "SBCAST_",
    "SCANCEL_",
    "SCRONTAB_",
    "SINFO_",
    "SLURM_",
    "SPRIO_",
    "SQUEUE_",
    "SREPORT_",
    "SRUN_",
    "SSHARE_",
    "SSTAT_",
    "STRIGGER_",
];

fn main() {
    let mut arguments = env::args_os().map(|a| a.to_string_lossy().into_owned());
    let own_name = arguments.next().unwrap_or_default();
    let mut linux = Command::new("wsl.exe");
    if let Ok(distribution) = env::var("PURR_DISTRO") {
        linux.args(["--distribution", &distribution]);
    }
    linux.args(["--exec", "purr"]);
    linux.args(command(&own_name));
    linux.args(arguments.map(|a| translated(&a, |path| Path::new(path).exists())));
    let names = env::vars_os().map(|(name, _)| name.to_string_lossy().into_owned());
    linux.env("WSLENV", shared(env::var("WSLENV").ok(), names));

    interrupts::leave_to_the_child();
    let code = match linux.status() {
        Ok(status) => status.code().unwrap_or(1),
        Err(e) => {
            eprintln!("purr: cannot start wsl.exe: {e}");
            eprintln!("purr runs in the Windows Subsystem for Linux; `wsl --install` sets it up");
            1
        }
    };
    std::process::exit(code);
}

/// The command of Slurm that the program was called as, if any.
fn command(own_name: &str) -> Option<&'static str> {
    let name = own_name.rsplit(['\\', '/']).next()?.to_ascii_lowercase();
    let name = name.strip_suffix(".exe").unwrap_or(&name);
    COMMANDS.into_iter().find(|command| *command == name)
}

/// An argument as Linux needs it: with paths that begin with a drive, and those of files that are
/// there, written its way. That holds for the value in `--output=C:\out.txt` too.
fn translated(argument: &str, is_there: impl Fn(&str) -> bool) -> String {
    let (option, raw_value) = match argument.split_once('=') {
        Some((option, value)) if option.starts_with("--") => (Some(option), value),
        _ => (None, argument),
    };
    let stripped = raw_value.strip_prefix(r"\\?\").unwrap_or(raw_value);
    let mut start = stripped.chars();
    let value = match (start.next(), start.next(), start.next()) {
        (Some(drive), Some(':'), Some('\\' | '/')) if drive.is_ascii_alphabetic() => {
            let drive = drive.to_ascii_lowercase();
            format!("/mnt/{drive}/{}", start.as_str().replace('\\', "/"))
        }
        _ if raw_value.contains('\\') && is_there(raw_value) => raw_value.replace('\\', "/"),
        _ => raw_value.to_owned(),
    };
    match option {
        Some(option) => format!("{option}={value}"),
        None => value,
    }
}

/// `WSLENV`, which lists the variables that programs in Linux get to see: those that are listed
/// already, and all that mean something to the commands.
fn shared(listed: Option<String>, names: impl Iterator<Item = String>) -> String {
    let ours = names
        .filter(|name| VARIABLES.iter().any(|start| name.starts_with(start)))
        .map(|name| format!("{name}/u"));
    let listed = listed.filter(|l| !l.is_empty());
    listed.into_iter().chain(ours).collect::<Vec<_>>().join(":")
}

/// Ctrl-C goes to every program at the console. This one has to go on until the other is over, or
/// the shell would be back before it has said its last words.
#[cfg(windows)]
mod interrupts {
    type Handler = unsafe extern "system" fn(u32) -> i32;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetConsoleCtrlHandler(handler: Option<Handler>, add: i32) -> i32;
    }

    /// Says that the event was dealt with.
    unsafe extern "system" fn ignore(_event: u32) -> i32 {
        1
    }

    pub(super) fn leave_to_the_child() {
        // SAFETY: the handler only returns a number. Unlike the setting to ignore Ctrl-C, it is
        // not inherited.
        unsafe { SetConsoleCtrlHandler(Some(ignore), 1) };
    }
}

/// So that the program can be looked at and tested on other systems.
#[cfg(not(windows))]
mod interrupts {
    pub(super) const fn leave_to_the_child() {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_is_what_it_is_called() {
        assert_eq!(command(r"C:\Programs\purr\sbatch.exe"), Some("sbatch"));
        assert_eq!(command("SQUEUE.EXE"), Some("squeue"));
        assert_eq!(command("scrontab.exe"), Some("scrontab"));
        assert_eq!(command("strigger.exe"), Some("strigger"));
        assert_eq!(command("slurmrestd.exe"), Some("slurmrestd"));
        assert_eq!(command("srun"), Some("srun"));
        for name in COMMANDS {
            assert_eq!(command(&format!("{name}.exe")), Some(name));
        }
        assert_eq!(command(r"C:\Programs\purr\purr.exe"), None);
    }

    #[test]
    fn paths_are_written_the_way_of_linux() {
        let there = |path: &str| path == r"jobs\train.sh";
        for (windows, linux) in [
            (r"C:\work\job.sh", "/mnt/c/work/job.sh"),
            (r"\\?\C:\work\job.sh", "/mnt/c/work/job.sh"),
            ("d:/data/x", "/mnt/d/data/x"),
            (r"--output=C:\work\%j.out", "--output=/mnt/c/work/%j.out"),
            (
                r"--output=\\?\D:\runs\job.out",
                "--output=/mnt/d/runs/job.out",
            ),
            (r"jobs\train.sh", "jobs/train.sh"),
            // Not a path, or none that is known: nobody should lose a backslash.
            (r"echo a\tb", r"echo a\tb"),
            ("--time=1:00:00", "--time=1:00:00"),
            ("--gres=gpu:1", "--gres=gpu:1"),
            ("C:", "C:"),
            ("", ""),
        ] {
            assert_eq!(translated(windows, there), linux, "{windows}");
        }
    }

    #[test]
    fn variables_go_along() {
        let names = ["PATH", "SBATCH_PARTITION", "PURR_AGENT"].map(str::to_owned);
        let both = shared(Some("GOPATH/p".into()), names.clone().into_iter());
        assert_eq!(both, "GOPATH/p:SBATCH_PARTITION/u:PURR_AGENT/u");
        assert_eq!(shared(None, names.into_iter().take(1)), "");
        assert_eq!(
            shared(
                None,
                ["SPRIO_FORMAT".into(), "STRIGGER_OPTS".into()].into_iter()
            ),
            "SPRIO_FORMAT/u:STRIGGER_OPTS/u"
        );
    }
}
