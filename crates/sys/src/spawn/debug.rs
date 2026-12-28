//! An exact debugger borrows only a supervised rank's live runtime.
//! No path, process or namespace descriptor comes from a client. A root
//! shepherd can enter only its own job mount. Application namespaces are
//! entered after dropping all host IDs to the job owner.
mod guard;

use std::ffi::CStr;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{AtFlags, Mode, OFlags, StatxFlags, openat, statx};
use rustix::io::Errno;
use rustix::thread::{CapabilitySet, CapabilitySets, LinkNameSpaceType as Ns};

use super::{Command, Identity, View};
pub use guard::Guard;

const NS: [(&CStr, Ns); 8] = [
    (c"ns/user", Ns::User),
    (c"ns/pid", Ns::ProcessID),
    (c"ns/time", Ns::Time),
    (c"ns/net", Ns::Network),
    (c"ns/ipc", Ns::InterProcessCommunication),
    (c"ns/uts", Ns::HostNameAndNISDomainName),
    (c"ns/cgroup", Ns::ControlGroup),
    (c"ns/mnt", Ns::Mount),
];

fn deny(why: &str) -> io::Error {
    io::Error::other(format!("exact debugging refused: {why}"))
}

fn field<'a>(status: &'a str, key: &str) -> io::Result<&'a str> {
    unique(status, key).ok_or_else(|| deny("incomplete or ambiguous process status"))
}

// Also used after fork, where a constructed error would allocate.
fn unique<'a>(status: &'a str, key: &str) -> Option<&'a str> {
    let mut values = status.lines().filter_map(|s| s.strip_prefix(key));
    let value = values.next()?;
    values.next().is_none().then(|| value.trim())
}

fn numbers(line: &str) -> io::Result<Vec<u32>> {
    line.split_ascii_whitespace()
        .map(|n| n.parse().map_err(|_| deny("invalid process identity")))
        .collect()
}

fn owner(status: &str, user: &Identity) -> io::Result<()> {
    let mut groups = user.groups.clone();
    groups.sort_unstable();
    if matches!(user.uid, 0 | u32::MAX)
        || matches!(user.gid, 0 | u32::MAX)
        || numbers(field(status, "Uid:")?)? != [user.uid; 4]
        || numbers(field(status, "Gid:")?)? != [user.gid; 4]
        || numbers(field(status, "Groups:")?)? != groups
    {
        return Err(deny("rank credentials differ from its unprivileged owner"));
    }
    for field_name in ["CapInh:", "CapPrm:", "CapEff:", "CapAmb:"] {
        if u64::from_str_radix(field(status, field_name)?, 16) != Ok(0) {
            return Err(deny("privileged task"));
        }
    }
    Ok(())
}

fn read(dir: BorrowedFd<'_>, name: &CStr) -> io::Result<String> {
    let fd = openat(dir, name, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty())?;
    let mut text = String::new();
    File::from(fd).take(1 << 20).read_to_string(&mut text)?;
    if text.len() >= 1 << 20 {
        return Err(deny("oversized process metadata"));
    }
    Ok(text)
}

// Kernel-supplied inode and mount IDs, without statting a potentially
// blocking application filesystem from the supervisor.
fn object(fd: BorrowedFd<'_>) -> io::Result<[u64; 2]> {
    let text = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.as_raw_fd()))?;
    let id = |name| {
        field(&text, name)?
            .parse()
            .map_err(|_| deny("missing object identity"))
    };
    Ok([id("mnt_id:")?, id("ino:")?])
}

fn same(left: BorrowedFd<'_>, right: BorrowedFd<'_>) -> io::Result<bool> {
    Ok(object(left)? == object(right)?)
}

fn ns(dir: BorrowedFd<'_>, name: &CStr) -> io::Result<OwnedFd> {
    Ok(openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::CLOEXEC,
        Mode::empty(),
    )?)
}

