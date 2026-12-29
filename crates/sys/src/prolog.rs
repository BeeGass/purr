//! The program a child runs before its own, in its place and with its environment, whose
//! output changes that environment: a line `export NAME=value` sets a variable, `unset NAME`
//! removes one and `print text` goes to standard output. It is `TaskProlog` of `slurm.conf(5)`.
//!
//! This runs between fork and exec: no allocation, no locks, no panics. What it needs is
//! made before the fork by [`Room::new`].

use std::ffi::CStr;
use std::io::IoSlice;
use std::os::fd::BorrowedFd;

use rustix::fs::{Mode, OFlags};
use rustix::io::Errno;
use rustix::pipe::PipeFlags;

use crate::spawn::{complain, exit, fork};

/// Most of what it says that is read.
const SAID: usize = 64 * 1024;
/// Most variables it can add.
pub(crate) const ADDED: usize = 1024;

/// Where its output goes, to which the environment then points.
pub(crate) struct Room(Vec<u8>);

impl Room {
    /// Space for the output of a prolog.
    pub(crate) fn new() -> Self {
        // One more, so that the last line can be ended.
        Self(vec![0; SAID + 1])
    }
}

/// Runs `prolog` with the environment `env`, which ends with a null pointer and has room for
/// [`ADDED`] more, and applies what it says. A prolog that fails changes nothing but what it
/// has said.
pub(crate) fn run(
    prolog: &CStr,
    env: &mut Vec<*const libc::c_char>,
    room: &mut Room,
) -> Result<i32, Errno> {
    let (read, write) = rustix::pipe::pipe_with(PipeFlags::CLOEXEC)?;
    let pid = fork().map_err(|e| Errno::from_io_error(&e).unwrap_or(Errno::IO))?;
    if pid == 0 {
        // The task's input is the task's: the prolog reads nothing.
        if let Ok(null) = rustix::fs::open(c"/dev/null", OFlags::RDONLY, Mode::empty()) {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=post-fork best-effort stdin redirect to /dev/null before execve
            let _ = rustix::stdio::dup2_stdin(&null);
        }
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=post-fork best-effort stdout redirect to pipe before execve
        let _ = rustix::stdio::dup2_stdout(&write);
        let args = [prolog.as_ptr(), std::ptr::null()];
        // SAFETY: both vectors end with a null pointer, and every string they point to is
        // NUL-terminated and alive.
        unsafe { libc::execve(prolog.as_ptr(), args.as_ptr(), env.as_ptr()) };
        let error = std::io::Error::last_os_error();
        let error = Errno::from_io_error(&error).unwrap_or(Errno::IO);
        complain(
            b"slurmstepd: error: cannot run the task prolog: ",
            error,
            b"\n",
        );
        exit(127);
    }
    drop(write);
    let said = &mut room.0[..SAID];
    // What is beyond the room for it is read and dropped, so that the prolog can end.
    let mut len = 0;
    let mut spill = [0_u8; 512];
    loop {
        let into = if len < said.len() {
            &mut said[len..]
        } else {
            &mut spill[..]
        };
        match rustix::io::read(&read, into) {
            Ok(0) => break,
            Ok(n) => len = (len + n).min(SAID),
            Err(Errno::INTR) => {}
            Err(_) => break,
        }
    }
    let mut code = 0;
    if let Some(pid) = rustix::process::Pid::from_raw(pid) {
        let wait = || rustix::process::waitpid(Some(pid), rustix::process::WaitOptions::empty());
        code = loop {
            match wait() {
                Err(Errno::INTR) => {}
                Ok(Some((_, status))) => {
                    let signalled = || status.terminating_signal().map_or(1, |s| 128 + s);
                    break status.exit_status().unwrap_or_else(signalled);
                }
                // Whatever went wrong there, it did not succeed.
                _ => break 1,
            }
        };
    }
    let end = len + 1;
    room.0[len] = 0;
    apply(&mut room.0[..end], env);
    Ok(code)
}

/// Removes the variable of this name.
fn remove(env: &mut Vec<*const libc::c_char>, name: &[u8]) {
    let mut at = 0;
    // The last entry is the null pointer that ends the list.
    while at + 1 < env.len() {
        // SAFETY: every other entry is a NUL-terminated string.
        let entry = unsafe { CStr::from_ptr(env[at]) }.to_bytes();
        let value = entry.strip_prefix(name);
        if value.is_some_and(|rest| rest.first() == Some(&b'=')) {
            env.remove(at);
        } else {
            at += 1;
        }
    }
}

/// Applies the lines of `text`, which ends with a NUL byte.
fn apply(mut text: &mut [u8], env: &mut Vec<*const libc::c_char>) {
    while !text.is_empty() {
        let end = text.iter().position(|&b| b == b'\n');
        let end = end.unwrap_or(text.len() - 1);
        let (line, rest) = std::mem::take(&mut text).split_at_mut(end + 1);
        text = rest;
        // It becomes a string of its own, which the environment may point to.
        line[end] = 0;
        let line = &line[..];
        if let Some(said) = line[..end].strip_prefix(b"print ") {
            // SAFETY: standard output is in place when a prolog is run.
            let out = unsafe { BorrowedFd::borrow_raw(1) };
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=post-fork best-effort writev of TaskProlog print line to stdout
            let _ = rustix::io::writev(out, &[IoSlice::new(said), IoSlice::new(b"\n")]);
        } else if let Some(name) = line[..end].strip_prefix(b"unset ") {
            remove(env, name);
        } else if let Some(entry) = line.strip_prefix(b"export ")
            && let Some(equals) = entry.iter().position(|&b| b == b'=')
            && equals > 0
        {
            remove(env, &entry[..equals]);
            if env.len() < env.capacity() {
                env.insert(env.len() - 1, entry.as_ptr().cast());
            }
        }
    }
}
