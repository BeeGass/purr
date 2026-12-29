//! Starting a process that is fully set up before it runs an instruction of its own.
//!
//! `std::process::Command` can neither place a child in a cgroup at birth nor open the
//! child's files under another identity. Here the parent prepares everything and the child
//! only makes system calls: it allocates nothing and takes no lock, so this is sound even in
//! a process with several threads.
//!
//! The child reports over a socket what it opened and what went wrong. The socket closes
//! when the program starts, so end of file without a failure means that it runs.

mod child;
pub mod debug;

use std::ffi::{CStr, CString};
use std::io::{self, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use rustix::io::Errno;
use rustix::net::{RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, recvmsg};
use rustix::process::Gid;

use crate::prolog;
use crate::view::View;
use child::{child, enter, fail};
pub(crate) use child::{complain, exit};

/// Where one of the standard streams goes.
#[derive(Debug)]
pub enum Stream<'a> {
    /// A descriptor that is open already.
    Fd(BorrowedFd<'a>),
    /// A file to read, opened by the child.
    Read(CString),
    /// A file to write, opened by the child in append mode.
    Write {
        /// The file.
        path: CString,
        /// Empty it first.
        truncate: bool,
        /// Directories to make if they are missing, outermost first.
        dirs: Vec<CString>,
        /// What the program gets in its place if it is a regular file: whoever reads this
        /// writes to the file.
        through: Option<BorrowedFd<'a>>,
    },
    /// Whatever standard output is; for standard error.
    Stdout,
}

/// An identity to take on before anything is opened.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Identity {
    /// User id.
    pub uid: u32,
    /// Primary group.
    pub gid: u32,
    /// Supplementary groups.
    pub groups: Vec<u32>,
}

/// Linux NUMA policy for future page faults of the child and its descendants.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MemoryPolicy {
    /// Use memory local to the CPU that faults in each page.
    Local,
    /// Restrict page allocations to these physical NUMA nodes.
    Bind(Vec<usize>),
    /// Use one node first, with fallback to other permitted nodes.
    Prefer(usize),
}

impl MemoryPolicy {
    /// Prepare native unsigned long masks before forking. Leave a spare bit
    /// after the last node for kernels that treat maxnode as one past the size.
    fn prepare(&self) -> io::Result<(i32, Vec<usize>)> {
        const BITS: usize = usize::BITS as usize;
        // Linux set_mempolicy(2) mode numbers.
        let (mode, nodes): (i32, &[usize]) = match self {
            Self::Local => return Ok((4, Vec::new())),
            Self::Prefer(node) => (1, std::slice::from_ref(node)),
            Self::Bind(nodes) => (2, nodes),
        };
        let Some(&top) = nodes.iter().max().filter(|&&n| n < 1 << 16) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid NUMA node mask",
            ));
        };
        let mut mask = vec![0_usize; (top + 2).div_ceil(BITS)];
        for &node in nodes {
            mask[node / BITS] |= 1 << (node % BITS);
        }
        Ok((mode, mask))
    }
}

