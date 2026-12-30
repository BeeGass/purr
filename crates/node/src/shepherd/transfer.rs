//! Files on their way to this node, for `sbcast` and `srun --bcast`. A process that is the
//! job's user writes each one, fed with what the client sends; what was sent only for the time
//! of the job is removed when it ends. The shepherd itself never touches the files.

use std::collections::{BTreeSet, VecDeque};
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::time::Duration;

use purr_core::job::{Exit, NodeEnd};
use purr_core::step::{FileSpec, FromStep, ToStep};
use purr_net::poll::Ready;
use purr_sys::process::Exited;
use purr_sys::spawn::{self, Command, Identity, Stream};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use rustix::pipe::{PipeFlags, pipe_with};

use super::client::{Client, PATIENCE};
use super::{Shepherd, Source, Watcher, log, reason};
use crate::cgroup::Group;
use crate::files;

/// The client is not read while this much waits to be written.
const BACKLOG: usize = 1 << 20;
/// Most files on their way at a time.
const MOST: usize = 64;
/// How long removing what was sent may take.
const REMOVAL: Duration = Duration::from_secs(10);

/// What was sent for the time of the job.
#[derive(Default)]
pub(super) struct Sent {
    files: BTreeSet<String>,
    directories: BTreeSet<String>,
}

/// One file on its way.
pub(super) struct Transfer {
    serial: u32,
    client: Option<Client>,
    spec: FileSpec,
    pid: u32,
    /// The token and descriptor that tell of the process's end.
    ended: (u64, OwnedFd),
    /// To the process, until it has all.
    input: Option<(u64, OwnedFd)>,
    watched: bool,
    queue: VecDeque<u8>,
    /// All of the content has come.
    complete: bool,
    /// What the process says went wrong.
    errors: OwnedFd,
}

impl Transfer {
    /// True if its sender is not being read.
    pub(super) fn held_back(&self) -> bool {
        self.client.as_ref().is_some_and(|c| c.input_full)
    }

    fn drop_input(&mut self, watcher: &mut Watcher) {
        if let Some((token, pipe)) = self.input.take() {
            watcher.remove(token, &pipe);
        }
        self.queue.clear();
        // What still comes is read and thrown away, so that the sender is not held up.
        if let Some(client) = &mut self.client {
            client.input_full = false;
            client.watch(watcher);
        }
    }

    /// Writes what waits as far as the process takes it, and tells it the end once all has.
    fn pump(&mut self, watcher: &mut Watcher) {
        let Some((token, pipe)) = &self.input else {
            return;
        };
        while !self.queue.is_empty() {
            let (front, _) = self.queue.as_slices();
            match rustix::io::write(pipe, front) {
                Ok(n) => drop(self.queue.drain(..n)),
                Err(Errno::INTR) => {}
                Err(Errno::AGAIN) => break,
                // It gave up, and says why when it has ended.
                Err(_) => return self.drop_input(watcher),
            }
        }
        if self.queue.is_empty() && self.complete {
            return self.drop_input(watcher);
        }
        let want = !self.queue.is_empty();
        if want != self.watched {
            let (was, now) = ((false, self.watched), (false, want));
            let changed = watcher.poller.change(pipe, *token, was, now);
            self.watched = changed.is_ok() && want;
        }
        if let Some(client) = &mut self.client {
            client.input_full = self.queue.len() > BACKLOG;
            client.watch(watcher);
        }
    }

    /// Takes what the client has sent.
    fn hear(&mut self, watcher: &mut Watcher) {
        let Some(client) = &mut self.client else {
            return;
        };
        loop {
            match client.end.take::<ToStep>() {
                Ok(Some(ToStep::Stdin(data))) if self.input.is_some() => self.queue.extend(data),
                Ok(Some(ToStep::StdinLz4 { raw_len, data })) if self.input.is_some() => {
                    match crate::daemon::file_bcast::decode_lz4_chunk(raw_len, &data) {
                        Ok(decoded) => self.queue.extend(decoded),
                        Err(e) => {
                            let why = format!("malformed LZ4 block: {e}");
                            log(format!("a file's sender sent a {why}"));
                            client.end.queue(&FromStep::Refused(why));
                            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort flush of Refused reply before dropping malformed sender
                            let _ = client.end.flush();
                            watcher.remove(client.token, &client.end);
                            self.client = None;
                            return self.drop_input(watcher);
                        }
                    }
                }
                Ok(Some(ToStep::StdinEnd)) => self.complete = true,
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(e) => {
                    log(format!("a file's sender sent something unknown: {e}"));
                    watcher.remove(client.token, &client.end);
                    self.client = None;
                    return self.drop_input(watcher);
                }
            }
        }
        self.pump(watcher);
    }
}

