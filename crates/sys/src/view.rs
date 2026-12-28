//! A view of a directory in which everything written is kept in memory, and gone with the
//! view: an overlay over the directory, with its upper layer on a memory filesystem, in a
//! mount namespace of its own. The namespace lasts as long as a descriptor of it, or a
//! process in it, does; nothing else of the machine sees any of it.
//!
//! A short-lived child makes it: without root that takes a user namespace, which only a
//! process with a single thread can make. Like the child of [`crate::spawn`], it only makes
//! system calls.

mod temporary;
mod tenant;
pub use temporary::Temporary;
pub use tenant::make_tenant;

use std::ffi::{CStr, CString, OsString};
use std::io::{self, IoSlice, IoSliceMut};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rustix::fs::{Mode, OFlags, StatVfsMountFlags};
use rustix::io::Errno;
use rustix::mount::{MountFlags, MountPropagationFlags};
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};
use rustix::thread::UnshareFlags;

use crate::spawn::{Identity, fork};

/// How long the making may take: a directory on a filesystem that hangs holds it up.
const PATIENCE: Duration = Duration::from_secs(20);
/// Room for a path, as the kernel limits them.
const PATH_MAX: usize = 4096;

/// A view of a directory.
#[derive(Debug)]
pub struct View {
    pub(crate) tenant: Option<tenant::Tenant>,
    /// The user namespace that owns the mounts, where one had to be made.
    pub(crate) user: Option<OwnedFd>,
    pub(crate) mounts: OwnedFd,
    /// A private temporary filesystem must be in place before opening the
    /// streams. An optional overlay is entered only after opening them.
    pub(crate) private_tmp: bool,
    pub(crate) streams: Option<OwnedFd>,
    /// The directory, with no link or `..` left in its name.
    pub dir: PathBuf,
}

/// What was being done when a view could not be made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Making the namespaces. Without root this takes a user namespace.
    Namespaces,
    /// Mounting the memory filesystem that holds what is written.
    Scratch,
    /// Entering the directory, as its user.
    Directory,
    /// Mounting the overlay over it.
    Overlay,
    /// Setting up the private temporary directories.
    Temporary,
}

const STEPS: [Step; 5] = [
    Step::Namespaces,
    Step::Scratch,
    Step::Directory,
    Step::Overlay,
    Step::Temporary,
];

/// What the child needs that had to be allocated before the fork.
struct Prepared<'a> {
    tenant: Option<tenant::Paths>,
    dir: &'a CStr,
    overlay: bool,
    temporary: Option<temporary::Mounts>,
    /// The directory the memory filesystem is mounted on, and its two layers.
    scratch: CString,
    upper: CString,
    work: CString,
    scratch_options: CString,
    overlay_options: CString,
    /// Set where a user namespace is made: the two maps.
    maps: Option<[CString; 2]>,
    groups: Vec<rustix::process::Gid>,
    owner: Option<&'a Identity>,
}

fn prepare<'a>(
    dir: &'a CStr,
    scratch: &Path,
    bytes: u64,
    owner: Option<&'a Identity>,
) -> io::Result<Prepared<'a>> {
    let text = |bytes: Vec<u8>| CString::new(bytes).map_err(|_| io::Error::other("a NUL byte"));
    let scratch = scratch.as_os_str().as_bytes();
    // They separate the parts of the mount options.
    if scratch.iter().any(|b| b",:\\".contains(b)) {
        return Err(io::Error::other(
            "the spool directory cannot be named in mount options",
        ));
    }
    let layer = |name: &[u8]| [scratch, b"/", name].concat();
    let (upper, work) = (layer(b"upper"), layer(b"work"));
    let (uid, gid) = owner.map_or_else(
        || {
            let uid = rustix::process::geteuid().as_raw();
            (uid, rustix::process::getegid().as_raw())
        },
        |o| (o.uid, o.gid),
    );
    let mut options = format!("mode=0700,uid={uid},gid={gid}");
    if bytes > 0 {
        options = format!("{options},size={bytes}");
    }
    let userxattr: &[u8] = if owner.is_none() { b",userxattr" } else { b"" };
    let overlay = [
        &b"lowerdir=.,upperdir="[..],
        &upper,
        b",workdir=",
        &work,
        userxattr,
    ];
    let map = |id: u32| text(format!("{id} {id} 1\n").into_bytes());
    Ok(Prepared {
        tenant: None,
        dir,
        overlay: true,
        temporary: None,
        scratch: text(scratch.to_vec())?,
        upper: text(upper.clone())?,
        work: text(work.clone())?,
        scratch_options: text(options.into_bytes())?,
        overlay_options: text(overlay.concat())?,
        maps: match owner {
            Some(_) => None,
            None => Some([map(uid)?, map(gid)?]),
        },
        groups: owner.map_or_else(Vec::new, |o| {
            o.groups
                .iter()
                .map(|&g| rustix::process::Gid::from_raw(g))
                .collect()
        }),
        owner,
    })
}