/// A process to start.
#[derive(Debug)]
pub struct Command<'a> {
    /// Paths to try in turn, as `execvp` tries the directories of `PATH`.
    pub program: Vec<CString>,
    /// The argument vector.
    pub args: Vec<CString>,
    /// `NAME=value` strings.
    pub env: Vec<CString>,
    /// Working directory; `/tmp` if it cannot be entered.
    pub dir: CString,
    /// Standard input, output and error.
    pub stdio: [Stream<'a>; 3],
    /// Identity to take; `None` keeps the caller's.
    pub user: Option<Identity>,
    /// File mode creation mask.
    pub umask: u32,
    /// Soft resource limits as (resource, value); `u64::MAX` is unlimited.
    pub limits: Vec<(u32, u64)>,
    /// CPUs it may run on; empty to inherit.
    pub cpus: Vec<usize>,
    /// An explicit NUMA memory policy, or none to inherit.
    pub memory: Option<MemoryPolicy>,
    /// Niceness to take; `None` to inherit.
    pub niceness: Option<i32>,
    /// Directory of the cgroup it is born in.
    pub cgroup: Option<BorrowedFd<'a>>,
    /// Make standard input the controlling terminal.
    pub terminal: bool,
    /// Entry of `env` that receives the pid of the new process after its `=`.
    pub pid_entry: Option<usize>,
    /// Entry of `env` naming a temporary directory: it is made if missing, and the entry is
    /// replaced by `TMPDIR=/tmp` if it cannot be used.
    pub tmp_entry: Option<usize>,
    /// Written to standard error, with the reason appended, if `dir` cannot be entered.
    /// Empty to say nothing.
    pub no_dir_message: Vec<u8>,
    /// Likewise if no program can be started.
    pub exec_message: Vec<u8>,
    /// Also open standard output for reading, if it is a regular file, so that the parent can
    /// read back what was written there. It arrives as [`Note::Readable`].
    pub read_back: bool,
    /// The view it runs in. The streams are opened outside it, so that what they name is
    /// written for real; `dir` is entered inside it and there is no `/tmp` to go to instead.
    pub view: Option<&'a View>,
    /// A program to run before this one, whose output changes its environment: lines
    /// `export NAME=value`, `unset NAME`, and `print text`, which goes to standard output.
    pub prolog: Option<&'a CStr>,
    /// Another such program, run after it. The task starts only if it succeeds.
    pub user_prolog: Option<&'a CStr>,
    /// Written to standard error before the program starts: the first part, the pid of the
    /// process, the second.
    pub announce: Option<[Vec<u8>; 2]>,
    /// A descriptor that the program keeps open, under the number it has here. It must not be one
    /// of the standard streams.
    pub keep: Option<BorrowedFd<'a>>,
}

/// A process that was started.
#[derive(Debug)]
pub struct Child {
    /// Its pid.
    pub pid: u32,
    /// Becomes readable when it exits.
    pub pidfd: OwnedFd,
    /// Where it reports; read with [`notes`].
    pub status: UnixStream,
}

/// What the child was doing when it failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// Changing identity or preparing itself.
    Setup,
    /// Entering its cgroup, where it could not be born in it.
    Cgroup,
    /// Opening standard input.
    Stdin,
    /// Opening standard output.
    Stdout,
    /// Opening standard error.
    Stderr,
    /// Starting the program.
    Exec,
    /// Setting the task CPU affinity.
    CpuBind,
    /// Applying the task NUMA memory policy.
    MemBind,
}

/// A report from a child.
#[derive(Debug)]
pub enum Note {
    /// The file it opened as standard output.
    Stdout(OwnedFd),
    /// The file it opened as standard error.
    Stderr(OwnedFd),
    /// Standard output once more, open for reading.
    Readable(OwnedFd),
    /// The standard streams are in place.
    Opened,
    /// It gave up.
    Failed(Stage, io::Error),
}

const STDOUT: u8 = 1;
const STDERR: u8 = 2;
const OPENED: u8 = 3;
const FAILED: u8 = 4;
const READABLE: u8 = 5;
/// Every stage, to read one back from its number.
const STAGES: [Stage; 8] = [
    Stage::Setup,
    Stage::Cgroup,
    Stage::Stdin,
    Stage::Stdout,
    Stage::Stderr,
    Stage::Exec,
    Stage::CpuBind,
    Stage::MemBind,
];
/// Bytes of one report: kind, stage, two unused, error number.
const RECORD: usize = 8;

const CLONE_PIDFD: u64 = 0x1000;
const CLONE_INTO_CGROUP: u64 = 0x2_0000_0000;

#[repr(C)]
#[derive(Default)]
struct CloneArgs {
    flags: u64,
    pidfd: u64,
    child_tid: u64,
    parent_tid: u64,
    exit_signal: u64,
    stack: u64,
    stack_size: u64,
    tls: u64,
    set_tid: u64,
    set_tid_size: u64,
    cgroup: u64,
}

/// What the child needs that had to be allocated before the fork.
struct Prepared {
    args: Vec<*const libc::c_char>,
    env: Vec<*const libc::c_char>,
    groups: Vec<Gid>,
    cpus: Vec<u64>,
    memory: Option<(i32, Vec<usize>)>,
    /// Copies of descriptors that would be overwritten while the streams are moved into place.
    moved: [Option<OwnedFd>; 3],
    /// Where a prolog says what it wants of the environment.
    said: Option<prolog::Room>,
    user_said: Option<prolog::Room>,
}

