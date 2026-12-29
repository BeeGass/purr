//! What a child does between fork and exec. It allocates nothing, takes no lock and never
//! panics.

use std::ffi::CStr;
use std::io::{self, IoSlice};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use rustix::fs::{Access, Mode, OFlags};
use rustix::io::Errno;
use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags, sendmsg};
use rustix::process::{Gid, Uid};
use rustix::thread::LinkNameSpaceType;

use super::{Command, FAILED, OPENED, Prepared, READABLE, STDERR, STDOUT, Stage, Stream};
use crate::prolog;
use crate::view::{self, View};

fn report(to: BorrowedFd<'_>, kind: u8, stage: Stage, error: i32, fd: Option<BorrowedFd<'_>>) {
    let code = error.to_le_bytes();
    let record = [kind, stage as u8, 0, 0, code[0], code[1], code[2], code[3]];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    let fds;
    if let Some(fd) = fd {
        fds = [fd];
        control.push(SendAncillaryMessage::ScmRights(&fds));
    }
    // There is nothing to do if the parent is gone.
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=post-fork best-effort status sendmsg; nothing to do if parent closed socket
    let _ = sendmsg(
        to,
        &[IoSlice::new(&record)],
        &mut control,
        SendFlags::NOSIGNAL,
    );
}

pub(crate) fn exit(code: i32) -> ! {
    // SAFETY: ends the process without running anything of the parent's.
    unsafe { libc::_exit(code) }
}

/// The C library's words for what a start usually fails with; `strerror` may not be called
/// here.
fn words(error: Errno) -> &'static [u8] {
    match error {
        Errno::NOENT => b"No such file or directory",
        Errno::ACCESS => b"Permission denied",
        Errno::PERM => b"Operation not permitted",
        Errno::NOTDIR => b"Not a directory",
        Errno::NOEXEC => b"Exec format error",
        Errno::NOMEM => b"Cannot allocate memory",
        Errno::TOOBIG => b"Argument list too long",
        Errno::TXTBSY => b"Text file busy",
        _ => b"error", // exhaustive-ok: rustix::io::Errno is an external OS errno type
    }
}

/// Writes `before`, the reason and `after` to standard error in one piece.
pub(crate) fn complain(before: &[u8], error: Errno, after: &[u8]) {
    if before.is_empty() {
        return;
    }
    // SAFETY: descriptor 2 is in place when this is called.
    let out = unsafe { BorrowedFd::borrow_raw(2) };
    let parts = [
        IoSlice::new(before),
        IoSlice::new(words(error)),
        IoSlice::new(after),
    ];
    // The exit status says it too.
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=post-fork best-effort stderr diagnostic writev; exit status also reports failure
    let _ = rustix::io::writev(out, &parts);
}

/// Runs the prolog that has to succeed. A task that it fails says so and ends.
fn required_prolog(
    program: &CStr,
    env: &mut Vec<*const libc::c_char>,
    said: &mut prolog::Room,
    status: BorrowedFd<'_>,
) {
    let code = match prolog::run(program, env, said) {
        Ok(0) => return,
        Ok(code) => code,
        Err(e) => fail(status, Stage::Setup, e),
    };
    let mut digits = [0_u8; 10];
    let parts = [
        IoSlice::new(b"slurmstepd: error: --task-prolog failed status="),
        IoSlice::new(decimal(code as u32, &mut digits)),
        IoSlice::new(b"\n"),
    ];
    // SAFETY: descriptor 2 is in place.
    let out = unsafe { BorrowedFd::borrow_raw(2) };
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=post-fork best-effort stderr diagnostic writev before _exit(1)
    let _ = rustix::io::writev(out, &parts);
    // The task says it, so that nothing else has to.
    exit(1);
}

pub(super) fn fail(status: BorrowedFd<'_>, stage: Stage, error: Errno) -> ! {
    report(status, FAILED, stage, error.raw_os_error(), None);
    // A program that cannot be started ends with the error number, as under Slurm.
    exit(if stage == Stage::Exec {
        error.raw_os_error()
    } else {
        1
    })
}

