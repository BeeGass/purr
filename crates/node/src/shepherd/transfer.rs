//! Files on their way to this node, for `sbcast` and `srun --bcast`. When running as root,
//! with a throwaway mount view, or verifying a SHA-256 layer digest, a `purr receive` helper
//! writes the file. Unprivileged shepherds already running as the job owner stream directly
//! via [`files::DirectFileWriter`], avoiding `fork+execve`. Incoming `Knock::FileRelay`
//! streams are also fanned out concurrently across K-ary child subtrees without re-compressing.

use std::collections::{BTreeSet, HashSet, VecDeque};
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::time::Duration;

use purr_core::job::{Exit, NodeEnd};
use purr_core::step::{FileRelaySpec, FileSpec, FromStep, Knock, ToStep, partition_relay_targets};
use purr_net::Conn;
use purr_net::poll::{Ready, Waker};
use purr_sys::process::Exited;
use purr_sys::spawn::{self, Command, Identity, Stream};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use rustix::pipe::{PipeFlags, pipe_with};

use super::client::{Client, PATIENCE};
use super::{Shepherd, Source, Watcher, log, reason};
use crate::cgroup::Group;
use crate::files::{self, DirectFileWriter};

/// The client is not read while this much waits to be written to a helper subprocess.
const BACKLOG: usize = 1 << 20;
/// Bounded frame queue depth per child relay thread.
const RELAY_CHANNEL_DEPTH: usize = 32;
/// Pending-frame threshold that triggers client read backpressure for a slow relay child.
const RELAY_BACKLOG_FRAMES: usize = 16;
/// How long each relayed child connection may wait for reads or writes.
const RELAY_TIMEOUT: Duration = Duration::from_mins(1);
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

/// Subprocess writer state (`purr receive`).
struct HelperWriter {
    pid: u32,
    /// The token and descriptor that tell of the process's end.
    ended: (u64, OwnedFd),
    /// To the process, until it has all.
    input: Option<(u64, OwnedFd)>,
    watched: bool,
    queue: VecDeque<u8>,
    /// What the process says went wrong.
    errors: OwnedFd,
}

impl HelperWriter {
    fn drop_input(&mut self, watcher: &mut Watcher) {
        if let Some((token, pipe)) = self.input.take() {
            watcher.remove(token, &pipe);
        }
        self.queue.clear();
    }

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
        let want = !self.queue.is_empty();
        if want != self.watched {
            let (was, now) = ((false, self.watched), (false, want));
            let changed = watcher.poller.change(pipe, *token, was, now);
            self.watched = changed.is_ok() && want;
        }
    }

    fn held_back(&self) -> bool {
        self.queue.len() > BACKLOG
    }
}

/// Local write backend for one transfer.
enum Writer {
    /// Fast in-process writer for unprivileged shepherds matching the job owner.
    Direct(DirectFileWriter),
    /// Isolated `purr receive` subprocess (root, mount view, or layer digest verification).
    Helper(HelperWriter),
    /// Local write completed (or aborted/failed) with the recorded outcome.
    Done(Result<(), String>),
}

/// One downstream child leg of a [`RelayFanout`].
struct ChildRelay {
    tx: SyncSender<Arc<ToStep>>,
    pending: VecDeque<Arc<ToStep>>,
    wake_when_room: Arc<AtomicBool>,
    disconnected: bool,
}

impl ChildRelay {
    fn try_push(&mut self, frame: Arc<ToStep>) -> Option<Arc<ToStep>> {
        match self.tx.try_send(frame) {
            Ok(()) => None,
            Err(TrySendError::Disconnected(_)) => {
                self.disconnected = true;
                None
            }
            Err(TrySendError::Full(returned)) => {
                // Store-then-retry prevents losing a wakeup if the worker drained concurrently.
                self.wake_when_room.store(true, Ordering::Release);
                match self.tx.try_send(returned) {
                    Ok(()) => {
                        self.wake_when_room.store(false, Ordering::Release);
                        None
                    }
                    Err(TrySendError::Disconnected(_)) => {
                        self.wake_when_room.store(false, Ordering::Release);
                        self.disconnected = true;
                        None
                    }
                    Err(TrySendError::Full(still_full)) => Some(still_full),
                }
            }
        }
    }