fn pointers(list: &[CString]) -> Vec<*const libc::c_char> {
    let mut out: Vec<_> = list.iter().map(|s| s.as_ptr()).collect();
    out.push(std::ptr::null());
    out
}

fn prepare(cmd: &Command<'_>) -> io::Result<Prepared> {
    let mut mask = Vec::new();
    for &cpu in &cmd.cpus {
        if mask.len() <= cpu / 64 {
            mask.resize(cpu / 64 + 1, 0_u64);
        }
        mask[cpu / 64] |= 1 << (cpu % 64);
    }
    let mut moved = [None, None, None];
    for (slot, stream) in moved.iter_mut().zip(&cmd.stdio) {
        if let Stream::Fd(fd)
        | Stream::Write {
            through: Some(fd), ..
        } = stream
            && fd.as_raw_fd() < 3
        {
            *slot = Some(rustix::io::fcntl_dupfd_cloexec(fd, 3)?);
        }
    }
    let user = cmd.user.as_ref();
    Ok(Prepared {
        args: pointers(&cmd.args),
        env: {
            let mut env = pointers(&cmd.env);
            let hooks = usize::from(cmd.prolog.is_some()) + usize::from(cmd.user_prolog.is_some());
            env.reserve_exact(hooks * prolog::ADDED);
            env
        },
        said: cmd.prolog.map(|_| prolog::Room::new()),
        user_said: cmd.user_prolog.map(|_| prolog::Room::new()),
        groups: user.map_or_else(Vec::new, |u| {
            u.groups.iter().map(|&g| Gid::from_raw(g)).collect()
        }),
        cpus: mask,
        memory: cmd.memory.as_ref().map(MemoryPolicy::prepare).transpose()?,
        moved,
    })
}

/// A fork without what the C library does around one. Returns the pid, or zero in the child,
/// which may only make system calls.
pub(crate) fn fork() -> io::Result<i32> {
    let mut pidfd = -1;
    let flags = libc::c_long::from(libc::SIGCHLD);
    // SAFETY: a clone without CLONE_VM is a fork; `pidfd` is not asked for.
    let pid = unsafe { libc::syscall(libc::SYS_clone, flags, 0, &raw mut pidfd, 0, 0) };
    if pid < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(pid as i32)
}

/// Starts a process. It reports problems of its own, such as a file it cannot open, through
/// [`notes`]; an error here means that there is no process.
pub fn spawn(cmd: &Command<'_>) -> io::Result<Child> {
    match start(cmd, clone3) {
        // Container runtimes forbid a call whose arguments they cannot look into.
        Err(e) if e.raw_os_error() == Some(libc::ENOSYS) => start(cmd, clone),
        done => done,
    }
}

/// Blocks every signal of this thread and returns what was blocked before.
fn block_signals() -> libc::sigset_t {
    let mut all = MaybeUninit::<libc::sigset_t>::uninit();
    // SAFETY: `all` is valid for writing.
    unsafe { libc::sigfillset(all.as_mut_ptr()) };
    let mut before = MaybeUninit::<libc::sigset_t>::zeroed();
    // SAFETY: `all` was initialised by the call above and `before` is valid for writing.
    unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, all.as_ptr(), before.as_mut_ptr()) };
    // SAFETY: zeroed memory is a valid set, and the call above filled it.
    unsafe { before.assume_init() }
}

fn restore_signals(before: &libc::sigset_t) {
    // SAFETY: a set that `block_signals` returned.
    unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, before, std::ptr::null_mut()) };
}

