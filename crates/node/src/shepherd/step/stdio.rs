//! What it takes to start a task: where its standard streams go, the pipes and the pseudo
//! terminal for them, and the files to try for its command.

use std::ffi::CString;
use std::io;
use std::os::fd::OwnedFd;
use std::path::Path;

use purr_core::job::StepId;
use purr_core::spec::Stdio;

use super::{Plan, c_string, winsize};
use crate::pattern::{self, Names};

/// The longest path the kernel takes.
const PATH_MAX: usize = libc::PATH_MAX as usize;
/// Far more directories than any `PATH` has; the job chooses it.
const PATH_ENTRIES: usize = 1024;

/// Where a task's stream goes.
pub(super) enum Target {
    /// To the client.
    Client,
    Nowhere,
    File(String),
    /// Where standard output goes.
    Stdout,
}

/// The pattern of one stream.
pub(super) fn pattern_of(stdio: &Stdio, stream: usize) -> Option<&str> {
    let pattern = [&stdio.stdin, &stdio.stdout, &stdio.stderr][stream];
    pattern.as_deref().filter(|p| !p.is_empty())
}

/// Where stream `stream` of task `rank` goes. A batch script has files; the tasks of a
/// client have the client unless a file is named.
pub(super) fn target(plan: &Plan, stream: usize, names: &Names<'_>) -> Target {
    let batch = plan.id == StepId::Batch;
    let absolute = |p: &str| {
        let path = pattern::expand(p, names);
        if path.starts_with('/') {
            path
        } else {
            format!("{}/{path}", plan.cwd)
        }
    };
    match pattern_of(&plan.stdio, stream) {
        None if batch => match stream {
            0 => Target::Nowhere,
            1 if names.array.is_some() => Target::File(absolute("slurm-%A_%a.out")),
            1 => Target::File(absolute("slurm-%j.out")),
            _ => Target::Stdout,
        },
        None if stream == 2 => match pattern_of(&plan.stdio, 1) {
            Some(out) if out != "none" && out.parse::<u32>().is_err() => Target::Stdout,
            _ => Target::Client,
        },
        None => Target::Client,
        Some("none") => Target::Nowhere,
        Some(p) => match p.parse::<u32>() {
            // A number means the stream of that task only.
            Ok(n) if !batch && n == names.task => Target::Client,
            Ok(_) if !batch => Target::Nowhere,
            _ => {
                let path = absolute(p);
                let stdout = (stream == 2 && batch)
                    .then(|| pattern_of(&plan.stdio, 1).map(absolute))
                    .flatten();
                if stdout.as_ref() == Some(&path) {
                    Target::Stdout
                } else {
                    Target::File(path)
                }
            }
        },
    }
}

/// How a stream of a task is connected.
pub(super) enum Wire {
    Passed(usize),
    /// Another descriptor we made or opened for it.
    Fd(OwnedFd),
    /// A file the first task of the node opened.
    Shared(usize),
    Terminal,
    Read(CString),
    Write {
        path: CString,
        truncate: bool,
        dirs: Vec<CString>,
        /// What the task gets in its place, if we write to it.
        through: Option<OwnedFd>,
    },
    Stdout,
}

/// The directories on the way to a file, outermost first.
pub(super) fn parents(path: &str) -> Vec<CString> {
    // A longer path cannot be opened, and its directories together would not fit in memory.
    if path.len() >= PATH_MAX {
        return Vec::new();
    }
    let mut dirs: Vec<CString> = Path::new(path)
        .ancestors()
        .skip(1)
        .filter(|p| p.parent().is_some())
        .filter_map(|p| c_string(p.as_os_str().as_encoded_bytes()).ok())
        .collect();
    dirs.reverse();
    dirs
}

/// The files to try for a command, as `execvp` searches `PATH`.
pub(super) fn candidates(command: &str, path: Option<&[u8]>) -> io::Result<Vec<CString>> {
    if command.contains('/') {
        return Ok(vec![c_string(command)?]);
    }
    path.unwrap_or(b"/usr/local/bin:/usr/bin:/bin")
        .split(|&b| b == b':')
        .filter(|dir| dir.len() + command.len() < PATH_MAX)
        .take(PATH_ENTRIES)
        .map(|dir| {
            let dir = if dir.is_empty() { &b"."[..] } else { dir };
            c_string([dir, b"/", command.as_bytes()].concat())
        })
        .collect()
}

/// A pipe whose end for us does not block; `ours` says which end that is (0 reads, 1 writes).
pub(super) fn pipe(ours: usize) -> io::Result<(OwnedFd, OwnedFd)> {
    let (read, write) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC)?;
    let (mine, theirs) = if ours == 0 {
        (read, write)
    } else {
        (write, read)
    };
    rustix::io::ioctl_fionbio(&mine, true)?;
    Ok((mine, theirs))
}