    fn enqueue(&mut self, frame: Arc<ToStep>) {
        if self.disconnected {
            return;
        }
        if !self.pending.is_empty() {
            self.pending.push_back(frame);
            return;
        }
        if let Some(still_full) = self.try_push(frame) {
            self.pending.push_back(still_full);
        }
    }

    fn drain_pending(&mut self) {
        if self.disconnected {
            self.pending.clear();
            return;
        }
        while let Some(frame) = self.pending.pop_front() {
            if let Some(still_full) = self.try_push(frame) {
                self.pending.push_front(still_full);
                return;
            }
            if self.disconnected {
                self.pending.clear();
                return;
            }
        }
    }

    fn held_back(&self) -> bool {
        !self.disconnected && self.pending.len() >= RELAY_BACKLOG_FRAMES
    }
}

/// Non-blocking K-ary subtree relay fan-out sharing `Arc<ToStep>` frames across child legs.
struct RelayFanout {
    done: Waker,
    done_token: u64,
    closed: bool,
    children: Vec<ChildRelay>,
    results_rx: mpsc::Receiver<Result<(), String>>,
    remaining: usize,
    errors: Vec<String>,
}

impl RelayFanout {
    fn start(
        watcher: &mut Watcher,
        serial: u32,
        gate: PathBuf,
        spec: &FileSpec,
        treewidth: u16,
        targets: &[String],
    ) -> io::Result<Self> {
        let groups = partition_relay_targets(targets, treewidth);
        let done = Waker::new()?;
        let done_token = watcher.add(&done, Source::Transfer(serial))?;
        let (results_tx, results_rx) = mpsc::channel();
        let remaining_atomic = Arc::new(AtomicUsize::new(groups.len()));
        let mut children = Vec::with_capacity(groups.len().min(1024));

        for (child_node, grand_targets) in groups {
            let (tx, rx) = mpsc::sync_channel::<Arc<ToStep>>(RELAY_CHANNEL_DEPTH);
            let wake_when_room = Arc::new(AtomicBool::new(false));
            let worker_wake = Arc::clone(&wake_when_room);
            let worker_done = done.clone();
            let worker_remaining = Arc::clone(&remaining_atomic);
            let worker_results = results_tx.clone();
            let worker_gate = gate.clone();
            let child_knock = if grand_targets.is_empty() {
                Knock::File(Box::new(spec.clone()))
            } else {
                Knock::FileRelay(Box::new(FileRelaySpec {
                    spec: spec.clone(),
                    treewidth: treewidth.max(1),
                    targets: grand_targets,
                }))
            };
            let spawn_res = std::thread::Builder::new()
                .name("sbcast-relay".into())
                .spawn(move || {
                    let result = run_relay_leg(
                        &worker_gate,
                        &child_node,
                        &child_knock,
                        &rx,
                        &worker_wake,
                        &worker_done,
                    );
                    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=receiver may already be dropped when parent aborted
                    let _ = worker_results.send(result);
                    if worker_remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
                        worker_done.wake();
                    }
                });
            if let Err(err) = spawn_res {
                // Clean up already-spawned children and watcher token before returning error.
                drop(children);
                watcher.remove(done_token, &done);
                return Err(err);
            }
            children.push(ChildRelay {
                tx,
                pending: VecDeque::new(),
                wake_when_room,
                disconnected: false,
            });
        }

        Ok(Self {
            done,
            done_token,
            closed: false,
            remaining: children.len(),
            children,
            results_rx,
            errors: Vec::new(),
        })
    }

    fn send_frame(&mut self, frame: Arc<ToStep>) {
        for child in &mut self.children {
            child.enqueue(Arc::clone(&frame));
        }
    }

    fn poll(&mut self) {
        self.done.clear();
        for child in &mut self.children {
            child.drain_pending();
        }
        while let Ok(result) = self.results_rx.try_recv() {
            self.remaining = self.remaining.saturating_sub(1);
            if let Err(why) = result {
                self.errors.push(why);
            }
        }
    }

    fn held_back(&self) -> bool {
        self.children.iter().any(ChildRelay::held_back)
    }

    fn is_finished(&self) -> bool {
        self.remaining == 0
    }

    fn outcome(&mut self) -> Result<(), String> {
        if self.errors.is_empty() {
            Ok(())
        } else {
            Err(self.errors.join("; "))
        }
    }

    fn close(&mut self, watcher: &mut Watcher) {
        self.children.clear();
        if !self.closed {
            self.closed = true;
            watcher.remove(self.done_token, &self.done);
        }
    }
}