/// A pipe whose end for us does not block; `ours` says which end that is (0 reads, 1 writes).
fn pipe(ours: usize) -> io::Result<(OwnedFd, OwnedFd)> {
    let (read, write) = pipe_with(PipeFlags::CLOEXEC)?;
    let (mine, theirs) = if ours == 0 {
        (read, write)
    } else {
        (write, read)
    };
    rustix::io::ioctl_fionbio(&mine, true)?;
    Ok((mine, theirs))
}

/// What a pipe holds, without waiting.
fn drained(pipe: &OwnedFd) -> String {
    let mut said = vec![0; 4096];
    let mut at = 0;
    while at < said.len() {
        match rustix::io::read(pipe, &mut said[at..]) {
            Ok(n) if n > 0 => at += n,
            Err(Errno::INTR) => {}
            _ => break,
        }
    }
    said.truncate(at);
    String::from_utf8_lossy(&said).trim_end().to_owned()
}

impl Shepherd {
    /// Starts `purr` as the job's user, to do something with files for it.
    fn helper(
        &self,
        words: &[String],
        stdin: Stream<'_>,
        stderr: Stream<'_>,
        group: Option<BorrowedFd<'_>>,
    ) -> io::Result<spawn::Child> {
        let program = c"/proc/self/exe".to_owned();
        let args = std::iter::once("purr").chain(words.iter().map(String::as_str));
        let args = args.map(super::step::c_string).collect::<io::Result<_>>()?;
        let cred = &self.info.spec.cred;
        let null = Stream::Write {
            path: c"/dev/null".to_owned(),
            truncate: false,
            dirs: Vec::new(),
            through: None,
        };
        spawn::spawn(&Command {
            program: vec![program],
            args,
            env: Vec::new(),
            dir: c"/".to_owned(),
            stdio: [stdin, null, stderr],
            user: self.root.then(|| Identity {
                uid: cred.uid,
                gid: cred.gid,
                groups: self.groups.clone(),
            }),
            umask: 0o077,
            limits: self.info.spec.rlimits.clone(),
            cpus: self.affinity.clone(),
            memory: None,
            niceness: self.niceness,
            cgroup: group,
            terminal: false,
            pid_entry: None,
            tmp_entry: None,
            no_dir_message: Vec::new(),
            exec_message: b"cannot start: ".to_vec(),
            read_back: false,
            view: self.view.as_ref(),
            prolog: None,
            user_prolog: None,
            announce: None,
            keep: None,
        })
    }

    /// Takes a file from a client.
    pub(super) fn receive(
        &mut self,
        serial: u32,
        client: Client,
        spec: FileSpec,
        digest: Option<[u8; 32]>,
    ) {
        if self.ending.is_some() {
            return self.turn_away(client, "Job/step already completing or completed");
        }
        if !spec.path.starts_with('/') {
            return self.turn_away(client, "the file needs a fully qualified path");
        }
        if self.transfers.len() >= MOST {
            return self.turn_away(client, "too many files are on their way");
        }
        match self.start_transfer(serial, spec, digest) {
            Ok(mut transfer) => {
                transfer.client = Some(client);
                transfer.hear(&mut self.watcher);
                self.transfers.push(transfer);
            }
            Err(e) => {
                let why = format!("cannot start the writer: {}", reason(&e));
                self.turn_away(client, &why);
            }
        }
    }

    fn start_transfer(
        &mut self,
        serial: u32,
        spec: FileSpec,
        digest: Option<[u8; 32]>,
    ) -> io::Result<Transfer> {
        let (input, their_input) = pipe(1)?;
        let (errors, their_errors) = pipe(0)?;
        // In the job's cgroup, where its memory is counted; beside the steps.
        let group = self.group.as_ref().map(|job| job.child("files"));
        let group = group.transpose()?;
        let group = group.as_ref().map(Group::dir).transpose()?;
        let mut words = vec!["receive".to_owned()];
        words.extend(files::arguments(&spec));
        if let Some(digest) = digest {
            words.push(purr_net::layer::hex(&digest));
        }
        let stdin = Stream::Fd(their_input.as_fd());
        let stderr = Stream::Fd(their_errors.as_fd());
        let child = self.helper(&words, stdin, stderr, group.as_ref().map(AsFd::as_fd))?;
        let ended = self.watcher.add(&child.pidfd, Source::Exit)?;
        // Watched once something waits to be written.
        let token = self.watcher.reserve(Source::Transfer(serial));
        Ok(Transfer {
            serial,
            client: None,
            spec,
            pid: child.pid,
            ended: (ended, child.pidfd),
            input: Some((token, input)),
            watched: false,
            queue: VecDeque::new(),
            complete: false,
            errors,
        })
    }