fn reset_signals() {
    // The kernel's own call, not the C library's `signal`, which takes a lock for `SIGABRT`
    // that another thread of the parent may have held at the fork. All zeros is the default
    // disposition, without flags, in the kernel's structure.
    let default = [0_u64; 4];
    for signal in 1..=64 {
        // SAFETY: restoring the default disposition from a structure at least as large as the
        // kernel's; 8 is the size of its signal set. SIGKILL and SIGSTOP just fail.
        unsafe { libc::syscall(libc::SYS_rt_sigaction, signal, default.as_ptr(), 0, 8) };
    }
    let mut none = MaybeUninit::<libc::sigset_t>::uninit();
    // SAFETY: `none` is valid for writing.
    unsafe { libc::sigemptyset(none.as_mut_ptr()) };
    // SAFETY: `none` was initialised by the call above.
    unsafe { libc::sigprocmask(libc::SIG_SETMASK, none.as_ptr(), std::ptr::null_mut()) };
}

fn set_limit(resource: u32, soft: u64) {
    let mut now = libc::rlimit64 {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: a query of our own limit into a valid structure.
    if unsafe { libc::prlimit64(0, resource as _, std::ptr::null(), &raw mut now) } != 0 {
        return;
    }
    // A soft limit above the node's hard limit is lowered to it.
    let new = libc::rlimit64 {
        rlim_cur: soft.min(now.rlim_max),
        rlim_max: now.rlim_max,
    };
    // SAFETY: a change of our own limit from a valid structure.
    unsafe { libc::prlimit64(0, resource as _, &raw const new, std::ptr::null_mut()) };
}

fn open_file(stream: &Stream<'_>, read_write: bool) -> Result<OwnedFd, Errno> {
    let mode = Mode::from_raw_mode(0o666);
    match stream {
        Stream::Read(path) => rustix::fs::open(path, OFlags::RDONLY | OFlags::CLOEXEC, mode),
        Stream::Write {
            path,
            truncate,
            dirs,
            ..
        } => {
            for dir in dirs {
                // Existing ones are expected; a real problem shows when the file is opened.
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=post-fork best-effort mkdir; existing directories are expected and open reports real errors
                let _ = rustix::fs::mkdir(dir, Mode::from_raw_mode(0o755));
            }
            let access = if read_write {
                OFlags::RDWR
            } else {
                OFlags::WRONLY
            };
            let mut flags = access | OFlags::CREATE | OFlags::APPEND | OFlags::CLOEXEC;
            if *truncate {
                flags |= OFlags::TRUNC;
            }
            rustix::fs::open(path, flags, mode)
        }
        Stream::Fd(_) | Stream::Stdout => Err(Errno::INVAL),
    }
}

fn move_to(target: usize, fd: BorrowedFd<'_>) -> Result<(), Errno> {
    match target {
        0 => rustix::stdio::dup2_stdin(fd),
        1 => rustix::stdio::dup2_stdout(fd),
        _ => rustix::stdio::dup2_stderr(fd), // exhaustive-ok: matching usize stdio fd index 0/1/other
    }
}

fn set_streams(cmd: &Command<'_>, ready: &Prepared, status: BorrowedFd<'_>) {
    const STAGES: [Stage; 3] = [Stage::Stdin, Stage::Stdout, Stage::Stderr];
    for (target, stream) in cmd.stdio.iter().enumerate() {
        let stage = STAGES[target];
        let tenant_tail =
            target == 1 && cmd.read_back && cmd.view.is_some_and(|v| v.tenant.is_some());
        let done = match stream {
            Stream::Fd(fd) => {
                let fd = ready.moved[target].as_ref().map_or(*fd, AsFd::as_fd);
                move_to(target, fd)
            }
            Stream::Stdout => {
                // SAFETY: descriptor 1 was set up in the round before.
                let out = unsafe { BorrowedFd::borrow_raw(1) };
                if matches!(cmd.stdio[1], Stream::Write { through: None, .. }) {
                    report(status, STDERR, stage, 0, Some(out));
                }
                move_to(target, out)
            }
            file => match open_file(file, tenant_tail) {
                Ok(fd) => {
                    // The tenant root has no procfs. Pass a descriptor opened
                    // with the task's own access rights to the supervisor.
                    if tenant_tail && is_regular(fd.as_fd()) {
                        report(status, READABLE, stage, 0, Some(fd.as_fd()));
                    }
                    let kind = match target {
                        1 => Some(STDOUT),
                        2 => Some(STDERR),
                        _ => None, // exhaustive-ok: matching usize stdio fd index 1/2/other
                    };
                    if let Some(kind) = kind {
                        report(status, kind, stage, 0, Some(fd.as_fd()));
                    }
                    let program = match file {
                        Stream::Write {
                            through: Some(through),
                            ..
                        } if is_regular(fd.as_fd()) => {
                            ready.moved[target].as_ref().map_or(*through, AsFd::as_fd)
                        }
                        Stream::Fd(_) | Stream::Read(_) | Stream::Write { .. } | Stream::Stdout => {
                            fd.as_fd()
                        }
                    };
                    let moved = move_to(target, program);
                    // Dropping would close it; exec does that for us.
                    #[expect(
                        clippy::mem_forget,
                        reason = "post-fork CLOEXEC fd is closed by exec; dropping would close it early"
                    )]
                    std::mem::forget(fd);
                    moved
                }
                Err(e) => Err(e),
            },
        };
        if let Err(e) = done {
            fail(status, stage, e);
        }
    }
    if cmd.read_back && cmd.view.is_none_or(|v| v.tenant.is_none()) {
        read_back(status);
    }
    report(status, OPENED, Stage::Setup, 0, None);
}