/// Runs one downstream child relay leg through the local `gate.sock` tunnel.
fn run_relay_leg(
    gate: &Path,
    child_node: &str,
    knock: &Knock,
    rx: &mpsc::Receiver<Arc<ToStep>>,
    wake_when_room: &AtomicBool,
    done: &Waker,
) -> Result<(), String> {
    let mut conn = Conn::connect(gate).map_err(|e| format!("{child_node}: {}", reason(&e)))?;
    let stream = conn.stream();
    stream
        .set_read_timeout(Some(RELAY_TIMEOUT))
        .and_then(|()| stream.set_write_timeout(Some(RELAY_TIMEOUT)))
        .map_err(|e| format!("{child_node}: {}", reason(&e)))?;
    conn.queue(child_node);
    conn.send(knock)
        .map_err(|e| format!("{child_node}: {}", reason(&e)))?;

    let mut send_err: Option<io::Error> = None;
    loop {
        let Ok(frame) = rx.recv() else {
            // Parent aborted before `StdinEnd`; drop connection so child unlinks its temp file.
            return Err(format!("{child_node}: relay aborted"));
        };
        if wake_when_room.swap(false, Ordering::AcqRel) {
            done.wake();
        }
        let is_end = matches!(*frame, ToStep::StdinEnd);
        if let Err(err) = conn.send(&*frame) {
            send_err = Some(err);
            break;
        }
        if is_end {
            break;
        }
    }

    match conn.recv::<FromStep>() {
        Ok(Some(FromStep::Ended { .. })) => Ok(()),
        Ok(Some(FromStep::Refused(why))) => Err(format!("{child_node}: {why}")),
        Ok(_) => Err(format!(
            "{child_node}: {}",
            send_err.map_or_else(|| "the node hung up".to_owned(), |e| reason(&e))
        )),
        Err(err) => Err(format!("{child_node}: {}", reason(&err))),
    }
}

/// One file on its way (with optional K-ary subtree relay fan-out).
pub(super) struct Transfer {
    serial: u32,
    client: Option<Client>,
    spec: FileSpec,
    writer: Writer,
    relay: Option<RelayFanout>,
    /// All of the content has come (or transfer terminated locally).
    complete: bool,
    /// `StdinEnd` arrived while `Writer::Helper` was still flushing/committing locally.
    relay_end_pending: bool,
}

impl Transfer {
    /// True if its sender is not being read.
    pub(super) fn held_back(&self) -> bool {
        self.client.as_ref().is_some_and(|c| c.input_full)
    }

    fn helper_pid(&self) -> Option<u32> {
        match &self.writer {
            Writer::Helper(helper) => Some(helper.pid),
            Writer::Direct(_) | Writer::Done(_) => None,
        }
    }

    fn is_finished(&self) -> bool {
        matches!(self.writer, Writer::Done(_))
            && self.relay.as_ref().is_none_or(RelayFanout::is_finished)
    }

    fn update_backpressure(&mut self, watcher: &mut Watcher) {
        let helper_full = matches!(&self.writer, Writer::Helper(h) if h.held_back());
        let relay_full = self.relay.as_ref().is_some_and(RelayFanout::held_back);
        if let Some(client) = &mut self.client {
            client.input_full = helper_full || relay_full;
            client.watch(watcher);
        }
    }

    fn abort(&mut self, watcher: &mut Watcher, why: &str) {
        self.complete = true;
        if let Some(mut relay) = self.relay.take() {
            relay.close(watcher);
        }
        match &mut self.writer {
            Writer::Direct(_) => {
                self.writer = Writer::Done(Err(why.to_owned()));
            }
            Writer::Helper(helper) => {
                helper.drop_input(watcher);
            }
            Writer::Done(_) => {}
        }
        self.update_backpressure(watcher);
    }

