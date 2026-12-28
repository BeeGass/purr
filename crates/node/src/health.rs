//! `HealthCheckProgram`: a program of the site's that the node daemon runs, as itself, when the
//! node joins and every `HealthCheckInterval` after that. What it finds it has to act on itself,
//! usually with `scontrol`. It is only started here, and ended if it takes more than a minute.

use std::ffi::{CString, OsStr, OsString};
use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use purr_core::cluster::NodeParams;
use purr_net::paths;
use purr_net::poll::Poller;
use purr_sys::spawn::{self, Command, Note, Stream};

use crate::cgroup::Group;
use crate::daemon::log;
use crate::env::Env;

/// How long it may take, as under Slurm.
const PATIENCE: Duration = Duration::from_secs(60);
/// Its cgroup, beside those of the jobs.
const GROUP: &str = "health";

#[derive(Debug)]
struct Running {
    pid: u32,
    pidfd: OwnedFd,
    status: UnixStream,
    kill_at: Instant,
}

// GUARDRAIL-ALLOW(DA-SECRET-DEBUG): owner=API-AUDIT reason=token is a u64 poller registration id, not a secret
#[derive(Debug)]
pub(crate) struct Health {
    /// The number of its watch in the daemon's poller.
    token: u64,
    env: Vec<CString>,
    /// The cgroup tree it gets a group of its own in.
    tree: Option<Group>,
    /// The program and how often it runs; none where there is nothing to run.
    wanted: Option<(String, Duration)>,
    due: Instant,
    running: Option<Running>,
    /// What was last said of it, so that each thing is logged once.
    said: String,
}

/// The daemon's environment, with what the site's scripts look for.
fn environment(node: &str, run_dir: &Path) -> Vec<CString> {
    let own = std::env::vars_os().flat_map(|(mut name, value)| {
        name.push("=");
        name.push(value);
        name.push("\0");
        name.into_vec()
    });
    let mut env = Env::from_block(&own.collect::<Vec<u8>>());
    env.set("HOSTNAME", node);
    env.set("SLURMD_NODENAME", node);
    if run_dir != Path::new(paths::SYSTEM_RUN_DIR) {
        env.set(paths::RUN_DIR_VAR, run_dir.as_os_str().as_bytes());
    }
    // Scripts call `scontrol` by its name, which is installed beside this program.
    let beside = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(PathBuf::from));
    let mut path = beside.map_or_else(OsString::new, PathBuf::into_os_string);
    let rest = std::env::var_os("PATH").unwrap_or_else(|| {
        OsStr::new("/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin").to_owned()
    });
    path.push(":");
    path.push(rest);
    env.set("PATH", path.as_bytes());
    env.strings([]).0
}

impl Health {
    pub(crate) fn new(token: u64, node: &str, run_dir: &Path, tree: Option<Group>) -> Self {
        Self {
            token,
            env: environment(node, run_dir),
            tree,
            wanted: None,
            due: Instant::now(),
            running: None,
            said: String::new(),
        }
    }

    /// Takes the settings of a registration. A change acts at once.
    pub(crate) fn set(&mut self, params: &NodeParams, now: Instant) {
        let every = Duration::from_millis(u64::try_from(params.health_every.0).unwrap_or(0));
        let program = params.health_check.as_ref().filter(|p| !p.is_empty());
        let wanted = program
            .filter(|_| !every.is_zero())
            .map(|p| (p.clone(), every));
        if wanted != self.wanted {
            self.wanted = wanted;
            self.due = now;
            self.said.clear();
        }
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        match &self.running {
            Some(run) => Some(run.kill_at),
            None => self.wanted.as_ref().map(|_| self.due),
        }
    }

    fn say(&mut self, what: String) {
        if self.said != what {
            log(format!("health check: {what}"));
            self.said = what;
        }
    }