fn is_regular(file: BorrowedFd<'_>) -> bool {
    rustix::fs::fstat(file).is_ok_and(|s| rustix::fs::FileType::from_raw_mode(s.st_mode).is_file())
}

/// Opens standard output again, for reading. The child does it, with the owner's rights: what
/// the owner may write but not read stays unread.
fn read_back(status: BorrowedFd<'_>) {
    // SAFETY: descriptor 1 was set up before.
    let out = unsafe { BorrowedFd::borrow_raw(1) };
    // Only a regular file: opening a pipe would wait for its other side. The link leads to
    // the very file, whatever its name has come to mean since.
    if is_regular(out)
        && let Ok(fd) = rustix::fs::open(
            c"/proc/self/fd/1",
            OFlags::RDONLY | OFlags::CLOEXEC,
            Mode::empty(),
        )
    {
        report(status, READABLE, Stage::Setup, 0, Some(fd.as_fd()));
    }
}

/// Takes on the identity the program runs with.
fn become_user(cmd: &Command<'_>, ready: &Prepared, status: BorrowedFd<'_>) {
    if let Some(user) = &cmd.user {
        let (uid, gid) = (Uid::from_raw(user.uid), Gid::from_raw(user.gid));
        let changed = rustix::thread::set_thread_groups(&ready.groups)
            .and_then(|()| rustix::thread::set_thread_res_gid(gid, gid, gid))
            .and_then(|()| rustix::thread::set_thread_res_uid(uid, uid, uid));
        if let Err(e) = changed {
            fail(status, Stage::Setup, e);
        }
    }
}

/// Dies with the parent. Set after every change of identity, which clears it.
fn die_with_parent() {
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=post-fork best-effort PR_SET_PDEATHSIG; cannot report failure without aborting child setup
    let _ = rustix::process::set_parent_process_death_signal(Some(rustix::process::Signal::KILL));
}