    fn fail_malformed(&mut self, watcher: &mut Watcher, why: String) {
        self.complete = true;
        if let Some(mut relay) = self.relay.take() {
            relay.close(watcher);
        }
        match &mut self.writer {
            Writer::Direct(_) => {
                self.writer = Writer::Done(Err(why));
            }
            Writer::Helper(helper) => {
                helper.drop_input(watcher);
                if let Some(mut client) = self.client.take() {
                    client.end.queue(&FromStep::Refused(why));
                    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort flush of Refused reply before dropping malformed sender
                    let _ = client.end.flush();
                    watcher.remove(client.token, &client.end);
                }
            }
            Writer::Done(_) => {}
        }
    }

    fn pump(&mut self, watcher: &mut Watcher) {
        if let Writer::Helper(helper) = &mut self.writer {
            helper.pump(watcher);
            if helper.queue.is_empty() && self.complete {
                helper.drop_input(watcher);
            }
        }
        if let Some(relay) = &mut self.relay {
            relay.poll();
        }
        self.update_backpressure(watcher);
    }

    fn write_and_relay(
        &mut self,
        watcher: &mut Watcher,
        decoded: Option<&[u8]>,
        frame: ToStep,
    ) -> bool {
        let bytes = match (decoded, &frame) {
            (Some(bytes), _) => bytes,
            (None, ToStep::Stdin(bytes)) => bytes.as_slice(),
            (None, _) => &[],
        };
        match &mut self.writer {
            Writer::Direct(direct) => {
                if let Err(err) = direct.write_chunk(bytes) {
                    let why = reason(&err);
                    self.abort(watcher, &why);
                    return false;
                }
            }
            Writer::Helper(helper) if helper.input.is_some() => {
                helper.queue.extend(bytes.iter().copied());
            }
            Writer::Helper(_) | Writer::Done(_) => {}
        }
        if let Some(relay) = &mut self.relay {
            relay.send_frame(Arc::new(frame));
        }
        true
    }