/// Makes a view of `dir`, in which what is written takes at most `bytes` of memory (the
/// kernel's default if zero) on a filesystem mounted on `scratch`, an empty directory. With
/// `owner`, the caller is root and the directory is entered with the owner's rights; without
/// it, a user namespace is made as well, and the view is the caller's own.
///
/// # Errors
/// Returns the failing [`Step`] and OS error if preparing options, creating
/// namespaces, mounting scratch or overlay filesystems, or entering `dir` fails.
pub fn make(
    dir: &CStr,
    scratch: &Path,
    bytes: u64,
    owner: Option<&Identity>,
) -> Result<View, (Step, io::Error)> {
    make_job(Some(dir), scratch, bytes, owner, None)
}

/// Create a shared namespace for a job. When `overlay` is set, writes under
/// that directory go to a private overlay. When `tmp` is set, the job gets
/// private temporary storage even when it opens its standard streams.
///
/// # Errors
/// Returns the failing [`Step`] and OS error if preparing options or temporary
/// storage, creating namespaces, mounting filesystems, or entering the directory fails.
pub fn make_job(
    overlay: Option<&CStr>,
    scratch: &Path,
    bytes: u64,
    owner: Option<&Identity>,
    tmp: Option<Temporary<'_>>,
) -> Result<View, (Step, io::Error)> {
    let mut ready =
        prepare(overlay.unwrap_or(c"/"), scratch, bytes, owner).map_err(|e| (Step::Scratch, e))?;
    ready.overlay = overlay.is_some();
    ready.temporary = tmp
        .as_ref()
        .map(Temporary::prepare)
        .transpose()
        .map_err(|e| (Step::Temporary, e))?;
    build(&ready)
}

fn build(ready: &Prepared<'_>) -> Result<View, (Step, io::Error)> {
    let (ours, theirs) = UnixStream::pair().map_err(|e| (Step::Namespaces, e))?;
    let pid = fork().map_err(|e| (Step::Namespaces, e))?;
    if pid == 0 {
        child(ready, theirs.as_fd());
    }
    drop(theirs);
    let answer = receive(&ours, ready);
    if answer.is_err() {
        // Nothing of its mounts stays once it is gone.
        // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort SIGKILL of view helper during error cleanup before wait
        let _ = crate::process::kill(pid, libc::SIGKILL);
    }
    wait(pid);
    answer
}

/// Collects the child that made a view, or leaves it to whoever collects the others if it
/// cannot end yet.
fn wait(pid: i32) {
    let Some(pid) = rustix::process::Pid::from_raw(pid) else {
        return;
    };
    // It has said everything, or has been killed: it ends now, or is stuck in a filesystem.
    for _ in 0..1000 {
        match rustix::process::waitpid(Some(pid), rustix::process::WaitOptions::NOHANG) {
            Ok(None) => std::thread::sleep(Duration::from_millis(1)),
            _ => return,
        }
    }
}