// Linux nsfs NS_GET_PARENT and NS_GET_USERNS return newly owned fds.
fn related(fd: BorrowedFd<'_>, parent: bool) -> io::Result<OwnedFd> {
    let request = if parent { 0xb702 } else { 0xb701 };
    // SAFETY: both ioctl operations take no pointer, only a namespace fd.
    let result = unsafe { libc::ioctl(fd.as_raw_fd(), request as _, 0) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the successful ioctl returned a new unowned descriptor.
    Ok(unsafe { OwnedFd::from_raw_fd(result) })
}

fn check_user(
    dir: BorrowedFd<'_>,
    inside: BorrowedFd<'_>,
    outside: BorrowedFd<'_>,
    who: &Identity,
) -> io::Result<()> {
    let mut uid = u32::MAX;
    // SAFETY: NS_GET_OWNER_UID writes one uid_t into this live u32.
    if unsafe { libc::ioctl(inside.as_raw_fd(), 0xb704 as _, &raw mut uid) } != 0
        || uid != who.uid
        || !same(related(inside, true)?.as_fd(), outside)?
        || numbers(&read(dir, c"uid_map")?)? != [who.uid, who.uid, 1]
        || numbers(&read(dir, c"gid_map")?)? != [who.gid, who.gid, 1]
    {
        return Err(deny(
            "requires a direct owner-created user namespace with one unchanged, non-root UID and GID",
        ));
    }
    Ok(())
}

fn affinity(pid: i32) -> Result<[u64; 1024], Errno> {
    let mut mask = [0u64; 1024];
    // SAFETY: output covers the supplied size. Linux writes the task CPU mask.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_sched_getaffinity,
            pid,
            size_of_val(&mask),
            mask.as_mut_ptr(),
        )
    };
    if rc <= 0 { Err(Errno::INVAL) } else { Ok(mask) }
}