    /// Takes what the client has sent.
    fn hear(&mut self, watcher: &mut Watcher) {
        loop {
            let next = match &mut self.client {
                Some(client) => client.end.take::<ToStep>(),
                None => return,
            };
            match next {
                Ok(Some(frame @ ToStep::Stdin(_))) => {
                    if self.complete {
                        continue;
                    }
                    if !self.write_and_relay(watcher, None, frame) {
                        return;
                    }
                }
                Ok(Some(ToStep::StdinLz4 { raw_len, data })) => {
                    if self.complete {
                        continue;
                    }
                    // Validate and decompress locally before relaying the original compressed
                    // frame onward, ensuring malformed LZ4 never amplifies across the tree.
                    let decoded = match crate::daemon::file_bcast::decode_lz4_chunk(raw_len, &data)
                    {
                        Ok(bytes) => bytes,
                        Err(e) => {
                            let why = format!("malformed LZ4 block: {e}");
                            log(format!("a file's sender sent a {why}"));
                            self.fail_malformed(watcher, why);
                            return;
                        }
                    };
                    let frame = ToStep::StdinLz4 { raw_len, data };
                    if !self.write_and_relay(watcher, Some(&decoded), frame) {
                        return;
                    }
                }
                Ok(Some(ToStep::StdinEnd)) => {
                    if self.complete {
                        continue;
                    }
                    self.complete = true;
                    match &self.writer {
                        Writer::Direct(_) => {
                            let prev = std::mem::replace(&mut self.writer, Writer::Done(Ok(())));
                            if let Writer::Direct(direct) = prev {
                                match direct.finish() {
                                    Ok(()) => {
                                        self.writer = Writer::Done(Ok(()));
                                        if let Some(relay) = &mut self.relay {
                                            relay.send_frame(Arc::new(ToStep::StdinEnd));
                                        }
                                    }
                                    Err(err) => {
                                        self.writer = Writer::Done(Err(reason(&err)));
                                        if let Some(mut relay) = self.relay.take() {
                                            relay.close(watcher);
                                        }
                                    }
                                }
                            }
                        }
                        Writer::Helper(_) => {
                            // Defer `ToStep::StdinEnd` to K-ary relay children until `purr receive`
                            // verifies length/SHA-256 and exits cleanly in `transfer_exited`.
                            self.relay_end_pending = true;
                        }
                        Writer::Done(Ok(())) => {
                            if let Some(relay) = &mut self.relay {
                                relay.send_frame(Arc::new(ToStep::StdinEnd));
                            }
                        }
                        Writer::Done(Err(_)) => {}
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(e) => {
                    log(format!("a file's sender sent something unknown: {e}"));
                    if let Some(client) = self.client.take() {
                        watcher.remove(client.token, &client.end);
                    }
                    self.abort(watcher, "the transfer was cut short");
                    return;
                }
            }
        }
        self.pump(watcher);
    }

    fn close_resources(&mut self, watcher: &mut Watcher) {
        if let Writer::Helper(helper) = &mut self.writer {
            helper.drop_input(watcher);
            watcher.remove(helper.ended.0, &helper.ended.1);
        }
        if let Some(mut relay) = self.relay.take() {
            relay.close(watcher);
        }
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

    fn sanitize_relay_targets(&self, raw: Vec<String>) -> Vec<String> {
        let own = self.info.peers.get(self.rank).map(|p| p.name.as_str());
        let peers: HashSet<&str> = self.info.peers.iter().map(|p| p.name.as_str()).collect();
        let mut seen = HashSet::with_capacity(raw.len());
        raw.into_iter()
            .filter(|name| {
                own != Some(name.as_str())
                    && peers.contains(name.as_str())
                    && seen.insert(name.clone())
            })
            .collect()
    }

    /// Takes a file from a client, optionally relaying frames onward to a K-ary subtree.
    pub(super) fn receive(
        &mut self,
        serial: u32,
        client: Client,
        spec: FileSpec,
        digest: Option<[u8; 32]>,
        relay_req: Option<(u16, Vec<String>)>,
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
        let relay_plan = relay_req.and_then(|(treewidth, raw_targets)| {
            let targets = self.sanitize_relay_targets(raw_targets);
            (!targets.is_empty()).then_some((treewidth, targets))
        });
        let gate = purr_net::paths::gate(&self.order.run_dir);
        if relay_plan.is_some() && !gate.exists() {
            return self.turn_away(client, "relay gate unavailable");
        }
        let use_direct = !self.root
            && rustix::process::geteuid().as_raw() == self.info.spec.cred.uid
            && self.view.is_none()
            && digest.is_none();
        let writer = if use_direct {
            match DirectFileWriter::open(spec.clone()) {
                Ok(direct) => Writer::Direct(direct),
                Err(err) => return self.turn_away(client, &reason(&err)),
            }
        } else {
            match self.start_helper_writer(serial, &spec, digest) {
                Ok(helper) => Writer::Helper(helper),
                Err(err) => {
                    let why = format!("cannot start the writer: {}", reason(&err));
                    return self.turn_away(client, &why);
                }
            }
        };
        let relay = match relay_plan {
            Some((treewidth, targets)) => {
                match RelayFanout::start(
                    &mut self.watcher,
                    serial,
                    gate,
                    &spec,
                    treewidth,
                    &targets,
                ) {
                    Ok(fanout) => Some(fanout),
                    Err(err) => {
                        let mut failed = Transfer {
                            serial,
                            client: Some(client),
                            spec,
                            writer,
                            relay: None,
                            complete: true,
                            relay_end_pending: false,
                        };
                        failed.close_resources(&mut self.watcher);
                        let why = format!("cannot start relay: {}", reason(&err));
                        if let Some(client) = failed.client.take() {
                            self.turn_away(client, &why);
                        }
                        return;
                    }
                }
            }
            None => None,
        };
        let mut transfer = Transfer {
            serial,
            client: Some(client),
            spec,
            writer,
            relay,
            complete: false,
            relay_end_pending: false,
        };
        transfer.hear(&mut self.watcher);
        if transfer.is_finished() {
            self.complete_transfer(transfer);
        } else {
            self.transfers.push(transfer);
        }
    }

    fn start_helper_writer(
        &mut self,
        serial: u32,
        spec: &FileSpec,
        digest: Option<[u8; 32]>,
    ) -> io::Result<HelperWriter> {
        let (input, their_input) = pipe(1)?;
        let (errors, their_errors) = pipe(0)?;
        // In the job's cgroup, where its memory is counted; beside the steps.
        let group = self.group.as_ref().map(|job| job.child("files"));
        let group = group.transpose()?;
        let group = group.as_ref().map(Group::dir).transpose()?;
        let mut words = vec!["receive".to_owned()];
        words.extend(files::arguments(spec));
        if let Some(digest) = digest {
            words.push(purr_net::layer::hex(&digest));
        }
        let stdin = Stream::Fd(their_input.as_fd());
        let stderr = Stream::Fd(their_errors.as_fd());
        let child = self.helper(&words, stdin, stderr, group.as_ref().map(AsFd::as_fd))?;
        let ended = self.watcher.add(&child.pidfd, Source::Exit)?;
        // Watched once something waits to be written.
        let token = self.watcher.reserve(Source::Transfer(serial));
        Ok(HelperWriter {
            pid: child.pid,
            ended: (ended, child.pidfd),
            input: Some((token, input)),
            watched: false,
            queue: VecDeque::new(),
            errors,
        })
    }

    fn complete_transfer(&mut self, mut transfer: Transfer) {
        transfer.close_resources(&mut self.watcher);
        let local_result = match &transfer.writer {
            Writer::Done(Ok(())) => Ok(()),
            Writer::Done(Err(why)) => Err(why.clone()),
            Writer::Direct(_) | Writer::Helper(_) => Err("the writer was stopped".to_owned()),
        };
        if local_result.is_ok() && transfer.spec.remove {
            let path = transfer.spec.path.clone();
            if transfer.spec.make_dir
                && let Some((dir, _)) = path.rsplit_once('/')
            {
                self.sent.directories.insert(format!("{dir}/"));
            }
            self.sent.files.insert(path);
        }
        let relay_result = transfer.relay.as_mut().map_or(Ok(()), RelayFanout::outcome);
        if let Some(mut client) = transfer.client.take() {
            let answer = match (local_result, relay_result) {
                (Ok(()), Ok(())) => FromStep::Ended {
                    exit: Exit::default(),
                    end: NodeEnd::Ended,
                    note: None,
                },
                (Err(why), _) | (Ok(()), Err(why)) => FromStep::Refused(why),
            };
            client.end.queue(&answer);
            self.dismiss(transfer.serial, client, PATIENCE);
        }
    }

    fn finish_transfer_if_done(&mut self, at: usize) -> bool {
        if self.transfers[at].is_finished() {
            let transfer = self.transfers.swap_remove(at);
            self.complete_transfer(transfer);
            return true;
        }
        false
    }

    /// The pipe to a writer takes more, or a relay child finished or freed queue space.
    pub(super) fn transfer_ready(&mut self, serial: u32) {
        let Some(at) = self.transfers.iter().position(|t| t.serial == serial) else {
            return;
        };
        self.transfers[at].pump(&mut self.watcher);
        self.finish_transfer_if_done(at);
    }

    /// Something happened on the connection of a file's sender. False if `serial` is none.
    pub(super) fn sender_ready(&mut self, serial: u32, event: Ready) -> bool {
        let Some(at) = self.transfers.iter().position(|t| t.serial == serial) else {
            return false;
        };
        let open = {
            let transfer = &mut self.transfers[at];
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
            open
        };
        if !open {
            let transfer = &mut self.transfers[at];
            if let Some(client) = transfer.client.take() {
                self.watcher.remove(client.token, &client.end);
            }
            if !transfer.complete {
                transfer.abort(&mut self.watcher, "the transfer was cut short");
            }
        }
        self.finish_transfer_if_done(at);
        true
    }

    /// A process has ended: true if it was a writer. Its file is there or it says why not.
    pub(super) fn transfer_exited(&mut self, pid: u32, exited: &Exited) -> bool {
        let Some(at) = self
            .transfers
            .iter()
            .position(|t| t.helper_pid() == Some(pid))
        else {
            return false;
        };
        let done = exited.code == 0 && exited.signal == 0;
        let outcome = {
            let transfer = &mut self.transfers[at];
            if let Writer::Helper(helper) = &mut transfer.writer {
                helper.drop_input(&mut self.watcher);
                self.watcher.remove(helper.ended.0, &helper.ended.1);
                if done {
                    Ok(())
                } else {
                    let said = drained(&helper.errors);
                    Err(if said.is_empty() {
                        "the writer was stopped".to_owned()
                    } else {
                        said
                    })
                }
            } else {
                Ok(())
            }
        };
        if outcome.is_err() {
            self.transfers[at].relay_end_pending = false;
            if let Some(mut relay) = self.transfers[at].relay.take() {
                relay.close(&mut self.watcher);
            }
        } else if self.transfers[at].relay_end_pending {
            self.transfers[at].relay_end_pending = false;
            if let Some(relay) = &mut self.transfers[at].relay {
                relay.send_frame(Arc::new(ToStep::StdinEnd));
            }
        }
        self.transfers[at].writer = Writer::Done(outcome);
        self.finish_transfer_if_done(at);
        true
    }

    /// The job is over: what has not all come is not written.
    pub(super) fn stop_transfers(&mut self) {
        let mut idx = 0;
        while idx < self.transfers.len() {
            if !self.transfers[idx].complete {
                self.transfers[idx].abort(
                    &mut self.watcher,
                    "Job/step already completing or completed",
                );
            }
            if !self.finish_transfer_if_done(idx) {
                idx += 1;
            }
        }
    }

    /// Drops the senders that went away while they were not read.
    pub(super) fn drop_silent_senders(&mut self) {
        let mut idx = 0;
        while idx < self.transfers.len() {
            let gone = self.transfers[idx]
                .client
                .as_ref()
                .is_some_and(|c| c.input_full && c.hung_up());
            if gone {
                if let Some(client) = self.transfers[idx].client.take() {
                    self.watcher.remove(client.token, &client.end);
                }
                self.transfers[idx].abort(&mut self.watcher, "the transfer was cut short");
            }
            if !self.finish_transfer_if_done(idx) {
                idx += 1;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn stdin_frame(tag: u8) -> Arc<ToStep> {
        Arc::new(ToStep::Stdin(vec![tag]))
    }

    fn recv_tag(rx: &mpsc::Receiver<Arc<ToStep>>) -> Option<u8> {
        match rx.try_recv().ok()?.as_ref() {
            ToStep::Stdin(bytes) => bytes.first().copied(),
            _ => None,
        }
    }

    #[test]
    fn child_relay_preserves_fifo_signals_wakeup_and_handles_disconnect() {
        let (tx, rx) = mpsc::sync_channel::<Arc<ToStep>>(1);
        let wake_when_room = Arc::new(AtomicBool::new(false));
        let mut relay = ChildRelay {
            tx,
            pending: VecDeque::new(),
            wake_when_room: Arc::clone(&wake_when_room),
            disconnected: false,
        };

        // Frame 1 fills capacity-1 channel without arming wake_when_room.
        relay.enqueue(stdin_frame(1));
        assert!(relay.pending.is_empty());
        assert!(!wake_when_room.load(Ordering::Acquire));

        // Frames 2 and 3 queue in pending order with wake_when_room armed.
        relay.enqueue(stdin_frame(2));
        relay.enqueue(stdin_frame(3));
        assert_eq!(relay.pending.len(), 2);
        assert!(wake_when_room.load(Ordering::Acquire));

        // Draining while still full keeps frame 2 at the front (FIFO).
        relay.drain_pending();
        assert_eq!(relay.pending.len(), 2);
        assert!(wake_when_room.load(Ordering::Acquire));

        // Draining after freeing one slot sends frame 2 and keeps frame 3 queued.
        assert_eq!(recv_tag(&rx), Some(1));
        relay.drain_pending();
        assert_eq!(relay.pending.len(), 1);
        assert_eq!(recv_tag(&rx), Some(2));
        relay.drain_pending();
        assert!(relay.pending.is_empty());
        assert_eq!(recv_tag(&rx), Some(3));

        // Receiver disconnect clears pending frames and ignores later enqueues.
        relay.enqueue(stdin_frame(4));
        relay.enqueue(stdin_frame(5));
        assert_eq!(relay.pending.len(), 1);
        drop(rx);
        relay.drain_pending();
        assert!(relay.disconnected);
        assert!(relay.pending.is_empty());
        assert!(!relay.held_back());
        relay.enqueue(stdin_frame(6));
        assert!(relay.pending.is_empty());
    }
}