/// Takes what the child says: the namespaces and the name of the directory, or why not.
fn receive(from: &UnixStream, ready: &Prepared<'_>) -> Result<View, (Step, io::Error)> {
    let lost = |e: io::Error| (Step::Namespaces, e);
    from.set_read_timeout(Some(PATIENCE)).map_err(lost)?;
    let mut data = vec![0_u8; PATH_MAX + 8];
    let mut len = 0;
    let mut fds = Vec::new();
    while len < data.len() {
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(3))];
        let mut control = RecvAncillaryBuffer::new(&mut space);
        let got = match recvmsg(
            from,
            &mut [IoSliceMut::new(&mut data[len..])],
            &mut control,
            RecvFlags::CMSG_CLOEXEC,
        ) {
            Ok(m) => m.bytes,
            Err(Errno::INTR) => continue,
            Err(e) => return Err(lost(e.into())),
        };
        for message in control.drain() {
            if let RecvAncillaryMessage::ScmRights(rights) = message {
                fds.extend(rights);
            }
        }
        if got == 0 {
            break;
        }
        len += got;
    }
    data.truncate(len);
    match data.split_first() {
        Some((&0, path)) => {
            let private_tmp = ready.temporary.is_some();
            let both = private_tmp && ready.overlay;
            let user = ready.maps.is_some();
            let extra = if ready.tenant.is_some() {
                2
            } else {
                usize::from(user) + usize::from(both)
            };
            if fds.len() != 1 + extra {
                return Err(lost(io::Error::other("incomplete set of job namespaces")));
            }
            let mut fds = fds.into_iter();
            let Some(mounts) = fds.next() else {
                return Err(lost(io::Error::other("no namespace came")));
            };
            let tenant = if let Some(paths) = &ready.tenant {
                let (Some(net), Some(ipc)) = (fds.next(), fds.next()) else {
                    return Err(lost(io::Error::other("missing isolation descriptors")));
                };
                Some(paths.opened(net, ipc))
            } else {
                None
            };
            Ok(View {
                tenant,
                mounts,
                private_tmp,
                user: if user { fds.next() } else { None },
                streams: fds.next(),
                dir: PathBuf::from(OsString::from_vec(path.to_vec())),
            })
        }
        Some((&step, code)) => {
            let step = STEPS.into_iter().find(|&s| s as u8 + 1 == step);
            let code = code.try_into().map_or(libc::EIO, i32::from_le_bytes);
            Err((
                step.unwrap_or(Step::Namespaces),
                io::Error::from_raw_os_error(code),
            ))
        }
        None => Err(lost(io::Error::other("the child that makes it is gone"))),
    }
}

// --- the child --------------------------------------------------------------------------
//
// Everything below runs after a fork: no allocation, no locks, no panics.

fn say(to: BorrowedFd<'_>, data: [&[u8]; 2], fds: &[BorrowedFd<'_>]) {
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(3))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    if !fds.is_empty() {
        control.push(SendAncillaryMessage::ScmRights(fds));
    }
    let data = [IoSlice::new(data[0]), IoSlice::new(data[1])];
    // There is nothing to do if the parent is gone.
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=post-fork best-effort status sendmsg; nothing to do if parent closed socket
    let _ = sendmsg(to, &data, &mut control, SendFlags::NOSIGNAL);
}

fn exit(code: i32) -> ! {
    // SAFETY: ends the process without running anything of the parent's.
    unsafe { libc::_exit(code) }
}

fn fail(to: BorrowedFd<'_>, step: Step, error: Errno) -> ! {
    let code = error.raw_os_error().to_le_bytes();
    say(to, [&[step as u8 + 1], &code], &[]);
    exit(1)
}

fn write_file(path: &CStr, content: &[u8]) -> Result<(), Errno> {
    let file = rustix::fs::open(path, OFlags::WRONLY | OFlags::CLOEXEC, Mode::empty())?;
    rustix::io::write(&file, content).map(|_| ())
}

/// New namespaces for the mounts, which pass nothing on to the machine's.
fn namespaces(maps: Option<&[CString; 2]>) -> Result<(), Errno> {
    let mut flags = UnshareFlags::NEWNS;
    if maps.is_some() {
        flags |= UnshareFlags::NEWUSER;
    }
    // SAFETY: the process has one thread, and no descriptor table of another to share.
    unsafe { rustix::thread::unshare_unsafe(flags) }?;
    if let Some([users, groups]) = maps {
        // Required before an unprivileged process may write a map of groups.
        write_file(c"/proc/self/setgroups", b"deny")?;
        write_file(c"/proc/self/uid_map", users.to_bytes())?;
        write_file(c"/proc/self/gid_map", groups.to_bytes())?;
    }
    let slave = MountPropagationFlags::REC | MountPropagationFlags::DOWNSTREAM;
    rustix::mount::mount_change(c"/", slave)
}

