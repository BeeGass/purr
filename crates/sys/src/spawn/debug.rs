//! An exact debugger borrows only a supervised rank's live runtime.
//! No path, process or namespace descriptor comes from a client. A root
//! shepherd can enter only its own job mount. Application namespaces are
//! entered after dropping all host IDs to the job owner.
mod guard;

use std::collections::BTreeSet;
use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{AtFlags, Mode, OFlags, StatxFlags, openat, statx};
use rustix::io::Errno;
use rustix::process::{Pid, PidfdFlags, pidfd_open};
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

fn userns_owner_uid(inside: BorrowedFd<'_>) -> io::Result<u32> {
    let mut uid = u32::MAX;
    // SAFETY: NS_GET_OWNER_UID writes one uid_t into this live u32.
    if unsafe { libc::ioctl(inside.as_raw_fd(), 0xb704 as _, &raw mut uid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(uid)
}

fn check_user_mapping(
    owner_uid: u32,
    parent_matches: bool,
    uid_map: &str,
    gid_map: &str,
    who: &Identity,
    mapped_user: u32,
    mapped_group: u32,
) -> io::Result<()> {
    if matches!(who.uid, 0 | u32::MAX)
        || matches!(who.gid, 0 | u32::MAX)
        || owner_uid != who.uid
        || !parent_matches
        || numbers(uid_map)? != [mapped_user, who.uid, 1]
        || numbers(gid_map)? != [mapped_group, who.gid, 1]
    {
        return Err(deny(
            "requires a direct owner-created user namespace with one non-root UID and GID mapping",
        ));
    }
    Ok(())
}

fn check_user(
    dir: BorrowedFd<'_>,
    inside: BorrowedFd<'_>,
    outside: BorrowedFd<'_>,
    who: &Identity,
) -> io::Result<()> {
    let owner_uid = userns_owner_uid(inside)?;
    let parent_matches = same(related(inside, true)?.as_fd(), outside)?;
    let uid_map = read(dir, c"uid_map")?;
    let gid_map = read(dir, c"gid_map")?;
    check_user_mapping(
        owner_uid,
        parent_matches,
        &uid_map,
        &gid_map,
        who,
        who.uid,
        who.gid,
    )
}

fn check_oci_user(
    dir: BorrowedFd<'_>,
    inside: BorrowedFd<'_>,
    outside: BorrowedFd<'_>,
    who: &Identity,
) -> io::Result<()> {
    let owner_uid = userns_owner_uid(inside)?;
    let parent_matches = same(related(inside, true)?.as_fd(), outside)?;
    let uid_map = read(dir, c"uid_map")?;
    let gid_map = read(dir, c"gid_map")?;
    check_user_mapping(owner_uid, parent_matches, &uid_map, &gid_map, who, 0, 0)
}

fn check_oci_creds(status: &str, user: &Identity) -> io::Result<()> {
    if user.groups.contains(&0) {
        return Err(deny("root supplementary group is forbidden for OCI"));
    }
    owner(status, user)?;
    if field(status, "NoNewPrivs:")? != "1" {
        return Err(deny("OCI task must enforce NoNewPrivs=1"));
    }
    for key in ["Seccomp:", "Seccomp_filters:", "CapBnd:"] {
        if field(status, key)?.is_empty() {
            return Err(deny("missing OCI security policy field"));
        }
    }
    Ok(())
}

fn check_oci_runc_ns_policy(kind: Ns, changed: bool) -> io::Result<()> {
    if changed {
        return Err(deny(&format!(
            "OCI runtime wrapper changed {kind:?} namespace"
        )));
    }
    Ok(())
}

fn check_oci_ns_policy(kind: Ns, changed: bool, userns_matches: bool) -> io::Result<()> {
    match kind {
        Ns::User => {
            if !changed {
                return Err(deny("OCI container init must run in a user namespace"));
            }
        }
        Ns::Time => {
            if changed {
                return Err(deny("changed time namespace is unsupported for OCI"));
            }
        }
        Ns::Mount
        | Ns::ProcessID
        | Ns::InterProcessCommunication
        | Ns::HostNameAndNISDomainName
        | Ns::Network => {
            if !changed {
                return Err(deny(&format!(
                    "OCI container init must isolate {kind:?} namespace"
                )));
            }
            if !userns_matches {
                return Err(deny("namespace belongs to a different user namespace"));
            }
        }
        Ns::ControlGroup => {
            if changed && !userns_matches {
                return Err(deny("namespace belongs to a different user namespace"));
            }
        }
    }
    Ok(())
}

fn parse_unique_child(lists: &[String]) -> io::Result<u32> {
    let mut found = BTreeSet::new();
    for text in lists {
        for token in text.split_ascii_whitespace() {
            let pid: u32 = token
                .parse()
                .map_err(|_| deny("invalid runtime child PID"))?;
            if pid <= 1 || pid > i32::MAX as u32 {
                return Err(deny("invalid runtime child PID"));
            }
            found.insert(pid);
        }
    }
    let mut iter = found.into_iter();
    let Some(pid) = iter.next() else {
        return Err(deny("no rootless OCI container init child found"));
    };
    if iter.next().is_some() {
        return Err(deny("ambiguous rootless OCI container init candidates"));
    }
    Ok(pid)
}

fn check_oci_descendant(
    cand_pid: u32,
    runc_pid: u32,
    cand_status: &str,
    runc_status: &str,
) -> io::Result<()> {
    if cand_pid <= 1
        || cand_pid > i32::MAX as u32
        || field(cand_status, "Tgid:")?.parse::<u32>() != Ok(cand_pid)
        || field(cand_status, "PPid:")?.parse::<u32>() != Ok(runc_pid)
    {
        return Err(deny(
            "container init is not a direct leader child of the pinned runtime",
        ));
    }
    if field(cand_status, "State:")?.starts_with(['Z', 'X']) {
        return Err(deny("container init is not alive"));
    }
    let runc_ns = numbers(field(runc_status, "NSpid:")?)?;
    let cand_ns = numbers(field(cand_status, "NSpid:")?)?;
    if runc_ns.is_empty()
        || cand_ns.len() != runc_ns.len() + 1
        || cand_ns.first() != Some(&cand_pid)
        || cand_ns.last() != Some(&1)
    {
        return Err(deny(
            "container init is not PID 1 in a direct child PID namespace",
        ));
    }
    if field(cand_status, "NoNewPrivs:")? != "1" {
        return Err(deny("container init must enforce NoNewPrivs=1"));
    }
    Ok(())
}

fn pidfd_live(fd: BorrowedFd<'_>) -> bool {
    let mut fds = [PollFd::from_borrowed_fd(fd, PollFlags::IN)];
    matches!(poll(&mut fds, Some(&Timespec::default())), Ok(0))
}

fn check_pidfd_pid(fd: BorrowedFd<'_>, pid: u32) -> io::Result<()> {
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.as_raw_fd()))?;
    if field(&info, "Pid:")?.parse::<u32>() != Ok(pid) {
        return Err(deny("stale process pidfd"));
    }
    Ok(())
}