/// Identity, directory and streams of a process that runs where the parent does.
fn in_place(cmd: &Command<'_>, ready: &Prepared, status: BorrowedFd<'_>) {
    become_user(cmd, ready, status);
    die_with_parent();
    // Before any file is opened, which makes directories that are missing: the program must
    // not start in one that was not there. File names are resolved by the parent.
    let no_dir = rustix::process::chdir(&cmd.dir).err();
    if no_dir.is_some()
        && let Err(e) = rustix::process::chdir(c"/tmp")
    {
        fail(status, Stage::Setup, e);
    }
    set_streams(cmd, ready, status);
    if let Some(e) = no_dir {
        // Said by the child, so that it comes before anything of the program's.
        complain(&cmd.no_dir_message, e, b": going to /tmp instead\n");
    }
}

/// Temporary storage is already private when streams open. A throwaway
/// overlay, where requested, must come later so the output files survive.
fn in_view(cmd: &Command<'_>, view: &View, ready: &Prepared, status: BorrowedFd<'_>) {
    if let Some(tenant) = &view.tenant {
        let isolate = || -> Result<(), Errno> {
            step_into(tenant.network.as_fd(), LinkNameSpaceType::Network)?;
            step_into(
                tenant.ipc.as_fd(),
                LinkNameSpaceType::InterProcessCommunication,
            )?;
            step_into(view.mounts.as_fd(), LinkNameSpaceType::Mount)?;
            rustix::process::chroot(tenant.root.as_c_str())?;
            rustix::process::chdir(c"/")?;
            rustix::thread::set_no_new_privs(true)?;
            rustix::thread::set_thread_groups(&[])?;
            let uid = Uid::from_raw(tenant.uid);
            let gid = Gid::from_raw(tenant.uid);
            rustix::thread::set_thread_res_gid(gid, gid, gid)?;
            rustix::thread::set_thread_res_uid(uid, uid, uid)?;
            die_with_parent();
            rustix::process::chdir(c"/work")
        };
        if let Err(e) = isolate() {
            fail(status, Stage::Setup, e);
        }
        return set_streams(cmd, ready, status);
    }
    if view.private_tmp
        && let Some(user) = &view.user
        && let Err(e) = step_into(user.as_fd(), LinkNameSpaceType::User)
    {
        fail(status, Stage::Setup, e);
    }
    if view.private_tmp {
        let first = view.streams.as_ref().unwrap_or(&view.mounts);
        if let Err(e) = step_into(first.as_fd(), LinkNameSpaceType::Mount) {
            fail(status, Stage::Setup, e);
        }
        if view.streams.is_none() {
            return in_place(cmd, ready, status);
        }
    }
    if let Some(user) = &cmd.user
        && let Err(e) = view::act_for(user, &ready.groups)
    {
        fail(status, Stage::Setup, e);
    }
    die_with_parent();
    set_streams(cmd, ready, status);
    if !view.private_tmp
        && let Some(user) = &view.user
        && let Err(e) = step_into(user.as_fd(), LinkNameSpaceType::User)
    {
        fail(status, Stage::Setup, e);
    }
    if let Err(e) = step_into(view.mounts.as_fd(), LinkNameSpaceType::Mount) {
        fail(status, Stage::Setup, e);
    }
    become_user(cmd, ready, status);
    die_with_parent();
    if let Err(e) = rustix::process::chdir(&cmd.dir) {
        fail(status, Stage::Setup, e);
    }
}

fn step_into(namespace: BorrowedFd<'_>, kind: LinkNameSpaceType) -> Result<(), Errno> {
    rustix::thread::move_into_link_name_space(namespace, Some(kind))
}

/// Writes the decimal digits of `n` to the end of `buf` and returns them.
fn decimal(mut n: u32, buf: &mut [u8; 10]) -> &[u8] {
    let mut at = buf.len();
    loop {
        at -= 1;
        buf[at] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            return &buf[at..];
        }
    }
}