/// Takes the file access of the owner, keeping the rest of root's powers: what a filesystem
/// lets the owner reach is what can be reached, even where it does not trust root.
pub(crate) fn act_for(owner: &Identity, groups: &[rustix::process::Gid]) -> Result<(), Errno> {
    rustix::thread::set_thread_groups(groups)?;
    // SAFETY: changes the group this thread accesses files as; nothing else.
    unsafe { libc::setfsgid(owner.gid) };
    // SAFETY: changes the user this thread accesses files as, and drops the capabilities
    // that override file permissions until they are taken up again.
    unsafe { libc::setfsuid(owner.uid) };
    // The calls report nothing; asking with an impossible id changes nothing and answers.
    // SAFETY: a query of our own id.
    let now = unsafe { libc::setfsuid(u32::MAX) };
    if now as u32 != owner.uid {
        return Err(Errno::PERM);
    }
    Ok(())
}

/// Takes up all permitted capabilities again, which the overlay keeps for its work below.
fn all_capabilities() -> Result<(), Errno> {
    let mut sets = rustix::thread::capabilities(None)?;
    sets.effective = sets.permitted;
    rustix::thread::set_capabilities(None, sets)
}

/// Mounts the view; `.` is the directory afterwards, still as it was.
fn overlay(ready: &Prepared<'_>, to: BorrowedFd<'_>) {
    let flags = MountFlags::NOSUID | MountFlags::NODEV;
    let tmpfs = c"tmpfs";
    if let Err(e) = rustix::mount::mount(
        tmpfs,
        ready.scratch.as_c_str(),
        tmpfs,
        flags,
        ready.scratch_options.as_c_str(),
    ) {
        fail(to, Step::Scratch, e);
    }
    if let Some(owner) = ready.owner
        && let Err(e) = act_for(owner, &ready.groups)
    {
        fail(to, Step::Directory, e);
    }
    // Entered as the owner, so that nothing is shown that the owner could not reach.
    if let Err(e) = rustix::process::chdir(ready.dir) {
        fail(to, Step::Directory, e);
    }
    let below = match rustix::fs::stat(c".") {
        Ok(below) => below,
        Err(e) => fail(to, Step::Directory, e),
    };
    // An overlay knows nothing of the flags with which the filesystem below it is mounted, and
    // must not allow what that forbids: other hosts may put anything into a shared one.
    let mut flags = MountFlags::NOSUID | MountFlags::NODEV;
    match rustix::fs::statvfs(c".") {
        Ok(of) if of.f_flag.contains(StatVfsMountFlags::NOEXEC) => flags |= MountFlags::NOEXEC,
        Ok(_) => {}
        Err(e) => fail(to, Step::Directory, e),
    }
    if ready.owner.is_some()
        && let Err(e) = all_capabilities()
    {
        fail(to, Step::Scratch, e);
    }
    let made = [&ready.upper, &ready.work]
        .into_iter()
        .try_for_each(|layer| rustix::fs::mkdir(layer.as_c_str(), Mode::from_raw_mode(0o700)));
    if let Err(e) = made {
        fail(to, Step::Scratch, e);
    }
    // The view's top is the upper layer's: it gets the owner and mode of the directory. Where
    // a user namespace cannot name the owner it keeps the caller's.
    let upper = ready.upper.as_c_str();
    let uid = rustix::process::Uid::from_raw(below.st_uid);
    let gid = rustix::process::Gid::from_raw(below.st_gid);
    // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=post-fork best-effort chown on overlay upperdir; unmapped userns retains caller owner
    let _ = rustix::fs::chown(upper, Some(uid), Some(gid));
    if let Err(e) = rustix::fs::chmod(upper, Mode::from_raw_mode(below.st_mode)) {
        fail(to, Step::Scratch, e);
    }
    if let Err(e) = rustix::mount::mount(
        c"overlay",
        c".",
        c"overlay",
        flags,
        ready.overlay_options.as_c_str(),
    ) {
        fail(to, Step::Overlay, e);
    }
}

