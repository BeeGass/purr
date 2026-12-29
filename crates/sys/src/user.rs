//! Users, groups and the identity of socket peers.

use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};

/// An entry of the user database.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct User {
    /// Login name.
    pub name: String,
    /// User id.
    pub uid: u32,
    /// Primary group.
    pub gid: u32,
    /// Home directory.
    pub home: String,
    /// Login shell.
    pub shell: String,
    /// The comment field, whose first part is by custom the full name.
    pub gecos: String,
}

/// Runs a `get..._r` function with a growing buffer until the entry fits.
fn lookup<T, R>(
    call: impl Fn(*mut T, *mut libc::c_char, usize, *mut *mut T) -> libc::c_int,
    read: impl Fn(&T) -> R,
) -> Option<R> {
    let mut size = 1024;
    loop {
        let mut entry = std::mem::MaybeUninit::<T>::uninit();
        let mut buf = vec![0 as libc::c_char; size];
        let mut found = std::ptr::null_mut();
        let rc = call(
            entry.as_mut_ptr(),
            buf.as_mut_ptr(),
            buf.len(),
            &raw mut found,
        );
        if rc == libc::ERANGE && size < 1 << 20 {
            size *= 4;
            continue;
        }
        if rc != 0 || found.is_null() {
            return None;
        }
        // SAFETY: the call succeeded and `found` is set, so `entry` is initialised. Its
        // strings point into `buf`, which outlives this use.
        return Some(read(unsafe { entry.assume_init_ref() }));
    }
}

fn text(p: *const libc::c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    // SAFETY: the C library returns NUL-terminated strings inside the caller's buffer.
    unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
}

fn read_user(pw: &libc::passwd) -> User {
    User {
        name: text(pw.pw_name),
        uid: pw.pw_uid,
        gid: pw.pw_gid,
        home: text(pw.pw_dir),
        shell: text(pw.pw_shell),
        gecos: text(pw.pw_gecos),
    }
}

/// Finds a user by id.
#[must_use]
pub fn by_uid(uid: u32) -> Option<User> {
    lookup(
        // SAFETY: all pointers come from `lookup` and are valid for the given length.
        |entry, buf, len, found| unsafe { libc::getpwuid_r(uid, entry, buf, len, found) },
        read_user,
    )
}

/// Finds a user by name.
#[must_use]
pub fn by_name(name: &str) -> Option<User> {
    let name = CString::new(name).ok()?;
    lookup(
        // SAFETY: as above, and `name` is NUL-terminated.
        |entry, buf, len, found| unsafe { libc::getpwnam_r(name.as_ptr(), entry, buf, len, found) },
        read_user,
    )
}

/// Finds the id of a group.
#[must_use]
pub fn group_id(name: &str) -> Option<u32> {
    let name = CString::new(name).ok()?;
    lookup(
        // SAFETY: as above.
        |entry, buf, len, found| unsafe { libc::getgrnam_r(name.as_ptr(), entry, buf, len, found) },
        |gr: &libc::group| gr.gr_gid,
    )
}

/// Finds the name of a group.
#[must_use]
pub fn group_name(gid: u32) -> Option<String> {
    lookup(
        // SAFETY: as above.
        |entry, buf, len, found| unsafe { libc::getgrgid_r(gid, entry, buf, len, found) },
        |gr: &libc::group| text(gr.gr_name),
    )
}

/// All groups a user belongs to according to the group database.
#[must_use]
pub fn groups_of(user: &User) -> Vec<u32> {
    let Ok(name) = CString::new(user.name.as_str()) else {
        return Vec::new();
    };
    let mut groups: Vec<libc::gid_t> = vec![0; 64];
    loop {
        let room = groups.len();
        let mut count = room as libc::c_int;
        // SAFETY: `name` is NUL-terminated and `groups` has room for `count` entries, which
        // on macOS are signed but no different.
        let rc = unsafe {
            libc::getgrouplist(
                name.as_ptr(),
                user.gid as _,
                groups.as_mut_ptr().cast(),
                &raw mut count,
            )
        };
        let count = usize::try_from(count).unwrap_or(0);
        if rc >= 0 {
            groups.truncate(count);
            return groups;
        }
        // Not enough room. `count` says how much is needed, though not on every system.
        let want = if count > room { count } else { room * 2 };
        if want > 1 << 16 {
            return vec![user.gid];
        }
        groups.resize(want, 0);
    }
}