/// Writes `NAME=pid` into `buf`, taking `NAME=` from `entry`.
fn with_pid(buf: &mut [u8], entry: &CStr, pid: u32) -> bool {
    let bytes = entry.to_bytes();
    let Some(name) = bytes.iter().position(|&b| b == b'=').map(|i| i + 1) else {
        return false;
    };
    let mut digits = [0_u8; 10];
    let digits = decimal(pid, &mut digits);
    let len = name + digits.len();
    if len >= buf.len() {
        return false;
    }
    buf[..name].copy_from_slice(&bytes[..name]);
    buf[name..len].copy_from_slice(digits);
    buf[len] = 0;
    true
}

/// Moves the calling process into a cgroup.
pub(super) fn enter(cgroup: BorrowedFd<'_>) -> Result<(), Errno> {
    let flags = OFlags::WRONLY | OFlags::CLOEXEC;
    let procs = rustix::fs::openat(cgroup, c"cgroup.procs", flags, Mode::empty())?;
    rustix::io::write(&procs, b"0").map(|_| ())
}

/// Affinity is applied only after the child has entered its cgroup.
fn bind(ready: &Prepared, status: BorrowedFd<'_>) {
    if !ready.cpus.is_empty() {
        let bytes = ready.cpus.len() * size_of::<u64>();
        // SAFETY: the mask is valid for `bytes` bytes.
        let result =
            unsafe { libc::syscall(libc::SYS_sched_setaffinity, 0, bytes, ready.cpus.as_ptr()) };
        if result < 0 {
            fail(
                status,
                Stage::CpuBind,
                Errno::from_io_error(&io::Error::last_os_error()).unwrap_or(Errno::INVAL),
            );
        }
    }
    if let Some((mode, mask)) = &ready.memory {
        let nodes = if mask.is_empty() {
            std::ptr::null()
        } else {
            mask.as_ptr()
        };
        let bits = mask.len() * usize::BITS as usize;
        // SAFETY: a native-word mask for exactly `bits` bits or NULL with zero length.
        let result = unsafe { libc::syscall(libc::SYS_set_mempolicy, *mode, nodes, bits) };
        if result < 0 {
            fail(
                status,
                Stage::MemBind,
                Errno::from_io_error(&io::Error::last_os_error()).unwrap_or(Errno::INVAL),
            );
        }
    }
}

fn temporary_directory(cmd: &Command<'_>, ready: &mut Prepared) {
    if let Some(i) = cmd.tmp_entry
        && let Some(entry) = cmd.env.get(i)
    {
        let value = entry.to_bytes_with_nul();
        let path = value
            .iter()
            .position(|&b| b == b'=')
            .map(|at| &value[at + 1..]);
        let usable = path
            .and_then(|p| CStr::from_bytes_with_nul(p).ok())
            .is_some_and(|p| {
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=post-fork best-effort TMPDIR mkdir; following access check falls back to /tmp
                let _ = rustix::fs::mkdir(p, Mode::from_raw_mode(0o755));
                !p.is_empty() && rustix::fs::access(p, Access::WRITE_OK | Access::EXEC_OK).is_ok()
            });
        if !usable {
            ready.env[i] = c"TMPDIR=/tmp".as_ptr();
        }
    }
}

pub(super) fn child(cmd: &Command<'_>, ready: &mut Prepared, status: BorrowedFd<'_>) -> ! {
    start(cmd, ready, status, None)
}

