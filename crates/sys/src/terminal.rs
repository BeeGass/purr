//! Handing the terminal to a child, as a shell does for its foreground job.

use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::process::CommandExt;
use std::process::Command;

/// `tcsetpgrp` with `SIGTTOU` ignored, so that it also works from the background.
fn set_front(fd: libc::c_int, group: libc::pid_t) -> libc::c_int {
    // SAFETY: ignoring a signal is always allowed and async-signal-safe.
    let old = unsafe { libc::signal(libc::SIGTTOU, libc::SIG_IGN) };
    // SAFETY: a plain system call; a bad descriptor or group is an error, not undefined.
    let rc = unsafe { libc::tcsetpgrp(fd, group) };
    // SAFETY: puts back the disposition that was just replaced.
    unsafe { libc::signal(libc::SIGTTOU, old) };
    rc
}

/// Makes the child of `command` the leader of a new process group in the foreground of the
/// terminal on its standard input, before it runs its program.
pub fn in_foreground(command: &mut Command) {
    command.process_group(0);
    let hook = || {
        // SAFETY: getpid has no preconditions.
        let child = unsafe { libc::getpid() };
        // Without the terminal the program still runs, only without job control.
        set_front(libc::STDIN_FILENO, child);
        Ok(())
    };
    // SAFETY: the hook only makes async-signal-safe calls and does not allocate.
    unsafe { command.pre_exec(hook) };
}

/// Puts the process group `group` in the foreground of the terminal `tty`.
pub fn give(tty: BorrowedFd<'_>, group: i32) -> io::Result<()> {
    if set_front(tty.as_raw_fd(), group) == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}