/// The user and group of the process at the other end of a unix socket, as of the moment it
/// connected.
#[cfg(target_os = "macos")]
pub fn peer_ids(socket: BorrowedFd<'_>) -> io::Result<(u32, u32)> {
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: both pointers are valid for writing.
    let rc = unsafe { libc::getpeereid(socket.as_raw_fd(), &raw mut uid, &raw mut gid) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((uid, gid))
}

/// Supplementary groups of the process at the other end of a unix socket, as of the moment
/// it connected.
#[cfg(target_os = "linux")]
pub fn peer_groups(socket: BorrowedFd<'_>) -> io::Result<Vec<u32>> {
    let mut groups: Vec<libc::gid_t> = vec![0; 64];
    loop {
        let mut len = (groups.len() * size_of::<libc::gid_t>()) as libc::socklen_t;
        // SAFETY: `groups` is valid for `len` bytes and the kernel writes at most that much.
        let rc = unsafe {
            libc::getsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERGROUPS,
                groups.as_mut_ptr().cast(),
                &raw mut len,
            )
        };
        let count = len as usize / size_of::<libc::gid_t>();
        if rc == 0 {
            groups.truncate(count);
            return Ok(groups);
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::ERANGE) || count <= groups.len() {
            return Err(e);
        }
        // The kernel said how much room it needs.
        groups.resize(count, 0);
    }
}

/// Permanently drops supplementary groups, group ids, and user ids to the target
/// owner and enables `PR_SET_NO_NEW_PRIVS`.
///
/// Intended to run inside `CommandExt::pre_exec` (async-signal-safe: allocates nothing).
///
/// # Errors
/// Returns an OS error if `setgroups`, `setresgid`, `setresuid`, or `prctl` fails.
#[cfg(target_os = "linux")]
pub fn drop_to_owner(uid: u32, gid: u32, groups: &[u32]) -> io::Result<()> {
    const {
        assert!(size_of::<u32>() == size_of::<libc::gid_t>());
    }
    let ptr = if groups.is_empty() {
        std::ptr::null()
    } else {
        groups.as_ptr().cast::<libc::gid_t>()
    };
    // SAFETY: `ptr` is null when `groups` is empty, or points to `groups.len()` valid `gid_t` values.
    if unsafe { libc::setgroups(groups.len(), ptr) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `setresgid` takes plain integer gid values and has no pointer preconditions.
    if unsafe { libc::setresgid(gid, gid, gid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `setresuid` takes plain integer uid values and has no pointer preconditions.
    if unsafe { libc::setresuid(uid, uid, uid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `PR_SET_NO_NEW_PRIVS` with `(1, 0, 0, 0)` has no pointer preconditions.
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Non-Linux stub: privilege dropping for owner-executed hooks is only supported on Linux.
///
/// # Errors
/// Always returns [`io::ErrorKind::Unsupported`] on non-Linux platforms.
#[cfg(not(target_os = "linux"))]
pub fn drop_to_owner(_uid: u32, _gid: u32, _groups: &[u32]) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "drop_to_owner is only supported on Linux",
    ))
}

/// Configures `command` to invoke [`drop_to_owner`] in the forked child before `execve`.
///
/// The group vector is moved into the closure before `fork`, so the child performs zero
/// allocations and only async-signal-safe system calls.
#[cfg(target_os = "linux")]
pub fn apply_owner_drop(command: &mut std::process::Command, uid: u32, gid: u32, groups: Vec<u32>) {
    use std::os::unix::process::CommandExt;
    // SAFETY: `drop_to_owner` allocates nothing and invokes only async-signal-safe syscalls.
    unsafe {
        command.pre_exec(move || drop_to_owner(uid, gid, &groups));
    }
}

/// Non-Linux stub for [`apply_owner_drop`]; callers must refuse foreign-uid execution elsewhere.
#[cfg(not(target_os = "linux"))]
pub fn apply_owner_drop(
    command: &mut std::process::Command,
    _uid: u32,
    _gid: u32,
    _groups: Vec<u32>,
) {
    use std::os::unix::process::CommandExt;
    // SAFETY: always returns an immediate `Unsupported` error with no side effects or allocations.
    unsafe {
        command.pre_exec(|| {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "drop_to_owner is only supported on Linux",
            ))
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;

    #[test]
    fn root_is_found_both_ways() {
        let root = by_uid(0).expect("every system has root");
        // The shell may differ: macOS has root twice.
        let again = by_name(&root.name).map(|user| (user.name, user.uid, user.gid));
        assert_eq!(again, Some((root.name, 0, root.gid)));
        assert_eq!(by_name("no-such-user-here"), None);
        assert_eq!(group_id(&group_name(0).unwrap()), Some(0));
    }

    #[test]
    fn the_group_database_knows_every_user_s_primary_group() {
        let root = by_uid(0).unwrap();
        assert!(groups_of(&root).contains(&root.gid));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_own_user_is_seen_through_a_socket() {
        let (a, _b) = UnixStream::pair().unwrap();
        let uid = rustix::process::geteuid().as_raw();
        let gid = rustix::process::getegid().as_raw();
        assert_eq!(peer_ids(a.as_fd()).unwrap(), (uid, gid));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn own_groups_are_seen_through_a_socket() {
        let (a, _b) = UnixStream::pair().unwrap();
        let mut seen = peer_groups(a.as_fd()).unwrap();
        seen.sort_unstable();
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let line = status.lines().find_map(|l| l.strip_prefix("Groups:"));
        let mut own: Vec<u32> = line
            .unwrap()
            .split_whitespace()
            .map(|g| g.parse().unwrap())
            .collect();
        own.sort_unstable();
        assert_eq!(seen, own);
    }
}