pub(super) fn start(
    cmd: &Command<'_>,
    ready: &mut Prepared,
    status: BorrowedFd<'_>,
    runtime: Option<&super::debug::Runtime>,
) -> ! {
    reset_signals();
    // A session of its own: signals for the parent's terminal or group do not reach it.
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=post-fork best-effort setsid; child may already lead a session
    let _ = rustix::process::setsid();
    for &(resource, soft) in &cmd.limits {
        set_limit(resource, soft);
    }
    bind(ready, status);
    if let Some(nice) = cmd.niceness {
        // SAFETY: takes numbers only. Refused only for a lower value, which is not asked for.
        unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, nice) };
    }
    rustix::process::umask(Mode::from_raw_mode(cmd.umask));
    // Nothing but the standard streams reaches the program, whatever a library has opened.
    // SAFETY: only sets a flag on descriptors; older kernels refuse, which changes nothing.
    let closed = unsafe {
        libc::syscall(
            libc::SYS_close_range,
            3_u32,
            u32::MAX,
            libc::CLOSE_RANGE_CLOEXEC,
        )
    };
    if let Some(runtime) = runtime {
        if closed != 0 {
            fail(status, Stage::Setup, Errno::PERM);
        }
        if let Err(e) = runtime.prepare(cmd) {
            fail(status, Stage::Setup, e);
        }
        become_user(cmd, ready, status);
        if let Err(e) = runtime.enter() {
            fail(status, Stage::Setup, e);
        }
        die_with_parent();
        set_streams(cmd, ready, status);
    } else {
        match cmd.view {
            None => in_place(cmd, ready, status),
            Some(view) => in_view(cmd, view, ready, status),
        }
    }
    if cmd.terminal {
        // SAFETY: descriptor 0 is open.
        let stdin = unsafe { BorrowedFd::borrow_raw(0) };
        if let Err(e) = rustix::process::ioctl_tiocsctty(stdin) {
            fail(status, Stage::Setup, e);
        }
    }
    temporary_directory(cmd, ready);
    let mut pid_text = [0_u8; 64];
    if let Some(i) = cmd.pid_entry
        && let Some(entry) = cmd.env.get(i)
    {
        let pid = rustix::process::getpid().as_raw_nonzero().get();
        if with_pid(&mut pid_text, entry, pid as u32) {
            ready.env[i] = pid_text.as_ptr().cast();
        }
    }
    if let Some([before, after]) = &cmd.announce {
        let mut digits = [0_u8; 10];
        let pid = rustix::process::getpid().as_raw_nonzero().get();
        let parts = [
            IoSlice::new(before),
            IoSlice::new(decimal(pid as u32, &mut digits)),
            IoSlice::new(after),
        ];
        // SAFETY: descriptor 2 is in place.
        let out = unsafe { BorrowedFd::borrow_raw(2) };
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=post-fork best-effort pid announcement writev to stderr
        let _ = rustix::io::writev(out, &parts);
    }
    if let Some(program) = cmd.prolog
        && let Some(said) = &mut ready.said
        && let Err(e) = prolog::run(program, &mut ready.env, said)
    {
        fail(status, Stage::Setup, e);
    }
    if let Some(program) = cmd.user_prolog
        && let Some(said) = &mut ready.user_said
    {
        required_prolog(program, &mut ready.env, said, status);
    }
    // Only now, so that the prolog does not have it.
    if let Some(fd) = cmd.keep
        && let Err(e) = rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::empty())
    {
        fail(status, Stage::Setup, e);
    }
    let mut error = Errno::NOENT;
    for program in &cmd.program {
        if let Some(runtime) = runtime
            && !runtime.live()
        {
            fail(status, Stage::Setup, Errno::SRCH);
        }
        // SAFETY: the vectors end with a null pointer, and every string they point to is
        // NUL-terminated and alive.
        unsafe { libc::execve(program.as_ptr(), ready.args.as_ptr(), ready.env.as_ptr()) };
        let now = Errno::from_io_error(&io::Error::last_os_error()).unwrap_or(Errno::INVAL);
        // As `execvp`: keep looking past what is not there, and remember a refusal.
        match now {
            Errno::NOENT | Errno::NOTDIR => {}
            Errno::ACCESS => error = now,
            _ => {
                // exhaustive-ok: rustix::io::Errno is an external OS errno type
                complain(&cmd.exec_message, now, b"\n");
                fail(status, Stage::Exec, now)
            }
        }
    }
    complain(&cmd.exec_message, error, b"\n");
    fail(status, Stage::Exec, error)
}
