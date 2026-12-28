//! The cgroup is shared, so cgroup.kill is never a debugger operation.
//! One private subreaper stays outside the allocation. Only its child joins
//! the target group. Orphans come back to this monitor even after setsid.
use std::ffi::CStr;
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{Mode, OFlags, SeekFrom, open, seek};
use rustix::io::Errno;
use rustix::net::{RecvFlags, SendFlags, Shutdown, recv, send, shutdown};
use rustix::process::{Gid, Pid, PidfdFlags, Signal, Uid, getpid, pidfd_open, pidfd_send_signal};

use super::super::{self as spawn, Child, Command, Prepared, Stage, Stream, child, exit, fail};
use super::{OciParent, Runtime, deny};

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
        let oci_pair = self
            .oci_parent
            .is_some()
            .then(UnixStream::pair)
            .transpose()?;
        let shepherd = pidfd_open(getpid(), PidfdFlags::empty())?;
        let mut pidfd = -1;
        let blocked = spawn::block_signals();
        let (pid, _) = spawn::clone(None, &mut pidfd);
        if pid == 0 {
            if let (Some(parent), Some((oci_ctl, oci_sig))) = (&self.oci_parent, &oci_pair) {
                self.monitor_oci(
                    cmd,
                    &mut ready,
                    status.as_fd(),
                    signals.as_fd(),
                    shepherd.as_fd(),
                    parent,
                    oci_ctl.as_fd(),
                    oci_sig.as_fd(),
                );
            }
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

    // Rootless OCI monitor (host PID ns, outside the job cgroup). It spawns a
    // shim inside the step cgroup that enters the container user/mount/PID/ipc/
    // uts/net namespaces and then clones a container-PID-ns subreaper before
    // spawning the debug command, so the command is born in the container PID
    // namespace with matching /proc.
    //
    // Caveat: Linux never reparents orphans across a PID namespace boundary to
    // an outer subreaper. While the container-PID-ns subreaper is alive it
    // catches ordinary descendants and setsid() orphans; if it is killed
    // externally (e.g. by the same UID inside the container or after the 200ms
    // hard-stop grace period), surviving descendants reparent to container PID 1
    // until the container itself exits or is cancelled.
    #[expect(
        clippy::too_many_arguments,
        reason = "post-fork entry point passing borrowed descriptors without heap allocation"
    )]
    #[expect(
        clippy::too_many_lines,
        reason = "post-fork raw-fd event loop with single-pass waitpid and poll teardown state"
    )]
    fn monitor_oci(
        &self,
        cmd: &Command<'_>,
        ready: &mut Prepared,
        status: BorrowedFd<'_>,
        signals: BorrowedFd<'_>,
        shepherd: BorrowedFd<'_>,
        parent: &OciParent,
        oci_ctl: BorrowedFd<'_>,
        oci_sig: BorrowedFd<'_>,
    ) -> ! {
        let children = become_subreaper().unwrap_or_else(|e| fail(status, Stage::Setup, e));
        let mut shim_fd = -1;
        let (shim_pid, _) = spawn::clone3(Some(self.group.as_fd()), &mut shim_fd);
        if shim_pid < 0 {
            let e = Errno::from_io_error(&io::Error::last_os_error()).unwrap_or(Errno::INVAL);
            fail(status, Stage::Cgroup, e);
        }
        if shim_pid == 0 {
            self.run_oci_shim(cmd, ready, status, oci_sig, parent.pidfd.as_fd(), shepherd);
        }
        // SAFETY: clone3 returned a new pidfd exclusively to this monitor.
        let shim = unsafe { OwnedFd::from_raw_fd(shim_fd) };
        let target = self.target.as_fd();
        let runc = parent.pidfd.as_fd();
        let mut stopping = !close_except([
            signals,
            children.as_fd(),
            shim.as_fd(),
            target,
            runc,
            shepherd,
            oci_ctl,
        ]);
        let mut sent_stop = false;
        let mut stop_ticks = 0u32;
        let mut got_outcome = false;
        let mut outcome = [1u8, 0];
        loop {
            loop {
                let mut wait_status = 0;
                // SAFETY: wait only for this single-threaded monitor's children.
                let found = unsafe {
                    libc::waitpid(-1, &raw mut wait_status, libc::WNOHANG | libc::__WALL)
                };
                if found < 0 {
                    if io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD) {
                        if !got_outcome && let Some(bytes) = recv_outcome(oci_ctl) {
                            outcome = bytes;
                        }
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
                if found == shim_pid as i32 {
                    stopping = true;
                    if let Some(bytes) = recv_outcome(oci_ctl) {
                        outcome = bytes;
                        got_outcome = true;
                    } else if !got_outcome {
                        if libc::WIFEXITED(wait_status) {
                            outcome = [libc::WEXITSTATUS(wait_status) as u8, 0];
                        } else if libc::WIFSIGNALED(wait_status) {
                            outcome = [0, libc::WTERMSIG(wait_status) as u8];
                        }
                    }
                }
            }
            if stopping {
                if !sent_stop {
                    sent_stop = true;
                    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=post-fork best-effort stop signal via write shutdown; reaper may already have exited
                    let _ = shutdown(oci_ctl, Shutdown::Write);
                }
                if !got_outcome && let Some(bytes) = recv_outcome(oci_ctl) {
                    outcome = bytes;
                    got_outcome = true;
                }
                if stop_ticks >= 100 {
                    kill_children(children.as_fd());
                } else {
                    stop_ticks = stop_ticks.saturating_add(1);
                }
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
                PollFd::from_borrowed_fd(signals, PollFlags::IN | PollFlags::RDHUP),
                PollFd::from_borrowed_fd(shim.as_fd(), PollFlags::IN),
                PollFd::from_borrowed_fd(target, PollFlags::IN),
                PollFd::from_borrowed_fd(runc, PollFlags::IN),
                PollFd::from_borrowed_fd(shepherd, PollFlags::IN),
                PollFd::from_borrowed_fd(oci_ctl, PollFlags::IN | PollFlags::RDHUP),
            ];
            let timeout = Timespec {
                tv_sec: 1,
                tv_nsec: 0,
            };
            if poll(&mut fds, Some(&timeout)).is_err()
                || !fds[1].revents().is_empty()
                || !fds[2].revents().is_empty()
                || !fds[3].revents().is_empty()
                || !fds[4].revents().is_empty()
                || fds[0]
                    .revents()
                    .intersects(PollFlags::HUP | PollFlags::ERR | PollFlags::RDHUP)
            {
                stopping = true;
            } else {
                if !fds[5].revents().is_empty() {
                    if let Some(bytes) = recv_outcome(oci_ctl) {
                        outcome = bytes;
                        got_outcome = true;
                    }
                    if fds[5]
                        .revents()
                        .intersects(PollFlags::HUP | PollFlags::ERR | PollFlags::RDHUP)
                    {
                        stopping = true;
                    }
                }
                if !stopping && !fds[0].revents().is_empty() {
                    let mut signal = [0u8; 1];
                    if let Ok((1, _)) = recv(signals, &mut signal, RecvFlags::DONTWAIT)
                        && (1..=64).contains(&signal[0])
                    {
                        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=post-fork best-effort signal forward to container reaper; peer may already be exiting
                        let _ = send(oci_ctl, &signal, SendFlags::DONTWAIT | SendFlags::NOSIGNAL);
                    } else {
                        stopping = true;
                    }
                }
            }
        }
    }

    fn run_oci_shim(
        &self,
        cmd: &Command<'_>,
        ready: &mut Prepared,
        status: BorrowedFd<'_>,
        oci_sig: BorrowedFd<'_>,
        runc_pidfd: BorrowedFd<'_>,
        shepherd: BorrowedFd<'_>,
    ) -> ! {
        reset_signals();
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=post-fork best-effort setsid; shim may already lead a session
        let _ = rustix::process::setsid();
        apply_cpu_and_mem(ready, status);
        // SAFETY: only sets CLOEXEC on descriptors >= 3 in this unshared child.
        let closed = unsafe {
            libc::syscall(
                libc::SYS_close_range,
                3_u32,
                u32::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            )
        };
        if closed != 0 {
            fail(status, Stage::Setup, Errno::PERM);
        }
        if let Err(e) = self.prepare(cmd) {
            fail(status, Stage::Setup, e);
        }
        if let Some(user) = &cmd.user {
            let (uid, gid) = (Uid::from_raw(user.uid), Gid::from_raw(user.gid));
            let changed = rustix::thread::set_thread_groups(&ready.groups)
                .and_then(|()| rustix::thread::set_thread_res_gid(gid, gid, gid))
                .and_then(|()| rustix::thread::set_thread_res_uid(uid, uid, uid));
            if let Err(e) = changed {
                fail(status, Stage::Setup, e);
            }
        }
        // Enters container user/mount/pid/ipc/uts/net namespaces, chroots, drops
        // all capabilities, fchdirs to pinned cwd, and rechecks credentials.
        if let Err(e) = self.enter() {
            fail(status, Stage::Setup, e);
        }
        die_with_parent();
        let mut reaper_fd = -1;
        // Fork after setns(CLONE_NEWPID) so reaper and command are born inside
        // the container PID namespace with matching /proc.
        let (reaper_pid, _) = spawn::clone(None, &mut reaper_fd);
        if reaper_pid < 0 {
            let e = Errno::from_io_error(&io::Error::last_os_error()).unwrap_or(Errno::INVAL);
            fail(status, Stage::Setup, e);
        }
        if reaper_pid == 0 {
            self.run_oci_reaper(cmd, ready, status, oci_sig, runc_pidfd, shepherd);
        }
        // SAFETY: clone returned a new pidfd exclusively to this shim.
        let reaper = unsafe { OwnedFd::from_raw_fd(reaper_fd) };
        if !close_except([reaper.as_fd(), self.target.as_fd(), runc_pidfd, shepherd]) {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=post-fork best-effort SIGKILL on close_except failure
            let _ = pidfd_send_signal(&reaper, Signal::KILL);
        }
        loop {
            let mut fds = [PollFd::from_borrowed_fd(reaper.as_fd(), PollFlags::IN)];
            match poll(&mut fds, None) {
                Err(Errno::INTR) | Ok(0) => {}
                Ok(_) | Err(_) => break,
            }
        }
        let mut wait_status = 0;
        loop {
            // SAFETY: wait only for this shim's single reaper child.
            let found =
                unsafe { libc::waitpid(reaper_pid as i32, &raw mut wait_status, libc::__WALL) };
            if found < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            if found == reaper_pid as i32 && libc::WIFEXITED(wait_status) {
                exit(libc::WEXITSTATUS(wait_status));
            }
            exit(1);
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "post-fork raw-fd event loop inside container PID namespace with waitpid and poll teardown state"
    )]
    fn run_oci_reaper(
        &self,
        cmd: &Command<'_>,
        ready: &mut Prepared,
        status: BorrowedFd<'_>,
        oci_sig: BorrowedFd<'_>,
        runc_pidfd: BorrowedFd<'_>,
        shepherd: BorrowedFd<'_>,
    ) -> ! {
        die_with_parent();
        let children = become_subreaper().unwrap_or_else(|e| fail(status, Stage::Setup, e));
        let mut cmd_fd = -1;
        let (cmd_pid, _) = spawn::clone(None, &mut cmd_fd);
        if cmd_pid < 0 {
            let e = Errno::from_io_error(&io::Error::last_os_error()).unwrap_or(Errno::INVAL);
            fail(status, Stage::Setup, e);
        }
        if cmd_pid == 0 {
            self.run_oci_command(cmd, ready, status);
        }
        // SAFETY: clone returned a new pidfd exclusively to this reaper.
        let command = unsafe { OwnedFd::from_raw_fd(cmd_fd) };
        let target = self.target.as_fd();
        let mut stopping = !close_except([
            oci_sig,
            children.as_fd(),
            command.as_fd(),
            target,
            runc_pidfd,
            shepherd,
        ]);
        let mut cmd_reaped = false;
        let mut outcome = [1u8, 0];
        loop {
            loop {
                let mut wait_status = 0;
                // SAFETY: wait only for this reaper's children inside the container PID namespace.
                let found = unsafe {
                    libc::waitpid(-1, &raw mut wait_status, libc::WNOHANG | libc::__WALL)
                };
                if found < 0 {
                    if io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD) {
                        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=post-fork best-effort exit outcome send before _exit(0); monitor may have exited
                        let _ = send(oci_sig, &outcome, SendFlags::NOSIGNAL | SendFlags::DONTWAIT);
                        exit(0);
                    }
                    stopping = true;
                    break;
                }
                if found == 0 {
                    break;
                }
                if found == cmd_pid as i32 {
                    cmd_reaped = true;
                    stopping = true;
                    if libc::WIFEXITED(wait_status) {
                        outcome = [libc::WEXITSTATUS(wait_status) as u8, 0];
                    } else if libc::WIFSIGNALED(wait_status) {
                        outcome = [0, libc::WTERMSIG(wait_status) as u8];
                    }
                }
            }
            if stopping {
                if !cmd_reaped {
                    // SAFETY: cmd_pid is an unreaped child in the same container PID namespace.
                    // Sending SIGKILL to -cmd_pid kills its process group if it called setsid,
                    // or harmlessly returns ESRCH if it has not yet become a group leader.
                    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=post-fork best-effort SIGKILL to unreaped command process group
                    let _ = unsafe { libc::kill(-(cmd_pid as i32), libc::SIGKILL) };
                    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=post-fork best-effort SIGKILL to command pidfd
                    let _ = pidfd_send_signal(&command, Signal::KILL);
                }
                kill_children(children.as_fd());
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=post-fork best-effort 2ms sleep via poll during container child teardown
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
                PollFd::from_borrowed_fd(oci_sig, PollFlags::IN | PollFlags::RDHUP),
                PollFd::from_borrowed_fd(command.as_fd(), PollFlags::IN),
                PollFd::from_borrowed_fd(target, PollFlags::IN),
                PollFd::from_borrowed_fd(runc_pidfd, PollFlags::IN),
                PollFd::from_borrowed_fd(shepherd, PollFlags::IN),
            ];
            let timeout = Timespec {
                tv_sec: 1,
                tv_nsec: 0,
            };
            if poll(&mut fds, Some(&timeout)).is_err()
                || !fds[1].revents().is_empty()
                || !fds[2].revents().is_empty()
                || !fds[3].revents().is_empty()
                || !fds[4].revents().is_empty()
                || fds[0]
                    .revents()
                    .intersects(PollFlags::HUP | PollFlags::ERR | PollFlags::RDHUP)
            {
                stopping = true;
            } else if !fds[0].revents().is_empty() {
                let mut signal = [0u8; 1];
                if let Ok((1, _)) = recv(oci_sig, &mut signal, RecvFlags::DONTWAIT)
                    && (1..=64).contains(&signal[0])
                {
                    // SAFETY: cmd_fd denotes the live debug command even if its PID were reused.
                    unsafe {
                        libc::syscall(
                            libc::SYS_pidfd_send_signal,
                            cmd_fd,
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

    fn run_oci_command(
        &self,
        cmd: &Command<'_>,
        ready: &mut Prepared,
        status: BorrowedFd<'_>,
    ) -> ! {
        const STAGES: [Stage; 3] = [Stage::Stdin, Stage::Stdout, Stage::Stderr];
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=post-fork best-effort setsid; command may already lead a session
        let _ = rustix::process::setsid();
        die_with_parent();
        for (index, stream) in cmd.stdio.iter().enumerate() {
            let stage = STAGES[index];
            let done = match stream {
                Stream::Fd(fd) => {
                    let fd = ready.moved[index].as_ref().map_or(*fd, AsFd::as_fd);
                    match index {
                        0 => rustix::stdio::dup2_stdin(fd),
                        1 => rustix::stdio::dup2_stdout(fd),
                        _ => rustix::stdio::dup2_stderr(fd), // exhaustive-ok: matching stdio index 0/1/2
                    }
                }
                Stream::Read(_) | Stream::Write { .. } | Stream::Stdout => Err(Errno::INVAL),
            };
            if let Err(e) = done {
                fail(status, stage, e);
            }
        }
        if cmd.terminal {
            // SAFETY: descriptor 0 was placed by the loop above.
            let stdin = unsafe { BorrowedFd::borrow_raw(0) };
            if let Err(e) = rustix::process::ioctl_tiocsctty(stdin) {
                fail(status, Stage::Setup, e);
            }
        }
        let mut pid_text = [0u8; 64];
        if let Some(i) = cmd.pid_entry
            && let Some(entry) = cmd.env.get(i)
        {
            let pid = rustix::process::getpid().as_raw_nonzero().get();
            if write_pid_entry(&mut pid_text, entry, pid as u32) {
                ready.env[i] = pid_text.as_ptr().cast();
            }
        }
        let mut error = Errno::NOENT;
        for program in &cmd.program {
            if !self.live() {
                fail(status, Stage::Setup, Errno::SRCH);
            }
            // SAFETY: args and env are NUL-terminated arrays ending in null pointers.
            unsafe { libc::execve(program.as_ptr(), ready.args.as_ptr(), ready.env.as_ptr()) };
            let now = Errno::from_io_error(&io::Error::last_os_error()).unwrap_or(Errno::INVAL);
            match now {
                Errno::NOENT | Errno::NOTDIR => {}
                Errno::ACCESS => error = now,
                _ => {
                    // exhaustive-ok: rustix::io::Errno is an external OS errno type
                    child::complain(&cmd.exec_message, now, b"\n");
                    fail(status, Stage::Exec, now);
                }
            }
        }
        child::complain(&cmd.exec_message, error, b"\n");
        fail(status, Stage::Exec, error);
    }
}

fn recv_outcome(channel: BorrowedFd<'_>) -> Option<[u8; 2]> {
    let mut bytes = [0u8; 2];
    let (n, _) = recv(channel, &mut bytes, RecvFlags::DONTWAIT).ok()?;
    (n == 2).then_some(bytes)
}

fn reset_signals() {
    let default = [0u64; 4];
    for signal in 1..=64 {
        // SAFETY: zeroed default disposition with the Linux kernel sigset size of 8 bytes.
        unsafe { libc::syscall(libc::SYS_rt_sigaction, signal, default.as_ptr(), 0, 8) };
    }
    let mut none = MaybeUninit::<libc::sigset_t>::uninit();
    // SAFETY: `none` is valid for writing.
    unsafe { libc::sigemptyset(none.as_mut_ptr()) };
    // SAFETY: `none` was initialized by sigemptyset above.
    unsafe { libc::sigprocmask(libc::SIG_SETMASK, none.as_ptr(), std::ptr::null_mut()) };
}

fn apply_cpu_and_mem(ready: &Prepared, status: BorrowedFd<'_>) {
    if !ready.cpus.is_empty() {
        let bytes = ready.cpus.len() * size_of::<u64>();
        // SAFETY: the CPU mask slice is valid for `bytes` bytes.
        let result =
            unsafe { libc::syscall(libc::SYS_sched_setaffinity, 0, bytes, ready.cpus.as_ptr()) };
        if result < 0 {
            let e = Errno::from_io_error(&io::Error::last_os_error()).unwrap_or(Errno::INVAL);
            fail(status, Stage::CpuBind, e);
        }
    }
    if let Some((mode, mask)) = &ready.memory {
        let nodes = if mask.is_empty() {
            std::ptr::null()
        } else {
            mask.as_ptr()
        };
        let bits = mask.len() * usize::BITS as usize;
        // SAFETY: native-word mask covering `bits` bits, or null with zero bits.
        let result = unsafe { libc::syscall(libc::SYS_set_mempolicy, *mode, nodes, bits) };
        if result < 0 {
            let e = Errno::from_io_error(&io::Error::last_os_error()).unwrap_or(Errno::INVAL);
            fail(status, Stage::MemBind, e);
        }
    }
}

fn die_with_parent() {
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=post-fork best-effort PR_SET_PDEATHSIG; cannot abort cleanly here
    let _ = rustix::process::set_parent_process_death_signal(Some(Signal::KILL));
}

fn write_pid_entry(buf: &mut [u8], entry: &CStr, mut pid: u32) -> bool {
    let bytes = entry.to_bytes();
    let Some(name) = bytes.iter().position(|&b| b == b'=').map(|i| i + 1) else {
        return false;
    };
    let mut digits = [0u8; 10];
    let mut at = digits.len();
    loop {
        at -= 1;
        digits[at] = b'0' + (pid % 10) as u8;
        pid /= 10;
        if pid == 0 {
            break;
        }
    }
    let digits = &digits[at..];
    let len = name + digits.len();
    if len >= buf.len() {
        return false;
    }
    buf[..name].copy_from_slice(&bytes[..name]);
    buf[name..len].copy_from_slice(digits);
    buf[len] = 0;
    true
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
fn close_except<const N: usize>(keep: [BorrowedFd<'_>; N]) -> bool {
    let mut fds = keep.map(|f| f.as_raw_fd() as u32);
    fds.sort_unstable();
    let mut first = 0;
    for end in fds.into_iter().chain([u32::MAX]) {
        if first < end {
            // SAFETY: after the private fork this file table is unshared.
            // Only the excluded descriptors are used before _exit.
            if unsafe { libc::syscall(libc::SYS_close_range, first, end - 1, 0) } != 0 {
                return false;
            }
        }
        first = end.saturating_add(1);
    }
    true
}
