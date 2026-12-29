//! The server's process: how it is started, what it is given, and what it says as it comes up.

use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use purr_net::Endpoint;
use purr_sys::spawn::{self, Command, Identity, Stream};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;

use super::super::{Failed, c_string, node_trouble};
use super::{Given, Pmi, Process};
use crate::cgroup::Group;
use crate::mpi::proto::{FromServer, Serve, ToServer, Variables};
use crate::shepherd::{Shepherd, Source};

/// How long a PMIx server may take to come up.
const PATIENCE: Duration = Duration::from_secs(30);
/// Most that a server may use of memory, where cgroups limit it: far more than the data of any
/// step takes, and little enough to leave the rest of the job alone.
const MEMORY: u64 = 1 << 30;
/// Descriptors in one message.
const AT_ONCE: usize = 8;

/// The environment that a server starts with.
fn server_env(home: &str) -> Vec<std::ffi::CString> {
    let mut env: Vec<(Vec<u8>, Vec<u8>)> = vec![
        (b"PATH".to_vec(), b"/usr/local/bin:/usr/bin:/bin".to_vec()),
        (b"HOME".to_vec(), home.as_bytes().to_vec()),
        // Node lists are kept as text, which every version of libpmix reads.
        (b"PMIX_MCA_preg".to_vec(), b"native".to_vec()),
    ];
    // What the site has set for libpmix, and for the hwloc that it looks at the machine with,
    // in the daemon's environment.
    for (name, value) in std::env::vars_os() {
        let (name, value) = (name.into_encoded_bytes(), value.into_encoded_bytes());
        let wanted = name.starts_with(b"PMIX_")
            || name.starts_with(b"HWLOC_")
            || [&b"LD_LIBRARY_PATH"[..], b"TMPDIR"].contains(&&name[..]);
        if wanted {
            env.retain(|e| e.0 != name);
            env.push((name, value));
        }
    }
    let entry = |(mut name, value): (Vec<u8>, Vec<u8>)| {
        name.push(b'=');
        name.extend(value);
        std::ffi::CString::new(name).ok()
    };
    env.into_iter().filter_map(entry).collect()
}

impl Shepherd {
    /// Starts a PMIx server and waits until it says where the tasks find it.
    pub(super) fn serve_pmix(
        &mut self,
        serial: u32,
        pmi: &mut Pmi,
        major: Option<u32>,
    ) -> Result<(), Failed> {
        let dir = self.dir.join(format!("pmix.{}", pmi.setup.step));
        crate::spool::make_dir(&dir, 0o700).map_err(node_trouble)?;
        pmi.dir = Some(dir.clone());
        if self.root {
            let cred = &self.info.spec.cred;
            let uid = rustix::process::Uid::from_raw(cred.uid);
            let gid = rustix::process::Gid::from_raw(cred.gid);
            rustix::fs::chown(&dir, Some(uid), Some(gid)).map_err(|e| node_trouble(e.into()))?;
        }
        let dir = dir.to_str().map(str::to_owned);
        let dir = dir.ok_or_else(|| io::Error::other("the spool directory is not valid UTF-8"))?;
        pmi.setup.serve = Serve::Pmix { major, dir };
        self.start_server(serial, pmi).map_err(node_trouble)?;
        let variables = Self::wait_ready(pmi)?;
        for variables in variables {
            let variables = variables
                .into_iter()
                .map(|(k, v)| (String::from_utf8_lossy(&k).into_owned(), v));
            pmi.given.push(Given {
                socket: None,
                variables: variables.collect(),
            });
        }
        Ok(())
    }