fn child(ready: &Prepared<'_>, to: BorrowedFd<'_>) -> ! {
    if let Some(tenant) = &ready.tenant {
        tenant::child(tenant, &ready.scratch_options, to);
    }
    let open =
        |path: &CStr| rustix::fs::open(path, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty());
    if let Err(e) = namespaces(ready.maps.as_ref()) {
        fail(to, Step::Namespaces, e);
    }
    let mut streams = None;
    if let Some(tmp) = &ready.temporary {
        if let Err(e) = tmp.install(&ready.scratch_options, ready.owner) {
            fail(to, Step::Temporary, e);
        }
        if ready.overlay {
            streams = match open(c"/proc/self/ns/mnt") {
                Ok(fd) => Some(fd),
                Err(e) => fail(to, Step::Namespaces, e),
            };
            // SAFETY: the forked helper still has only one thread and its own
            // descriptor table. Only its copy receives the overlay.
            if let Err(e) = unsafe { rustix::thread::unshare_unsafe(UnshareFlags::NEWNS) } {
                fail(to, Step::Namespaces, e);
            }
        }
    }
    if ready.overlay {
        overlay(ready, to);
    } else if let Err(e) = rustix::process::chdir(c"/") {
        fail(to, Step::Directory, e);
    }
    let mounts = match open(c"/proc/self/ns/mnt") {
        Ok(fd) => fd,
        Err(e) => fail(to, Step::Namespaces, e),
    };
    let user = match &ready.maps {
        Some(_) => match open(c"/proc/self/ns/user") {
            Ok(fd) => Some(fd),
            Err(e) => fail(to, Step::Namespaces, e),
        },
        None => None,
    };
    let mut path = [0_u8; PATH_MAX];
    // SAFETY: the buffer is valid for its length.
    let len = unsafe { libc::syscall(libc::SYS_getcwd, path.as_mut_ptr(), path.len()) };
    // The length counts the terminating NUL.
    let name = usize::try_from(len)
        .ok()
        .and_then(|n| path.get(..n.checked_sub(1)?));
    let Some(name) = name else {
        fail(to, Step::Directory, Errno::NAMETOOLONG);
    };
    let main = mounts.as_fd();
    let payload = [&[0][..], name];
    match (&user, &streams) {
        (Some(u), Some(s)) => say(to, payload, &[main, u.as_fd(), s.as_fd()]),
        (Some(u), None) => say(to, payload, &[main, u.as_fd()]),
        (None, Some(s)) => say(to, payload, &[main, s.as_fd()]),
        (None, None) => say(to, payload, &[main]),
    }
    exit(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Where the kernel does not allow user namespaces, the reason says so; where it does, the
    /// view is made and the directory stays as it is.
    #[test]
    fn a_view_is_made_or_the_reason_is_given() {
        let dir = tempfile::tempdir().unwrap();
        let (seen, scratch) = (dir.path().join("seen"), dir.path().join("scratch"));
        std::fs::create_dir(&seen).unwrap();
        std::fs::create_dir(&scratch).unwrap();
        let name = CString::new(seen.as_os_str().as_bytes()).unwrap();
        if rustix::process::geteuid().is_root() {
            println!("skipped: the tests of the node daemon do this as root");
            return;
        }
        match make(&name, &scratch, 1 << 20, None) {
            Ok(view) => {
                assert_eq!(view.dir, std::fs::canonicalize(&seen).unwrap());
                assert!(view.user.is_some());
            }
            Err((step, e)) => {
                assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{step:?}: {e}");
                assert_eq!(step, Step::Namespaces);
            }
        }
        // The mounts are the view's alone.
        assert_eq!(std::fs::read_dir(&scratch).unwrap().count(), 0);
        assert!(
            !std::fs::read_to_string("/proc/self/mountinfo")
                .unwrap()
                .contains(scratch.to_str().unwrap())
        );
    }
}
