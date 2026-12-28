//! The cgroup is shared, so cgroup.kill is never a debugger operation.
//! One private subreaper stays outside the allocation. Only its child joins
//! the target group. Orphans come back to this monitor even after setsid.
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{Mode, OFlags, SeekFrom, open, seek};
use rustix::io::Errno;
use rustix::net::{RecvFlags, SendFlags, Shutdown, recv, send, shutdown};
use rustix::process::{Pid, PidfdFlags, Signal, getpid, pidfd_open, pidfd_send_signal};

use super::super::{self as spawn, Child, Command, Prepared, Stage, Stream, child, exit, fail};
use super::{Runtime, deny};

/// Control channel to this session's reaper, never a task-supplied PID.
pub struct Guard(UnixStream);

impl Guard {
    /// Synchronously revoke the channel on a hard stop. A full signal
    /// buffer cannot postpone a kill, even if its reader is not scheduled.
    pub fn signal(&self, signal: i32) {
        if signal == libc::SIGKILL {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort control channel shutdown on SIGKILL; peer may already have exited
            let _ = shutdown(&self.0, Shutdown::Write);
        } else if (1..=64).contains(&signal) {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort nonblocking signal forward; peer may have exited or buffer may be full
            let _ = send(
                &self.0,
                &[signal as u8],
                SendFlags::DONTWAIT | SendFlags::NOSIGNAL,
            );
        }
    }

    /// The command's exit code and signal after the monitor has exited.
    #[must_use]
    pub fn result(&self) -> Option<(u8, u8)> {
        let mut bytes = [0u8; 2];
        let (n, _) = recv(&self.0, &mut bytes, RecvFlags::DONTWAIT).ok()?;
        (n == 2).then_some((bytes[0], bytes[1]))
    }
}

fn become_subreaper() -> Result<OwnedFd, Errno> {
    rustix::process::set_child_subreaper(Some(rustix::process::getpid()))?;
    // Reset inherited SIG_IGN/SA_NOCLDWAIT without unblocking signals.
    let default = [0u64; 4];
    // SAFETY: a zeroed default action with the Linux kernel sigset size.
    if unsafe {
        libc::syscall(
            libc::SYS_rt_sigaction,
            libc::SIGCHLD,
            default.as_ptr(),
            0,
            8,
        )
    } != 0
    {
        return Err(Errno::INVAL);
    }
    open(
        c"/proc/thread-self/children",
        OFlags::CLOEXEC | OFlags::RDONLY,
        Mode::empty(),
    )
}

impl Runtime {
    /// Start the owner command with an independent cleanup boundary,
    /// without putting the monitor into the job's cgroup or namespaces.
    pub fn spawn(&self, cmd: &Command<'_>) -> io::Result<(Child, Guard)> {
        if cmd.user.as_ref() != Some(&self.user)
            || cmd.prolog.is_some()
            || cmd.user_prolog.is_some()
            || cmd.keep.is_some()
            || cmd.read_back
            || !cmd.stdio.iter().all(|s| matches!(s, Stream::Fd(_)))
            || !self.live()
        {
            return Err(deny("unsupported command context or stale rank"));
        }
        let mut ready = spawn::prepare(cmd)?;
        let (ours, status) = UnixStream::pair()?;
        let (control, signals) = UnixStream::pair()?;
        let shepherd = pidfd_open(getpid(), PidfdFlags::empty())?;
        let mut pidfd = -1;
        let blocked = spawn::block_signals();
        let (pid, _) = spawn::clone(None, &mut pidfd);
        if pid == 0 {
            self.monitor(
                cmd,
                &mut ready,
                status.as_fd(),
                signals.as_fd(),
                shepherd.as_fd(),
            );
        }
        let failed = (pid < 0).then(io::Error::last_os_error);
        spawn::restore_signals(&blocked);
        if let Some(e) = failed {
            return Err(e);
        }
        // SAFETY: clone returned a new pidfd exclusively to this parent.
        let pidfd = unsafe { OwnedFd::from_raw_fd(pidfd) };
        Ok((
            Child {
                pid: pid as u32,
                pidfd,
                status: ours,
            },
            Guard(control),
        ))
    }