fn limit(pid: i32, index: usize) -> Result<libc::rlimit64, Errno> {
    let mut out = libc::rlimit64 {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: read-only prlimit query with a valid output object.
    if unsafe { libc::prlimit64(pid, index as _, std::ptr::null(), &raw mut out) } != 0 {
        return Err(Errno::PERM);
    }
    Ok(out)
}

fn same_object(proc: BorrowedFd<'_>, name: &CStr, pinned: BorrowedFd<'_>) -> Result<(), Errno> {
    let flags = AtFlags::STATX_DONT_SYNC;
    let need = StatxFlags::MNT_ID | StatxFlags::INO;
    let current = statx(proc, name, flags, need)?;
    let seen = statx(pinned, c"", flags | AtFlags::EMPTY_PATH, need)?;
    if (seen.stx_mask & current.stx_mask & need.bits()) != need.bits()
        || (seen.stx_mnt_id, seen.stx_ino) != (current.stx_mnt_id, current.stx_ino)
    {
        return Err(Errno::STALE);
    }
    Ok(())
}

// Reopen only kernel metadata, under the original proc directory. Compare
// the selected fields again in the forked child. The process name and
// counters are deliberately free to change.
struct Security {
    status: OwnedFd,
    expected: String,
    cgroup: OwnedFd,
    membership: String,
}

impl Security {
    fn new(proc: BorrowedFd<'_>, status: String) -> io::Result<Self> {
        if status.len() >= 16_384 {
            return Err(deny("rank credential record exceeds the debugger limit"));
        }
        let flags = OFlags::RDONLY | OFlags::CLOEXEC;
        Ok(Self {
            status: openat(proc, c"status", flags, Mode::empty())?,
            expected: status,
            cgroup: openat(proc, c"cgroup", flags, Mode::empty())?,
            membership: read(proc, c"cgroup")?,
        })
    }

    // procfs formats membership relative to the reader's cgroup
    // namespace. Compare both observations in the supervisor's namespace.
    fn check_membership(&self) -> Result<(), Errno> {
        let mut buf = [0u8; 16_384];
        let n = rustix::io::read(&self.cgroup, &mut buf)?;
        if self.membership.as_bytes() != &buf[..n] {
            return Err(Errno::STALE);
        }
        Ok(())
    }

    fn check_credentials(&self) -> Result<(), Errno> {
        let mut buf = [0u8; 16_384];
        let n = rustix::io::read(&self.status, &mut buf)?;
        let status = std::str::from_utf8(&buf[..n]).map_err(|_| Errno::INVAL)?;
        for key in [
            "Uid:",
            "Gid:",
            "Groups:",
            "Umask:",
            "CapPrm:",
            "CapEff:",
            "CapAmb:",
            "CapInh:",
            "CapBnd:",
            "Seccomp:",
            "Seccomp_filters:",
        ] {
            if unique(status, key) != unique(&self.expected, key) {
                return Err(Errno::STALE);
            }
        }
        Ok(())
    }
}

fn namespaces(
    proc: BorrowedFd<'_>,
    me: BorrowedFd<'_>,
    view: Option<&View>,
    user: &Identity,
) -> io::Result<Vec<(Ns, OwnedFd, bool)>> {
    let mut namespaces: Vec<(Ns, OwnedFd, bool)> = Vec::new();
    for (name, kind) in NS {
        let fd = ns(proc, name)?;
        let own = ns(me, name)?;
        let expected = view
            .filter(|_| kind == Ns::Mount)
            .map_or(&own, |v| &v.mounts);
        let changed = !same(fd.as_fd(), expected.as_fd())?;
        if changed {
            match kind {
                Ns::User => check_user(proc, fd.as_fd(), own.as_fd(), user)?,
                Ns::ProcessID | Ns::Time => return Err(deny("PID or time namespace changed")),
                _ => {
                    // exhaustive-ok: rustix::thread::LinkNameSpaceType is an external enum
                    let Some((Ns::User, parent, true)) = namespaces.first() else {
                        return Err(deny("foreign privileged namespace"));
                    };
                    if !same(related(fd.as_fd(), false)?.as_fd(), parent.as_fd())? {
                        return Err(deny("namespace belongs to a different user namespace"));
                    }
                }
            }
        }
        namespaces.push((kind, fd, changed));
    }
    Ok(namespaces)
}

/// Kernel handles for a single live supervised process. They never leave
/// this node and all close on successful execution.
pub struct Runtime {
    pid: i32,
    target: OwnedFd,
    proc: OwnedFd,
    root: OwnedFd,
    cwd: OwnedFd,
    exe: OwnedFd,
    namespaces: Vec<(Ns, OwnedFd, bool)>,
    user: Identity,
    limits: Vec<libc::rlimit64>,
    mask: [u64; 1024],
    nice: i32,
    umask: u32,
    observation: Vec<u8>,
    group: OwnedFd,
    security: Security,
}

impl Runtime {
    /// Capture only the metadata needed for admission and execution, never
    /// the task environment, address space or file descriptors.
    ///
    /// # Errors
    /// Returns an error if the caller is not root, the target is not a live managed
    /// process inside `group` with matching credentials, namespaces, and policy, or
    /// any `/proc` or syscall inspection fails.
    pub fn capture(
        pid: u32,
        target: BorrowedFd<'_>,
        user: Identity,
        view: Option<&View>,
        group: BorrowedFd<'_>,
    ) -> io::Result<Self> {
        if !rustix::process::geteuid().is_root()
            || pid <= 1
            || pid > i32::MAX as u32
            || view.is_some_and(|v| v.user.is_some() || v.tenant.is_some())
        {
            return Err(deny("requires a managed system job"));
        }
        let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", target.as_raw_fd()))?;
        if field(&info, "Pid:")?.parse::<u32>() != Ok(pid) {
            return Err(deny("stale rank pidfd"));
        }
        let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let proc = rustix::fs::open(format!("/proc/{pid}"), flags, Mode::empty())?;
        let me = rustix::fs::open(c"/proc/self", flags, Mode::empty())?;
        let status = read(proc.as_fd(), c"status")?;
        owner(&status, &user)?;
        let ours = read(me.as_fd(), c"status")?;
        for key in ["Seccomp:", "Seccomp_filters:", "CapBnd:"] {
            if field(&status, key)? != field(&ours, key)? {
                return Err(deny("rank has a different security policy"));
            }
        }
        if !read(group, c"cgroup.procs")?
            .lines()
            .any(|n| n.parse() == Ok(pid))
        {
            return Err(deny("rank is outside its step cgroup"));
        }
        let mut observation = Vec::new();
        let mut remember = |fd: BorrowedFd<'_>| -> io::Result<()> {
            for part in object(fd)? {
                observation.extend_from_slice(&part.to_le_bytes());
            }
            Ok(())
        };
        let root = openat(&proc, c"root", flags, Mode::empty())?;
        let cwd = openat(&proc, c"cwd", flags, Mode::empty())?;
        let exe = openat(&proc, c"exe", OFlags::PATH | OFlags::CLOEXEC, Mode::empty())?;
        for fd in [group, proc.as_fd(), root.as_fd(), cwd.as_fd(), exe.as_fd()] {
            remember(fd)?;
        }
        let namespaces = namespaces(proc.as_fd(), me.as_fd(), view, &user)?;
        for (_, fd, _) in &namespaces {
            remember(fd.as_fd())?;
        }
        let mut limits = Vec::new();
        for i in 0..16 {
            let bound = limit(pid as i32, i)?;
            if bound.rlim_max > limit(0, i)?.rlim_max {
                return Err(deny("rank hard limit exceeds supervisor policy"));
            }
            observation.extend_from_slice(&bound.rlim_cur.to_le_bytes());
            observation.extend_from_slice(&bound.rlim_max.to_le_bytes());
            limits.push(bound);
        }
        let mask = affinity(pid as i32)?;
        for word in &mask {
            observation.extend_from_slice(&word.to_le_bytes());
        }
        // SAFETY: the Linux syscall returns 20 minus nice, or -1 on error.
        let priority = unsafe { libc::syscall(libc::SYS_getpriority, libc::PRIO_PROCESS, pid) };
        if !(1..=40).contains(&priority) {
            return Err(deny("cannot read rank priority"));
        }
        let nice = 20 - priority as i32;
        observation.extend_from_slice(&nice.to_le_bytes());
        let umask = u32::from_str_radix(field(&status, "Umask:")?, 8)
            .map_err(|_| deny("missing task umask"))?;
        observation.extend_from_slice(&umask.to_le_bytes());
        let runtime = Self {
            pid: pid as i32,
            target: target.try_clone_to_owned()?,
            security: Security::new(proc.as_fd(), status)?,
            proc,
            root,
            cwd,
            exe,
            namespaces,
            user,
            limits,
            mask,
            nice,
            umask,
            observation,
            group: group.try_clone_to_owned()?,
        };
        if !runtime.live() {
            return Err(deny("rank exited during inspection"));
        }
        Ok(runtime)
    }

    /// A fixed-layout description for equality checking over a client round trip.
    #[must_use]
    pub fn observation(&self) -> &[u8] {
        &self.observation
    }

    /// Current CPU affinity, which may have narrowed since launch.
    #[must_use]
    pub fn cpus(&self) -> Vec<usize> {
        let mut ids = Vec::new();
        for (nth, &word) in self.mask.iter().enumerate() {
            let mut bits = word;
            while bits != 0 {
                ids.push(64 * nth + bits.trailing_zeros() as usize);
                bits &= bits - 1;
            }
        }
        ids
    }

    pub(super) fn live(&self) -> bool {
        let mut fds = [PollFd::new(&self.target, PollFlags::IN)];
        matches!(poll(&mut fds, Some(&Timespec::default())), Ok(0))
    }

    // Child only. No pathname under the application root is opened with
    // privilege. Recheck namespace objects through the pinned proc directory.
    pub(super) fn prepare(&self, cmd: &Command<'_>) -> Result<(), Errno> {
        if !self.live() || self.mask != affinity(0)? || self.mask != affinity(self.pid)? {
            return Err(Errno::SRCH);
        }
        for ((_, fd, _), (name, _)) in self.namespaces.iter().zip(NS) {
            let current = rustix::fs::statat(&self.proc, name, rustix::fs::AtFlags::empty())?;
            let seen = rustix::fs::fstat(fd)?;
            if (seen.st_dev, seen.st_ino) != (current.st_dev, current.st_ino) {
                return Err(Errno::STALE);
            }
        }
        rustix::thread::set_no_new_privs(true)?;
        rustix::process::umask(Mode::from_raw_mode(self.umask));
        // SAFETY: sets just this child to the pinned task's niceness.
        if unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, self.nice) } != 0 {
            return Err(Errno::PERM);
        }
        for (index, value) in self.limits.iter().enumerate() {
            let now = limit(self.pid, index)?;
            if value.rlim_cur != now.rlim_cur || value.rlim_max != now.rlim_max {
                return Err(Errno::STALE);
            }
            // SAFETY: installs both limits from a previously read kernel record.
            if unsafe { libc::prlimit64(0, index as _, value, std::ptr::null_mut()) } != 0 {
                return Err(Errno::PERM);
            }
        }
        if let Some(view) = cmd.view {
            rustix::thread::move_into_link_name_space(view.mounts.as_fd(), Some(Ns::Mount))?;
        }
        Ok(())
    }

    pub(super) fn enter(&self) -> Result<(), Errno> {
        if rustix::process::getuid().as_raw() != self.user.uid
            || rustix::process::geteuid().as_raw() != self.user.uid
            || rustix::process::getegid().as_raw() != self.user.gid
        {
            return Err(Errno::PERM);
        }
        // Check application directories only after the UID drop. A FUSE
        // filesystem controlled by the owner cannot block the supervisor.
        for (name, pinned) in [
            (c"cwd", &self.cwd),
            (c"root", &self.root),
            (c"exe", &self.exe),
        ] {
            same_object(self.proc.as_fd(), name, pinned.as_fd())?;
        }
        self.security.check_membership()?;
        for (kind, fd, changed) in &self.namespaces {
            if *changed {
                rustix::thread::move_into_link_name_space(fd.as_fd(), Some(*kind))?;
            }
        }
        if self
            .namespaces
            .first()
            .is_some_and(|(_, _, changed)| *changed)
        {
            rustix::process::fchdir(&self.root)?;
            rustix::process::chroot(c".")?;
        } else {
            // A changed privileged root cannot be reproduced by its user.
            same_object(rustix::fs::CWD, c"/", self.root.as_fd())?;
        }
        let empty = CapabilitySet::empty();
        rustix::thread::set_capabilities(
            None,
            CapabilitySets {
                effective: empty,
                permitted: empty,
                inheritable: empty,
            },
        )?;
        rustix::process::fchdir(&self.cwd)?;
        // A malicious task can keep a directory outside its chroot. Linux
        // prefixes getcwd with "(unreachable)" in that case.
        let mut path = [0u8; 4096];
        // SAFETY: the buffer is writable for the full supplied size.
        let count = unsafe { libc::syscall(libc::SYS_getcwd, path.as_mut_ptr(), path.len()) };
        if count < 1 || path[0] != b'/' {
            return Err(Errno::PERM);
        }
        self.security.check_credentials()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neither_saved_credentials_nor_capabilities_can_change() {
        let user = Identity {
            uid: 1001,
            gid: 1002,
            groups: vec![42, 19],
        };
        let base = "Uid: 1001 1001 1001 1001\nGid: 1002 1002 1002 1002\nGroups: 19 42\nCapInh: 0\nCapPrm: 0\nCapEff: 0\nCapAmb: 0\n";
        owner(base, &user).unwrap();
        for status in [
            base.replace("1001 1001 1001 1001", "1001 1001 0 1001"),
            base.replace("1002 1002 1002 1002", "1002 1002 1002 1003"),
            base.replace("19 42", "19"),
            base.replace("CapEff: 0", "CapEff: 8"),
            base.replace("CapPrm: 0", "CapPrm: 0000000002000000"),
            base.replace("CapInh: 0", "CapInh: 1"),
            base.replace("CapAmb: 0", "CapAmb: 4"),
            base.replace("CapAmb: 0", "CapAmb:"),
            base.replace("CapAmb: 0", "CapAmb: 0\nCapAmb: 0"),
        ] {
            assert!(owner(&status, &user).is_err(), "{status}");
        }
    }
}