    /// Starts the server of a step and tells it what it serves.
    fn start_server(&mut self, serial: u32, pmi: &mut Pmi) -> io::Result<()> {
        if let Some(job) = &self.group {
            let group = job.child(&format!("pmi_{}", pmi.setup.step))?;
            if self.order.cgroups.as_ref().is_some_and(|t| t.memory) {
                group.set("memory.max", &MEMORY.to_string())?;
                // A kernel without swap has no such file.
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort swap cap; kernel without swap lacks memory.swap.max
                let _ = group.set("memory.swap.max", "0");
            }
            pmi.group = Some(group);
        }
        let group = pmi.group.as_ref().map(Group::dir).transpose()?;
        let (ours, theirs) = UnixStream::pair()?;
        let cred = &self.info.spec.cred;
        let home = purr_sys::user::by_uid(cred.uid).map_or_else(|| "/".to_owned(), |u| u.home);
        let stderr = io::stderr();
        let child = spawn::spawn(&Command {
            program: vec![c_string("/proc/self/exe")?],
            args: vec![c_string("purr")?, c_string("pmi")?],
            env: server_env(&home),
            dir: c_string("/")?,
            stdio: [
                Stream::Fd(theirs.as_fd()),
                Stream::Write {
                    path: c_string("/dev/null")?,
                    truncate: false,
                    dirs: Vec::new(),
                    through: None,
                },
                Stream::Fd(stderr.as_fd()),
            ],
            user: self.root.then(|| Identity {
                uid: cred.uid,
                gid: cred.gid,
                groups: self.groups.clone(),
            }),
            umask: 0o077,
            limits: Vec::new(),
            cpus: Vec::new(),
            memory: None,
            niceness: None,
            cgroup: group.as_ref().map(AsFd::as_fd),
            terminal: false,
            pid_entry: None,
            tmp_entry: None,
            no_dir_message: Vec::new(),
            exec_message: b"purr: cannot start the PMI server: ".to_vec(),
            read_back: false,
            view: None,
            prolog: None,
            user_prolog: None,
            announce: None,
            keep: None,
        })?;
        let mut end = Endpoint::new(ours)?;
        end.queue(&ToServer::Setup(pmi.setup.clone()));
        end.flush()?;
        let token = self.watcher.add(&end, Source::Pmi(serial))?;
        pmi.server = Some(Process {
            end,
            token,
            pidfd: child.pidfd,
        });
        Ok(())
    }

    /// Waits for a PMIx server to say what the tasks need.
    fn wait_ready(pmi: &mut Pmi) -> Result<Variables, Failed> {
        let server = pmi.server.as_mut();
        let server = server.ok_or_else(|| node_trouble(io::Error::other("no PMI server")))?;
        let until = Instant::now() + PATIENCE;
        loop {
            match server.end.take::<FromServer>() {
                Ok(Some(FromServer::Ready(variables))) => return Ok(variables),
                Ok(Some(FromServer::Failed(why))) => return Err(io::Error::other(why).into()),
                Ok(Some(FromServer::Up(_))) => continue,
                Ok(None) => {}
                Err(e) => return Err(node_trouble(e.into())),
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                let why = "the PMI server does not come up";
                return Err(node_trouble(io::Error::new(io::ErrorKind::TimedOut, why)));
            }
            let mut fds = [PollFd::new(&server.end, PollFlags::IN)];
            let left = Timespec::try_from(left).unwrap_or_default();
            if let Err(e) = poll(&mut fds, Some(&left))
                && e != Errno::INTR
            {
                return Err(node_trouble(e.into()));
            }
            if !matches!(server.end.fill(), Ok(true)) && server.end.buffered() == 0 {
                let why = "the PMI server ended, see the shepherd's log";
                return Err(node_trouble(io::Error::other(why)));
            }
        }
    }

    /// Starts the server and hands it the sockets of the tasks that may still speak.
    pub(super) fn hand_over(&mut self, serial: u32, pmi: &mut Pmi) -> io::Result<()> {
        self.start_server(serial, pmi)?;
        let waiting = std::mem::take(&mut pmi.waiting);
        let Some(server) = &mut pmi.server else {
            return Ok(());
        };
        let mut sockets = waiting.into_iter();
        loop {
            let (mut tasks, mut fds) = (Vec::new(), Vec::new());
            for (index, token, socket) in sockets.by_ref().take(AT_ONCE) {
                self.watcher.remove(token, &socket);
                tasks.push(index);
                fds.push(OwnedFd::from(socket));
            }
            if tasks.is_empty() {
                break;
            }
            server.end.queue_with(&ToServer::Tasks(tasks), fds);
        }
        server.end.flush()?;
        server.watch(&mut self.watcher)
    }
}