    /// Starts it when it is due, and ends one that takes too long.
    pub(crate) fn tick(&mut self, poller: &Poller, now: Instant) {
        if let Some(run) = &mut self.running {
            if run.kill_at <= now {
                run.kill_at = now + PATIENCE;
                let pid = run.pid;
                self.kill(pid);
                self.say("it took more than 60 seconds and was killed".to_owned());
            }
            return;
        }
        let Some((program, every)) = self.wanted.clone() else {
            return;
        };
        if self.due > now {
            return;
        }
        self.due = now + every;
        match self.start(&program) {
            Ok(run) => match poller.add(&run.pidfd, self.token, false) {
                Ok(()) => self.running = Some(run),
                Err(e) => {
                    self.kill(run.pid);
                    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort reap after poller registration failure
                    let _ = purr_sys::process::reap(run.pid);
                    self.say(format!("cannot watch {program}: {e}"));
                }
            },
            Err(e) => self.say(format!("cannot run {program}: {e}")),
        }
    }

    fn start(&self, program: &str) -> io::Result<Running> {
        let name = CString::new(program).map_err(io::Error::other)?;
        let group = self.tree.as_ref().map(|t| t.child(GROUP)).transpose()?;
        // Nothing that a daemon before this one started stays in it.
        if let Some(group) = &group {
            group.kill();
        }
        let dir = group.as_ref().map(Group::dir).transpose()?;
        let null = || Stream::Write {
            path: c"/dev/null".to_owned(),
            truncate: false,
            dirs: Vec::new(),
            through: None,
        };
        let child = spawn::spawn(&Command {
            program: vec![name.clone()],
            args: vec![name],
            env: self.env.clone(),
            dir: c"/".to_owned(),
            stdio: [Stream::Read(c"/dev/null".to_owned()), null(), null()],
            user: None,
            umask: 0o022,
            limits: Vec::new(),
            cpus: Vec::new(),
            memory: None,
            niceness: None,
            cgroup: dir.as_ref().map(std::os::fd::AsFd::as_fd),
            terminal: false,
            pid_entry: None,
            tmp_entry: None,
            no_dir_message: Vec::new(),
            exec_message: Vec::new(),
            read_back: false,
            view: None,
            prolog: None,
            user_prolog: None,
            announce: None,
            keep: None,
        })?;
        Ok(Running {
            pid: child.pid,
            pidfd: child.pidfd,
            status: child.status,
            kill_at: Instant::now() + PATIENCE,
        })
    }

    /// Ends it and what it started: its process group, and its cgroup.
    fn kill(&self, pid: u32) {
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort process-group kill; process may already have exited
        let _ = purr_sys::process::kill(-(pid as i32), libc::SIGKILL);
        if let Some(tree) = &self.tree
            && let Ok(group) = tree.child(GROUP)
        {
            group.kill();
        }
    }

    /// Takes the end of the one that runs.
    pub(crate) fn ended(&mut self, poller: &Poller) {
        let Some(run) = self.running.take() else {
            return;
        };
        let exited = match purr_sys::process::reap(run.pid) {
            Ok(Some(exited)) => exited,
            Ok(None) => {
                self.running = Some(run);
                return;
            }
            Err(e) => {
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort poller cleanup after reap error
                let _ = poller.remove(&run.pidfd);
                return self.say(format!("lost track of it: {e}"));
            }
        };
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort poller cleanup after process exit
        let _ = poller.remove(&run.pidfd);
        let mut notes = Vec::new();
        // What it could not do, it has said.
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort read of child status notes
        let _ = spawn::notes(&run.status, false, &mut notes);
        let failed = notes.into_iter().find_map(|note| match note {
            Note::Failed(_, e) => Some(e),
            Note::Stdout(_) | Note::Stderr(_) | Note::Readable(_) | Note::Opened => None,
        });
        let program = self.wanted.as_ref().map_or("it", |w| w.0.as_str());
        match (failed, exited.code, exited.signal) {
            (Some(e), ..) => {
                let what = format!("cannot run {program}: {e}");
                self.say(what);
            }
            (None, 0, 0) => self.said.clear(),
            (None, code, 0) => self.say(format!("it ended with status {code}")),
            // Said when it was killed.
            (None, _, _) => {}
        }
    }

    /// The daemon stops: nothing it started stays behind.
    pub(crate) fn stop(&mut self) {
        if let Some(run) = self.running.take() {
            self.kill(run.pid);
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort reap on daemon stop
            let _ = purr_sys::process::reap(run.pid);
        }
        if let Some(tree) = &self.tree
            && let Ok(group) = tree.child(GROUP)
        {
            // Fails while something stuck is still in it.
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort cgroup removal on daemon stop
            let _ = group.remove();
        }
    }
}

#[cfg(test)]
mod tests;