    // After a raw clone, use only system calls and preallocated memory.
    fn monitor(
        &self,
        cmd: &Command<'_>,
        ready: &mut Prepared,
        status: BorrowedFd<'_>,
        signals: BorrowedFd<'_>,
        shepherd: BorrowedFd<'_>,
    ) -> ! {
        let children = become_subreaper().unwrap_or_else(|e| fail(status, Stage::Setup, e));
        let mut child_fd = -1;
        let (pid, _) = spawn::clone3(Some(self.group.as_fd()), &mut child_fd);
        if pid < 0 {
            let e = Errno::from_io_error(&io::Error::last_os_error()).unwrap_or(Errno::INVAL);
            fail(status, Stage::Cgroup, e);
        }
        if pid == 0 {
            child::start(cmd, ready, status, Some(self));
        }
        // SAFETY: clone3 returned a new pidfd exclusively to this monitor.
        let command = unsafe { OwnedFd::from_raw_fd(child_fd) };
        let target = self.target.as_fd();
        let mut stopping =
            !close_except([signals, children.as_fd(), command.as_fd(), target, shepherd]);
        let mut outcome = [1u8, 0];
        loop {
            // Do not rely on a single children snapshot. Only ECHILD means
            // cleanup is complete, including children orphaned during a pass.
            loop {
                let mut status = 0;
                // SAFETY: wait only for this single-threaded monitor's children.
                let found =
                    unsafe { libc::waitpid(-1, &raw mut status, libc::WNOHANG | libc::__WALL) };
                if found < 0 {
                    if io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD) {
                        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=post-fork best-effort exit outcome send before _exit(0); parent may have closed channel
                        let _ = send(signals, &outcome, SendFlags::NOSIGNAL | SendFlags::DONTWAIT);
                        exit(0);
                    }
                    stopping = true;
                    break;
                }
                if found == 0 {
                    break;
                }
                if found == pid as i32 {
                    stopping = true;
                    if libc::WIFEXITED(status) {
                        outcome = [libc::WEXITSTATUS(status) as u8, 0];
                    } else if libc::WIFSIGNALED(status) {
                        outcome = [0, libc::WTERMSIG(status) as u8];
                    }
                }
            }
            if stopping {
                kill_children(children.as_fd());
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=post-fork best-effort 2ms sleep via poll during child teardown; EINTR is harmless
                let _ = poll(
                    &mut [],
                    Some(&Timespec {
                        tv_sec: 0,
                        tv_nsec: 2_000_000,
                    }),
                );
                continue;
            }
            let mut fds = [
                PollFd::new(&signals, PollFlags::IN | PollFlags::RDHUP),
                PollFd::new(&command, PollFlags::IN),
                PollFd::new(&target, PollFlags::IN),
                PollFd::new(&shepherd, PollFlags::IN),
            ];
            let timeout = Timespec {
                tv_sec: 1,
                tv_nsec: 0,
            };
            if poll(&mut fds, Some(&timeout)).is_err()
                || !fds[1].revents().is_empty()
                || !fds[2].revents().is_empty()
                || !fds[3].revents().is_empty()
                || fds[0]
                    .revents()
                    .intersects(PollFlags::HUP | PollFlags::ERR | PollFlags::RDHUP)
            {
                stopping = true;
            } else if !fds[0].revents().is_empty() {
                let mut signal = [0u8; 1];
                if let Ok((1, _)) = recv(signals, &mut signal, RecvFlags::DONTWAIT) {
                    // SAFETY: the private channel conveys a signal, and this
                    // pidfd still denotes the command even if its PID is reused.
                    unsafe {
                        libc::syscall(
                            libc::SYS_pidfd_send_signal,
                            child_fd,
                            i32::from(signal[0]),
                            0,
                            0,
                        )
                    };
                } else {
                    stopping = true;
                }
            }
        }
    }
}

// Only this monitor reaps its children. A direct child cannot release its
// numeric ID before the *next* wait pass. Ignore truncated final numbers.
fn kill_children(children: BorrowedFd<'_>) {
    let mut buf = [0u8; 8192];
    if seek(children, SeekFrom::Start(0)).is_err() {
        return;
    }
    let Ok(count) = rustix::io::read(children, &mut buf) else {
        return;
    };
    let mut pid = 0i32;
    for &c in buf.iter().take(count) {
        if c == b' ' {
            if pid > 1
                && let Some(id) = Pid::from_raw(pid)
                && let Ok(fd) = pidfd_open(id, PidfdFlags::empty())
            {
                // Independently confirm that this is still our child.
                let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
                let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT | libc::__WALL;
                // SAFETY: info points at writable storage. P_PIDFD cannot
                // target any other process after reuse of a numeric ID.
                if unsafe {
                    libc::waitid(libc::P_PIDFD, fd.as_raw_fd() as _, info.as_mut_ptr(), flags)
                } == 0
                {
                    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=post-fork best-effort SIGKILL to verified child pidfd; child may already be exiting
                    let _ = pidfd_send_signal(&fd, Signal::KILL);
                }
            }
            pid = 0;
        } else if c.is_ascii_digit() {
            pid = pid.saturating_mul(10).saturating_add(i32::from(c - b'0'));
        } else {
            return;
        }
    }
}

// Never retain a shepherd's listener, credentials, unrelated job streams,
// namespace handles, or the write end of our own control socket.
fn close_except(keep: [BorrowedFd<'_>; 5]) -> bool {
    let mut fds = keep.map(|f| f.as_raw_fd() as u32);
    fds.sort_unstable();
    let mut first = 0;
    for end in fds.into_iter().chain([u32::MAX]) {
        if first < end {
            // SAFETY: after the private fork this file table is unshared.
            // Only the five excluded descriptors are used before _exit.
            if unsafe { libc::syscall(libc::SYS_close_range, first, end - 1, 0) } != 0 {
                return false;
            }
        }
        first = end.saturating_add(1);
    }
    true
}