/// A way to fork. Returns the pid, or zero in the child, and whether the child still has to
/// enter its cgroup.
type Fork = fn(Option<BorrowedFd<'_>>, &mut libc::c_int) -> (libc::c_long, bool);

fn clone(cgroup: Option<BorrowedFd<'_>>, pidfd: &mut libc::c_int) -> (libc::c_long, bool) {
    let flags = CLONE_PIDFD | libc::SIGCHLD as u64;
    // SAFETY: as in `clone3`. The third argument is where the descriptor goes, on every
    // architecture.
    let pid = unsafe { libc::syscall(libc::SYS_clone, flags, 0, &raw mut *pidfd, 0, 0) };
    (pid, cgroup.is_some())
}

fn clone3(cgroup: Option<BorrowedFd<'_>>, pidfd: &mut libc::c_int) -> (libc::c_long, bool) {
    let mut args = CloneArgs {
        flags: CLONE_PIDFD,
        pidfd: (&raw mut *pidfd) as u64,
        exit_signal: libc::SIGCHLD as u64,
        ..CloneArgs::default()
    };
    if let Some(dir) = cgroup {
        args.flags |= CLONE_INTO_CGROUP;
        args.cgroup = dir.as_raw_fd() as u64;
    }
    // SAFETY: a clone without CLONE_VM is a fork: the child continues here with its own copy
    // of the memory and only makes system calls. `args` is valid for its size, and `pidfd`
    // outlives the call.
    let pid = unsafe { libc::syscall(libc::SYS_clone3, &raw const args, size_of::<CloneArgs>()) };
    (pid, false)
}

fn start(cmd: &Command<'_>, fork: Fork) -> io::Result<Child> {
    let mut ready = prepare(cmd)?;
    let (ours, theirs) = UnixStream::pair()?;
    let mut pidfd = -1;
    // A signal that reaches the child before it has put back what it inherits would be taken
    // by a handler of ours in it, and be lost. So it is born with all signals blocked.
    let blocked = block_signals();
    let (pid, outside) = fork(cmd.cgroup, &mut pidfd);
    let failed = (pid < 0).then(io::Error::last_os_error);
    // The child keeps them blocked until it has reset the handlers.
    if pid != 0 {
        restore_signals(&blocked);
    }
    if let Some(error) = failed {
        return Err(error);
    }
    if pid == 0 {
        if let Some(cgroup) = cmd.cgroup.filter(|_| outside)
            && let Err(e) = enter(cgroup)
        {
            fail(theirs.as_fd(), Stage::Cgroup, e);
        }
        child(cmd, &mut ready, theirs.as_fd());
    }
    drop(theirs);
    // SAFETY: the kernel stored a new descriptor that nothing else owns.
    let pidfd = unsafe { OwnedFd::from_raw_fd(pidfd) };
    ours.set_read_timeout(Some(Duration::from_secs(10)))?;
    Ok(Child {
        pid: pid as u32,
        pidfd,
        status: ours,
    })
}

/// Reads what a child has reported. Returns false once it has said everything, because the
/// program runs or because it gave up. With `wait`, blocks for up to ten seconds for the
/// next report instead of returning when there is none.
///
/// # Errors
/// Returns an error if `recvmsg` fails with any error other than `EINTR` or `EAGAIN`.
pub fn notes(status: &UnixStream, wait: bool, into: &mut Vec<Note>) -> io::Result<bool> {
    let flags = RecvFlags::CMSG_CLOEXEC
        | if wait {
            RecvFlags::empty()
        } else {
            RecvFlags::DONTWAIT
        };
    loop {
        let mut record = [0_u8; RECORD];
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut control = RecvAncillaryBuffer::new(&mut space);
        let got = match recvmsg(
            status,
            &mut [IoSliceMut::new(&mut record)],
            &mut control,
            flags,
        ) {
            Ok(m) => m.bytes,
            Err(Errno::INTR) => continue,
            Err(Errno::AGAIN) => return Ok(true),
            Err(e) => return Err(e.into()),
        };
        if got != RECORD {
            return Ok(false);
        }
        let mut fd = None;
        for msg in control.drain() {
            if let RecvAncillaryMessage::ScmRights(rights) = msg {
                fd = rights.into_iter().next().or(fd);
            }
        }
        let code = i32::from_le_bytes([record[4], record[5], record[6], record[7]]);
        let error = io::Error::from_raw_os_error(code);
        let stage = STAGES.into_iter().find(|&s| s as u8 == record[1]);
        let stage = stage.unwrap_or(Stage::Setup);
        match (record[0], fd) {
            (STDOUT, Some(fd)) => into.push(Note::Stdout(fd)),
            (STDERR, Some(fd)) => into.push(Note::Stderr(fd)),
            (READABLE, Some(fd)) => into.push(Note::Readable(fd)),
            (OPENED, _) => into.push(Note::Opened),
            (FAILED, _) => into.push(Note::Failed(stage, error)),
            _ => {}
        }
        if wait {
            return Ok(true);
        }
    }
}

#[cfg(test)]
mod tests;