    /// The pipe to a writer takes more.
    pub(super) fn transfer_ready(&mut self, serial: u32) {
        if let Some(transfer) = self.transfers.iter_mut().find(|t| t.serial == serial) {
            transfer.pump(&mut self.watcher);
        }
    }

    /// Something happened on the connection of a file's sender. False if `serial` is none.
    pub(super) fn sender_ready(&mut self, serial: u32, event: Ready) -> bool {
        let Some(transfer) = self.transfers.iter_mut().find(|t| t.serial == serial) else {
            return false;
        };
        let Some(client) = &mut transfer.client else {
            return true;
        };
        if event.writable {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort writable flush; disconnect is detected on read
            let _ = client.end.flush();
            client.watch(&mut self.watcher);
        }
        let open = !event.readable || matches!(client.end.fill(), Ok(true));
        transfer.hear(&mut self.watcher);
        if !open && let Some(client) = transfer.client.take() {
            self.watcher.remove(client.token, &client.end);
            // What has not all come is not written.
            if !transfer.complete {
                transfer.drop_input(&mut self.watcher);
            }
        }
        true
    }

    /// A process has ended: true if it was a writer. Its file is there or it says why not.
    pub(super) fn transfer_exited(&mut self, pid: u32, exited: &Exited) -> bool {
        let Some(at) = self.transfers.iter().position(|t| t.pid == pid) else {
            return false;
        };
        let mut transfer = self.transfers.swap_remove(at);
        transfer.drop_input(&mut self.watcher);
        self.watcher.remove(transfer.ended.0, &transfer.ended.1);
        let done = exited.code == 0 && exited.signal == 0;
        if done && transfer.spec.remove {
            let path = transfer.spec.path.clone();
            if transfer.spec.make_dir
                && let Some((dir, _)) = path.rsplit_once('/')
            {
                self.sent.directories.insert(format!("{dir}/"));
            }
            self.sent.files.insert(path);
        }
        if let Some(client) = transfer.client.take() {
            let answer = if done {
                FromStep::Ended {
                    exit: Exit::default(),
                    end: NodeEnd::Ended,
                    note: None,
                }
            } else {
                let said = drained(&transfer.errors);
                let why = if said.is_empty() {
                    "the writer was stopped".to_owned()
                } else {
                    said
                };
                FromStep::Refused(why)
            };
            let mut client = client;
            client.end.queue(&answer);
            self.dismiss(transfer.serial, client, PATIENCE);
        }
        true
    }

    /// The job is over: what has not all come is not written.
    pub(super) fn stop_transfers(&mut self) {
        for transfer in &mut self.transfers {
            if !transfer.complete {
                transfer.drop_input(&mut self.watcher);
            }
        }
    }

    /// Drops the senders that went away while they were not read.
    pub(super) fn drop_silent_senders(&mut self) {
        for transfer in &mut self.transfers {
            let gone = transfer
                .client
                .as_ref()
                .is_some_and(|c| c.input_full && c.hung_up());
            if gone && let Some(client) = transfer.client.take() {
                self.watcher.remove(client.token, &client.end);
                transfer.drop_input(&mut self.watcher);
            }
        }
    }

    /// Removes what was sent for the time of the job, as its user.
    pub(super) fn discard_sent(&mut self) {
        let sent = std::mem::take(&mut self.sent);
        if sent.files.is_empty() {
            return;
        }
        let mut words = vec!["discard".to_owned()];
        words.extend(sent.files);
        words.extend(sent.directories);
        let null = || Stream::Write {
            path: c"/dev/null".to_owned(),
            truncate: false,
            dirs: Vec::new(),
            through: None,
        };
        let child = self.helper(&words, Stream::Read(c"/dev/null".to_owned()), null(), None);
        let child = match child {
            Ok(child) => child,
            Err(e) => return log(format!("cannot remove what was sent: {e}")),
        };
        // A filesystem that hangs must not keep the report from being written.
        let mut fds = [PollFd::new(&child.pidfd, PollFlags::IN)];
        let timeout = Timespec::try_from(REMOVAL).ok();
        if !matches!(poll(&mut fds, timeout.as_ref()), Ok(1..)) {
            log("removing what was sent takes too long");
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort kill of timed-out discard helper
            let _ = purr_sys::process::kill(child.pid as i32, libc::SIGKILL);
        }
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort reap of discard helper
        let _ = purr_sys::process::reap(child.pid);
    }
}