/// A pseudo terminal of the given size, its other side owned by the user.
pub(super) fn open_terminal(
    size: (u16, u16),
    owner: Option<u32>,
) -> io::Result<(OwnedFd, OwnedFd)> {
    use rustix::pty::{OpenptFlags, grantpt, ioctl_tiocgptpeer, openpt, unlockpt};
    let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC;
    let master = openpt(flags)?;
    grantpt(&master)?;
    unlockpt(&master)?;
    let slave = ioctl_tiocgptpeer(&master, flags)?;
    rustix::termios::tcsetwinsize(&slave, winsize(size.0, size.1))?;
    if let Some(uid) = owner {
        let tty = purr_sys::user::group_id("tty").map(rustix::process::Gid::from_raw);
        rustix::fs::fchown(&slave, Some(rustix::process::Uid::from_raw(uid)), tty)?;
        rustix::fs::fchmod(&slave, rustix::fs::Mode::from_raw_mode(0o620))?;
    }
    rustix::io::ioctl_fionbio(&master, true)?;
    Ok((master, slave))
}

#[cfg(test)]
mod tests {
    use super::*;
    use purr_core::spec::TaskOptions;

    fn plan(stdio: Stdio, id: StepId) -> Plan {
        Plan {
            id,
            name: String::new(),
            argv: Vec::new(),
            cwd: "/w".to_owned(),
            env: Vec::new(),
            umask: 0,
            stdio,
            tasks: TaskOptions::default(),
            layout: Vec::new(),
            cpus_per_task: None,
            limit: None,
            overlap: false,
            extras: std::sync::Arc::default(),
            programs: None,
        }
    }

    fn files(stdin: Option<&str>, stdout: Option<&str>, stderr: Option<&str>) -> Stdio {
        Stdio {
            stdin: stdin.map(Into::into),
            stdout: stdout.map(Into::into),
            stderr: stderr.map(Into::into),
            append: None,
        }
    }

    /// The three targets of a task, written out.
    fn targets(stdio: Stdio, id: StepId, task: u32) -> [String; 3] {
        let names = Names {
            job: 9,
            step: match id {
                StepId::Batch => None,
                StepId::Num(n) => Some(n),
            },
            array: None,
            node: "n1",
            node_index: 0,
            task,
            user: "u",
            name: "j",
            restart: 0,
        };
        let plan = plan(stdio, id);
        [0, 1, 2].map(|stream| match target(&plan, stream, &names) {
            Target::Client => "client".to_owned(),
            Target::Nowhere => "nowhere".to_owned(),
            Target::Stdout => "stdout".to_owned(),
            Target::File(path) => path,
        })
    }

    #[test]
    fn a_batch_script_reads_nothing_and_writes_one_file() {
        let got = targets(files(None, None, None), StepId::Batch, 0);
        assert_eq!(got, ["nowhere", "/w/slurm-9.out", "stdout"]);
        let got = targets(
            files(Some("in"), Some("/o/%x"), Some("/o/j")),
            StepId::Batch,
            0,
        );
        assert_eq!(
            got,
            ["/w/in", "/o/j", "stdout"],
            "the same file is opened once"
        );
        let got = targets(files(None, Some("o"), Some("e%j")), StepId::Batch, 0);
        assert_eq!(got, ["nowhere", "/w/o", "/w/e9"]);
    }

    #[test]
    fn tasks_talk_to_the_client_unless_told_otherwise() {
        let got = targets(files(None, None, None), StepId::Num(0), 3);
        assert_eq!(got, ["client", "client", "client"]);
        let got = targets(files(Some("none"), Some("o.%t"), None), StepId::Num(2), 3);
        assert_eq!(got, ["nowhere", "/w/o.3", "stdout"]);
        let got = targets(files(Some("1"), Some("3"), None), StepId::Num(0), 3);
        assert_eq!(got, ["nowhere", "client", "client"]);
        let got = targets(files(None, Some("none"), Some("e")), StepId::Num(0), 0);
        assert_eq!(got, ["client", "nowhere", "/w/e"]);
    }

    #[test]
    fn commands_are_searched_as_execvp_does() {
        let found = candidates("ls", Some(b"/a::/b")).unwrap();
        let found: Vec<&[u8]> = found.iter().map(CString::as_bytes).collect();
        assert_eq!(found, [&b"/a/ls"[..], b"./ls", b"/b/ls"]);
        assert_eq!(candidates("./x", Some(b"/a")).unwrap().len(), 1);
        assert_eq!(
            parents("/a/b/c.out"),
            [c"/a".to_owned(), c"/a/b".to_owned()]
        );
    }
}