fn read_runtime_children(
    runc_pid: u32,
    runc_target: BorrowedFd<'_>,
    runc_proc: BorrowedFd<'_>,
) -> io::Result<u32> {
    if !pidfd_live(runc_target) {
        return Err(deny("OCI runtime exited during inspection"));
    }
    let entries = std::fs::read_dir(format!("/proc/{runc_pid}/task"))?;
    let mut lists = Vec::new();
    for entry in entries {
        if lists.len() >= 4096 {
            return Err(deny("too many runtime threads"));
        }
        let entry = entry?;
        let name = entry.file_name();
        let Some(tid) = name.to_str() else {
            return Err(deny("invalid runtime thread directory"));
        };
        if tid.is_empty() || !tid.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let rel = CString::new(format!("task/{tid}/children"))
            .map_err(|_| deny("invalid runtime thread path"))?;
        match read(runc_proc, &rel) {
            Ok(text) => lists.push(text),
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) && pidfd_live(runc_target) => {}
            Err(e) => return Err(e),
        }
    }
    if !pidfd_live(runc_target) {
        return Err(deny("OCI runtime exited during inspection"));
    }
    parse_unique_child(&lists)
}

fn discover_oci_init(
    runc_pid: u32,
    runc_target: BorrowedFd<'_>,
    runc_proc: BorrowedFd<'_>,
) -> io::Result<(u32, OwnedFd, OwnedFd)> {
    let init_pid = read_runtime_children(runc_pid, runc_target, runc_proc)?;
    let id = Pid::from_raw(init_pid as i32).ok_or_else(|| deny("invalid container init PID"))?;
    let init_pidfd = pidfd_open(id, PidfdFlags::empty())?;
    let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let init_proc = rustix::fs::open(format!("/proc/{init_pid}"), flags, Mode::empty())?;
    check_pidfd_pid(init_pidfd.as_fd(), init_pid)?;
    if !pidfd_live(init_pidfd.as_fd()) || !pidfd_live(runc_target) {
        return Err(deny(
            "OCI runtime or container init exited during discovery",
        ));
    }
    // Re-read after pinning init_pidfd so a transient sibling or replaced child fails closed.
    let rechecked = read_runtime_children(runc_pid, runc_target, runc_proc)?;
    if rechecked != init_pid || !pidfd_live(init_pidfd.as_fd()) || !pidfd_live(runc_target) {
        return Err(deny("OCI container init changed during discovery"));
    }
    Ok((init_pid, init_pidfd, init_proc))
}

