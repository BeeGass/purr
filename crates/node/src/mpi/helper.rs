//! The event loop of a PMI server: what comes from the shepherd over its standard input, the
//! sockets of the tasks, and what libpmix asks from its own thread.

use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;

use purr_net::Endpoint;
use purr_net::poll::{Poller, Ready, Waker};
use rustix::event::{PollFd, PollFlags, poll};
use rustix::io::Errno;

use super::pmix::Pmix;
use super::proto::{FromServer, Serve, Setup, ToServer};
use super::server::{Act, Server};
use super::wire;

const SHEPHERD: u64 = 0;
const WAKER: u64 = 1;
/// Tokens of the tasks, plus their position on the node.
const TASKS: u64 = 2;

/// Answers that wait for a task beyond which its commands are not read: it cannot make the
/// server hold more for it.
const BEHIND: usize = 1 << 20;

/// The socket of a task.
#[derive(Debug, Default)]
struct Task {
    stream: Option<UnixStream>,
    input: Vec<u8>,
    output: VecDeque<u8>,
    /// What it is watched for: reading and writing.
    watched: (bool, bool),
}

/// The kind of PMI that is served.
#[derive(Debug)]
enum Serving {
    Pmi(Box<Server>),
    Pmix(Box<Pmix>),
}

#[derive(Debug)]
struct Helper {
    shepherd: Endpoint,
    /// Descriptors that came with messages of the shepherd and are not taken yet.
    passed: VecDeque<OwnedFd>,
    poller: Poller,
    waker: Waker,
    serving: Option<Serving>,
    tasks: Vec<Task>,
}

/// Serves until the shepherd closes its end.
pub(super) fn run() -> io::Result<()> {
    let socket = rustix::io::fcntl_dupfd_cloexec(io::stdin().as_fd(), 3)?;
    // Nothing else may read it.
    rustix::stdio::dup2_stdin(File::open("/dev/null")?)?;
    let shepherd = Endpoint::new(UnixStream::from(socket))?;
    let poller = Poller::new()?;
    poller.add(&shepherd, SHEPHERD, false)?;
    let waker = Waker::new()?;
    poller.add(&waker, WAKER, false)?;
    let mut helper = Helper {
        shepherd,
        passed: VecDeque::new(),
        poller,
        waker,
        serving: None,
        tasks: Vec::new(),
    };
    let mut ready = Vec::new();
    loop {
        helper.poller.wait(None, &mut ready)?;
        for event in &ready {
            match event.token {
                SHEPHERD => {
                    if !helper.hear_shepherd(*event)? {
                        helper.end();
                        return Ok(());
                    }
                }
                WAKER => {
                    helper.waker.clear();
                    helper.hear_library();
                }
                token => helper.task_ready((token - TASKS) as u32, *event),
            }
        }
        let done = helper.shepherd.flush()?;
        helper.poller.set_write(&helper.shepherd, SHEPHERD, !done)?;
    }
}

impl Helper {
    /// False once the shepherd is gone.
    fn hear_shepherd(&mut self, event: Ready) -> io::Result<bool> {
        if !event.readable {
            return Ok(true);
        }
        let open = self.shepherd.fill()?;
        self.passed.extend(self.shepherd.take_fds());
        while let Some(message) = self.shepherd.take::<ToServer>()? {
            match message {
                ToServer::Setup(setup) => self.set_up(&setup),
                ToServer::Tasks(tasks) => self.take_tasks(&tasks),
                ToServer::Last => return self.last().map(|()| false),
                ToServer::Down(down) => {
                    let mut out = Vec::new();
                    match &mut self.serving {
                        Some(Serving::Pmi(server)) => server.down(down, &mut out),
                        Some(Serving::Pmix(pmix)) => pmix.down(down, &mut out),
                        None => {}
                    }
                    self.apply(out);
                }
            }
        }
        Ok(open)
    }

    /// Leaves nothing behind that the library made.
    fn end(self) {
        if let Some(Serving::Pmix(pmix)) = self.serving {
            pmix.finish();
        }
    }

    /// The tasks are over: takes what they wrote before they ended, and sends the shepherd all
    /// there is to say.
    fn last(&mut self) -> io::Result<()> {
        for task in 0..self.tasks.len() as u32 {
            self.read(task);
        }
        self.hear_library();
        while !self.shepherd.flush()? {
            let mut fds = [PollFd::new(&self.shepherd, PollFlags::OUT)];
            match poll(&mut fds, None) {
                Ok(_) | Err(Errno::INTR) => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    fn set_up(&mut self, setup: &Setup) {
        let count = setup.here().1 as usize;
        self.tasks.resize_with(count, Task::default);
        match &setup.serve {
            Serve::Pmi => self.serving = Some(Serving::Pmi(Box::new(Server::new(setup)))),
            Serve::Pmix { major, dir } => {
                let started = Pmix::start(setup, *major, dir, self.waker.clone());
                match started {
                    Ok((pmix, variables)) => {
                        self.serving = Some(Serving::Pmix(Box::new(pmix)));
                        self.shepherd.queue(&FromServer::Ready(variables));
                    }
                    Err(e) => self.shepherd.queue(&FromServer::Failed(e.to_string())),
                }
            }
        }
    }

    fn take_tasks(&mut self, tasks: &[u32]) {
        for &task in tasks {
            let Some(fd) = self.passed.pop_front() else {
                return;
            };
            let stream = UnixStream::from(fd);
            let Some(slot) = self.tasks.get_mut(task as usize) else {
                continue;
            };
            let token = TASKS + u64::from(task);
            if stream.set_nonblocking(true).is_ok()
                && self.poller.add(&stream, token, false).is_ok()
            {
                slot.stream = Some(stream);
                slot.watched = (true, false);
            }
        }
    }

    fn hear_library(&mut self) {
        let mut out = Vec::new();
        if let Some(Serving::Pmix(pmix)) = &mut self.serving {
            pmix.events(&mut out);
        }
        self.apply(out);
    }

    fn apply(&mut self, acts: Vec<Act>) {
        let mut told = Vec::new();
        for act in acts {
            match act {
                Act::Say(task, bytes) => {
                    if let Some(slot) = self.tasks.get_mut(task as usize) {
                        slot.output.extend(bytes);
                        told.push(task);
                    }
                }
                Act::Up(up) => self.shepherd.queue(&FromServer::Up(up)),
            }
        }
        for task in told {
            self.write(task);
        }
    }

    fn task_ready(&mut self, task: u32, event: Ready) {
        if event.writable {
            self.write(task);
        }
        if event.readable {
            self.read(task);
        }
    }

    /// Reads what a task sent and acts on its commands, as far as it keeps up.
    fn read(&mut self, task: u32) {
        let mut chunk = [0; 16 << 10];
        for _ in 0..16 {
            let Some(slot) = self.tasks.get_mut(task as usize) else {
                return;
            };
            let Some(stream) = &slot.stream else {
                return;
            };
            if slot.output.len() > BEHIND {
                break;
            }
            match rustix::io::read(stream, &mut chunk) {
                Ok(0) => return self.close(task),
                Ok(n) => slot.input.extend_from_slice(&chunk[..n]),
                Err(Errno::AGAIN) => break,
                Err(Errno::INTR) => continue,
                Err(_) => return self.close(task),
            }
            if !self.commands(task) {
                return self.close(task);
            }
        }
        self.watch(task);
    }

    /// Acts on the whole commands in a task's input. False if it cannot be understood.
    fn commands(&mut self, task: u32) -> bool {
        let mut used = 0;
        let mut out = Vec::new();
        let understood = loop {
            let Some(slot) = self.tasks.get(task as usize) else {
                return false;
            };
            match wire::next(&slot.input[used..]) {
                Ok(Some((length, command))) => {
                    used += length;
                    if let Some(Serving::Pmi(server)) = &mut self.serving {
                        server.command(task, command, &mut out);
                    }
                }
                Ok(None) => break true,
                Err(wire::Garbled) => break false,
            }
        };
        if let Some(slot) = self.tasks.get_mut(task as usize) {
            slot.input.drain(..used);
        }
        self.apply(out);
        understood
    }

    fn write(&mut self, task: u32) {
        let Some(slot) = self.tasks.get_mut(task as usize) else {
            return;
        };
        let Some(stream) = &slot.stream else {
            slot.output.clear();
            return;
        };
        while !slot.output.is_empty() {
            let (first, _) = slot.output.as_slices();
            match rustix::io::write(stream, first) {
                Ok(n) => {
                    slot.output.drain(..n);
                }
                Err(Errno::AGAIN) => break,
                Err(Errno::INTR) => {}
                // It has gone. What it wrote before is still read, down to the end.
                Err(_) => slot.output.clear(),
            }
        }
        self.watch(task);
    }

    /// Watches a task's socket for what is wanted now.
    fn watch(&mut self, task: u32) {
        let Some(slot) = self.tasks.get_mut(task as usize) else {
            return;
        };
        let Some(stream) = &slot.stream else {
            return;
        };
        let want = (slot.output.len() <= BEHIND, !slot.output.is_empty());
        let token = TASKS + u64::from(task);
        if want != slot.watched
            && self
                .poller
                .change(stream, token, slot.watched, want)
                .is_ok()
        {
            slot.watched = want;
        }
    }

    fn close(&mut self, task: u32) {
        let Some(slot) = self.tasks.get_mut(task as usize) else {
            return;
        };
        if let Some(stream) = slot.stream.take()
            && slot.watched != (false, false)
        {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort poller deregister when closing task socket
            let _ = self.poller.remove(&stream);
        }
        slot.input = Vec::new();
        slot.output.clear();
        if let Some(Serving::Pmi(server)) = &mut self.serving {
            server.gone(task);
        }
    }
}