fn record_status_field(out: &mut Vec<u8>, status: &str, key: &str) -> io::Result<()> {
    let value = field(status, key)?;
    let len = u32::try_from(value.len()).map_err(|_| deny("oversized process metadata"))?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(value.as_bytes());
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
            "NoNewPrivs:",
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

fn oci_runc_namespaces(
    proc: BorrowedFd<'_>,
    me: BorrowedFd<'_>,
    view: Option<&View>,
) -> io::Result<Vec<(Ns, OwnedFd)>> {
    let mut out = Vec::new();
    for (name, kind) in NS {
        let fd = ns(proc, name)?;
        let own = ns(me, name)?;
        let expected = view
            .filter(|_| kind == Ns::Mount)
            .map_or(&own, |v| &v.mounts);
        let changed = !same(fd.as_fd(), expected.as_fd())?;
        check_oci_runc_ns_policy(kind, changed)?;
        out.push((kind, fd));
    }
    Ok(out)
}

fn oci_init_namespaces(
    proc: BorrowedFd<'_>,
    me: BorrowedFd<'_>,
    view: Option<&View>,
    user: &Identity,
) -> io::Result<Vec<(Ns, OwnedFd, bool)>> {
    let mut out: Vec<(Ns, OwnedFd, bool)> = Vec::new();
    for (name, kind) in NS {
        let fd = ns(proc, name)?;
        let own = ns(me, name)?;
        let expected = view
            .filter(|_| kind == Ns::Mount)
            .map_or(&own, |v| &v.mounts);
        let changed = !same(fd.as_fd(), expected.as_fd())?;
        let userns_matches = if kind == Ns::User {
            check_oci_ns_policy(kind, changed, false)?;
            check_oci_user(proc, fd.as_fd(), own.as_fd(), user)?;
            true
        } else if changed && kind != Ns::Time {
            let Some((Ns::User, parent, true)) = out.first() else {
                return Err(deny("foreign privileged namespace"));
            };
            same(related(fd.as_fd(), false)?.as_fd(), parent.as_fd())?
        } else {
            false
        };
        if kind != Ns::User {
            check_oci_ns_policy(kind, changed, userns_matches)?;
        }
        out.push((kind, fd, changed));
    }
    Ok(out)
}

struct OciParent {
    pidfd: OwnedFd,
    proc: OwnedFd,
    root: OwnedFd,
    cwd: OwnedFd,
    exe: OwnedFd,
    namespaces: Vec<(Ns, OwnedFd)>,
    security: Security,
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
    oci_parent: Option<OciParent>,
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
            oci_parent: None,
        };
        if !runtime.live() {
            return Err(deny("rank exited during inspection"));
        }
        Ok(runtime)
    }

    /// Capture a live rootless OCI container init discovered exclusively from
    /// the pinned runtime wrapper's `/proc/<runc_pid>/task/*/children`. Never
    /// reads `state.json`, invokes `runc state`, or executes `runc exec`.
    ///
    /// # Errors
    /// Returns an error if the caller is not root, the runtime or container init
    /// is missing, ambiguous, outside `group`, fails rootless user/namespace/credential
    /// verification, or any `/proc` or syscall inspection fails.
    #[expect(
        clippy::too_many_lines,
        reason = "linear pinned-fd capture sequence assembling SHA-256 observation without splitting fd lifetimes"
    )]
    pub fn capture_oci(
        runc_pid: u32,
        runc_target: BorrowedFd<'_>,
        user: Identity,
        view: Option<&View>,
        group: BorrowedFd<'_>,
    ) -> io::Result<Self> {
        if !rustix::process::geteuid().is_root()
            || runc_pid <= 1
            || runc_pid > i32::MAX as u32
            || view.is_some_and(|v| v.user.is_some() || v.tenant.is_some())
        {
            return Err(deny("requires a managed system job"));
        }
        check_pidfd_pid(runc_target, runc_pid)?;
        let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let runc_proc = rustix::fs::open(format!("/proc/{runc_pid}"), flags, Mode::empty())?;
        let me = rustix::fs::open(c"/proc/self", flags, Mode::empty())?;
        if !pidfd_live(runc_target) {
            return Err(deny("OCI runtime exited during inspection"));
        }
        let runc_status = read(runc_proc.as_fd(), c"status")?;
        check_oci_creds(&runc_status, &user)?;
        let ours = read(me.as_fd(), c"status")?;
        for key in ["Seccomp:", "Seccomp_filters:", "CapBnd:"] {
            if field(&runc_status, key)? != field(&ours, key)? {
                return Err(deny("OCI runtime has a different security policy"));
            }
        }
        let runc_root = openat(&runc_proc, c"root", flags, Mode::empty())?;
        let runc_cwd = openat(&runc_proc, c"cwd", flags, Mode::empty())?;
        let runc_exe = openat(
            &runc_proc,
            c"exe",
            OFlags::PATH | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let runc_namespaces = oci_runc_namespaces(runc_proc.as_fd(), me.as_fd(), view)?;

        let (init_pid, init_pidfd, init_proc) =
            discover_oci_init(runc_pid, runc_target, runc_proc.as_fd())?;
        let init_status = read(init_proc.as_fd(), c"status")?;
        check_oci_descendant(init_pid, runc_pid, &init_status, &runc_status)?;
        check_oci_creds(&init_status, &user)?;
        let procs = read(group, c"cgroup.procs")?;
        if !procs.lines().any(|n| n.parse() == Ok(runc_pid))
            || !procs.lines().any(|n| n.parse() == Ok(init_pid))
        {
            return Err(deny(
                "OCI runtime or container init is outside its step cgroup",
            ));
        }
        let root = openat(&init_proc, c"root", flags, Mode::empty())?;
        let cwd = openat(&init_proc, c"cwd", flags, Mode::empty())?;
        let exe = openat(
            &init_proc,
            c"exe",
            OFlags::PATH | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let namespaces = oci_init_namespaces(init_proc.as_fd(), me.as_fd(), view, &user)?;

        let mut observation = Vec::from(b"purr-oci-debug-v1\0".as_slice());
        observation.extend_from_slice(&runc_pid.to_le_bytes());
        observation.extend_from_slice(&init_pid.to_le_bytes());
        let mut remember = |fd: BorrowedFd<'_>| -> io::Result<()> {
            for part in object(fd)? {
                observation.extend_from_slice(&part.to_le_bytes());
            }
            Ok(())
        };
        for fd in [
            group,
            runc_proc.as_fd(),
            runc_root.as_fd(),
            runc_cwd.as_fd(),
            runc_exe.as_fd(),
        ] {
            remember(fd)?;
        }
        for (_, fd) in &runc_namespaces {
            remember(fd.as_fd())?;
        }
        for fd in [init_proc.as_fd(), root.as_fd(), cwd.as_fd(), exe.as_fd()] {
            remember(fd)?;
        }
        for (_, fd, _) in &namespaces {
            remember(fd.as_fd())?;
        }
        for status in [&runc_status, &init_status] {
            for key in ["Seccomp:", "Seccomp_filters:", "CapBnd:", "NoNewPrivs:"] {
                record_status_field(&mut observation, status, key)?;
            }
        }
        let mut limits = Vec::new();
        for i in 0..16 {
            let bound = limit(init_pid as i32, i)?;
            if bound.rlim_max > limit(0, i)?.rlim_max {
                return Err(deny("container init hard limit exceeds supervisor policy"));
            }
            observation.extend_from_slice(&bound.rlim_cur.to_le_bytes());
            observation.extend_from_slice(&bound.rlim_max.to_le_bytes());
            limits.push(bound);
        }
        let runc_mask = affinity(runc_pid as i32)?;
        for word in &runc_mask {
            observation.extend_from_slice(&word.to_le_bytes());
        }
        let mask = affinity(init_pid as i32)?;
        for word in &mask {
            observation.extend_from_slice(&word.to_le_bytes());
        }
        // SAFETY: the Linux syscall returns 20 minus nice, or -1 on error.
        let priority =
            unsafe { libc::syscall(libc::SYS_getpriority, libc::PRIO_PROCESS, init_pid) };
        if !(1..=40).contains(&priority) {
            return Err(deny("cannot read container init priority"));
        }
        let nice = 20 - priority as i32;
        observation.extend_from_slice(&nice.to_le_bytes());
        let umask = u32::from_str_radix(field(&init_status, "Umask:")?, 8)
            .map_err(|_| deny("missing container init umask"))?;
        observation.extend_from_slice(&umask.to_le_bytes());

        let runc_security = Security::new(runc_proc.as_fd(), runc_status)?;
        let security = Security::new(init_proc.as_fd(), init_status)?;
        let oci_parent = OciParent {
            pidfd: runc_target.try_clone_to_owned()?,
            proc: runc_proc,
            root: runc_root,
            cwd: runc_cwd,
            exe: runc_exe,
            namespaces: runc_namespaces,
            security: runc_security,
        };
        let runtime = Self {
            pid: init_pid as i32,
            target: init_pidfd,
            proc: init_proc,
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
            security,
            oci_parent: Some(oci_parent),
        };
        if !runtime.live() {
            return Err(deny(
                "OCI runtime or container init exited during inspection",
            ));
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
        pidfd_live(self.target.as_fd())
            && self
                .oci_parent
                .as_ref()
                .is_none_or(|p| pidfd_live(p.pidfd.as_fd()))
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
        if let Some(parent) = &self.oci_parent {
            for ((_, fd), (name, _)) in parent.namespaces.iter().zip(NS) {
                let current = rustix::fs::statat(&parent.proc, name, rustix::fs::AtFlags::empty())?;
                let seen = rustix::fs::fstat(fd)?;
                if (seen.st_dev, seen.st_ino) != (current.st_dev, current.st_ino) {
                    return Err(Errno::STALE);
                }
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
        if let Some(parent) = &self.oci_parent {
            for (name, pinned) in [
                (c"cwd", &parent.cwd),
                (c"root", &parent.root),
                (c"exe", &parent.exe),
            ] {
                same_object(parent.proc.as_fd(), name, pinned.as_fd())?;
            }
            parent.security.check_membership()?;
        }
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
        self.security.check_credentials()?;
        if let Some(parent) = &self.oci_parent {
            parent.security.check_credentials()?;
        }
        Ok(())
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

    #[test]
    fn rootless_oci_user_namespace_rejects_wrong_owner_parent_and_maps() {
        let user = Identity {
            uid: 1001,
            gid: 1002,
            groups: vec![1002],
        };
        check_user_mapping(1001, true, "0 1001 1\n", "0 1002 1\n", &user, 0, 0).unwrap();
        for (owner_uid, parent_ok, uid_map, gid_map) in [
            (1000, true, "0 1001 1\n", "0 1002 1\n"),
            (0, true, "0 1001 1\n", "0 1002 1\n"),
            (u32::MAX, true, "0 1001 1\n", "0 1002 1\n"),
            (1001, false, "0 1001 1\n", "0 1002 1\n"),
            (1001, true, "1001 1001 1\n", "0 1002 1\n"),
            (1001, true, "0 1000 1\n", "0 1002 1\n"),
            (1001, true, "0 1001 2\n", "0 1002 1\n"),
            (1001, true, "0 1001 1\n1 1002 1\n", "0 1002 1\n"),
            (1001, true, "", "0 1002 1\n"),
            (1001, true, "0 1001 1\n", "1002 1002 1\n"),
            (1001, true, "0 1001 1\n", "0 0 1\n"),
            (1001, true, "0 1001 1\n", "0 1002 2\n"),
        ] {
            assert!(
                check_user_mapping(owner_uid, parent_ok, uid_map, gid_map, &user, 0, 0).is_err(),
                "{owner_uid} {parent_ok} {uid_map:?} {gid_map:?}"
            );
        }
        let root = Identity {
            uid: 0,
            gid: 1002,
            groups: vec![1002],
        };
        assert!(check_user_mapping(0, true, "0 0 1\n", "0 1002 1\n", &root, 0, 0).is_err());
    }

    #[test]
    fn rootless_oci_namespace_policy_rejects_time_change_and_unowned_namespaces() {
        assert!(check_oci_ns_policy(Ns::User, true, false).is_ok());
        assert!(check_oci_ns_policy(Ns::User, false, false).is_err());
        assert!(check_oci_ns_policy(Ns::Time, false, false).is_ok());
        assert!(check_oci_ns_policy(Ns::Time, true, true).is_err());
        for kind in [
            Ns::Mount,
            Ns::ProcessID,
            Ns::InterProcessCommunication,
            Ns::HostNameAndNISDomainName,
            Ns::Network,
        ] {
            assert!(check_oci_ns_policy(kind, false, false).is_err(), "{kind:?}");
            assert!(check_oci_ns_policy(kind, true, false).is_err(), "{kind:?}");
            assert!(check_oci_ns_policy(kind, true, true).is_ok(), "{kind:?}");
            assert!(check_oci_runc_ns_policy(kind, true).is_err(), "{kind:?}");
            assert!(check_oci_runc_ns_policy(kind, false).is_ok(), "{kind:?}");
        }
        assert!(check_oci_ns_policy(Ns::ControlGroup, false, false).is_ok());
        assert!(check_oci_ns_policy(Ns::ControlGroup, true, false).is_err());
        assert!(check_oci_ns_policy(Ns::ControlGroup, true, true).is_ok());
    }

    #[test]
    fn rootless_oci_child_discovery_requires_one_live_descendant() {
        assert_eq!(
            parse_unique_child(&[String::new(), "42 \n".into(), String::new()]).unwrap(),
            42
        );
        assert_eq!(
            parse_unique_child(&["42 ".into(), "42 ".into()]).unwrap(),
            42
        );
        for lists in [
            vec![],
            vec![String::new(), " \n".into()],
            vec!["42 43 \n".into()],
            vec!["42 ".into(), "43 ".into()],
            vec!["1 ".into()],
            vec!["0 ".into()],
            vec!["abc ".into()],
            vec!["9999999999999 ".into()],
        ] {
            assert!(parse_unique_child(&lists).is_err(), "{lists:?}");
        }
        let runc = "NSpid: 10\n";
        let valid = "State: S (sleeping)\nTgid: 42\nPPid: 10\nNSpid: 42 1\nNoNewPrivs: 1\n";
        check_oci_descendant(42, 10, valid, runc).unwrap();
        for bad in [
            valid.replace("PPid: 10", "PPid: 1"),
            valid.replace("PPid: 10", "PPid: 99"),
            valid.replace("Tgid: 42", "Tgid: 41"),
            valid.replace("State: S", "State: Z"),
            valid.replace("State: S", "State: X"),
            valid.replace("NSpid: 42 1", "NSpid: 42"),
            valid.replace("NSpid: 42 1", "NSpid: 42 2"),
            valid.replace("NSpid: 42 1", "NSpid: 42 10 1"),
            valid.replace("NSpid: 42 1", "NSpid: 99 1"),
            valid.replace("NoNewPrivs: 1", "NoNewPrivs: 0"),
        ] {
            assert!(check_oci_descendant(42, 10, &bad, runc).is_err(), "{bad}");
        }
    }

    #[test]
    fn rootless_oci_creds_reject_root_group_and_missing_no_new_privs() {
        let user = Identity {
            uid: 1001,
            gid: 1002,
            groups: vec![1002],
        };
        let status = "Uid: 1001 1001 1001 1001\nGid: 1002 1002 1002 1002\nGroups: 1002\nCapInh: 0\nCapPrm: 0\nCapEff: 0\nCapAmb: 0\nCapBnd: 0000000000000000\nSeccomp: 2\nSeccomp_filters: 1\nNoNewPrivs: 1\n";
        check_oci_creds(status, &user).unwrap();
        assert!(check_oci_creds(&status.replace("NoNewPrivs: 1", "NoNewPrivs: 0"), &user).is_err());
        assert!(check_oci_creds(&status.replace("Seccomp: 2\n", ""), &user).is_err());
        assert!(check_oci_creds(&status.replace("Seccomp_filters: 1\n", ""), &user).is_err());
        assert!(check_oci_creds(&status.replace("CapBnd: 0000000000000000\n", ""), &user).is_err());
        let with_root_group = Identity {
            uid: 1001,
            gid: 1002,
            groups: vec![0, 1002],
        };
        assert!(check_oci_creds(status, &with_root_group).is_err());
    }
}
