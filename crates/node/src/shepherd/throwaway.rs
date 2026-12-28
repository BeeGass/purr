//! `--throwaway`: the tasks of the job on this node see its working directory through a view
//! that keeps what is written there in memory, and drops it with the job.

use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::OsStringExt as _;
use std::path::{Path, PathBuf};

use purr_sys::spawn::Identity;
use purr_sys::view::{self, Step, Temporary, View};

/// Makes the view of `cwd`, in which what is written takes at most `bytes` of memory, with its
/// layers on `scratch`; `owner` if the daemon is root.
pub(super) fn make(
    cwd: Option<&str>,
    scratch: &Path,
    bytes: u64,
    owner: Option<&Identity>,
    tmp: Option<Temporary<'_>>,
) -> io::Result<View> {
    let cannot = |why: String| match cwd {
        Some(dir) => io::Error::other(format!("no throwaway view of {dir}: {why}")),
        None => io::Error::other(format!("cannot provide private temporary storage: {why}")),
    };
    match std::fs::create_dir(scratch) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(cannot(e.to_string())),
        _ => {} // exhaustive-ok: io::Result<()> with AlreadyExists guard
    }
    let name = cwd.map(super::step::c_string).transpose()?;
    let made =
        view::make_job(name.as_deref(), scratch, bytes, owner, tmp).map_err(|(step, e)| {
            let denied = e.kind() == io::ErrorKind::PermissionDenied;
            let why = match step {
                // Only asked for without root. Ubuntu forbids it to most programs.
                Step::Namespaces if owner.is_none() && denied => {
                    "user namespaces are not allowed to this program \
                (kernel.apparmor_restrict_unprivileged_userns); a daemon run by root needs none"
                        .to_owned()
                }
                Step::Namespaces => format!("cannot make the namespaces: {}", super::reason(&e)),
                Step::Scratch => format!("cannot mount the memory for it: {}", super::reason(&e)),
                Step::Directory => format!("cannot enter it: {}", super::reason(&e)),
                Step::Overlay => format!("cannot mount an overlay on it: {}", super::reason(&e)),
                Step::Temporary => format!(
                    "cannot mount private temporary directories: {}",
                    super::reason(&e)
                ),
            };
            cannot(why)
        })?;
    if cwd.is_none() {
        return Ok(made);
    }
    if made.dir == Path::new("/") {
        return Err(cannot("it is the whole machine".to_owned()));
    }
    // An overlay shows only the directory's own filesystem: what is mounted below would be
    // empty in the view.
    let mounts = std::fs::read("/proc/self/mountinfo")?;
    if let Some(point) = mounted_below(&mounts, &made.dir) {
        let point = point.display();
        return Err(cannot(format!("{point} is mounted below it")));
    }
    Ok(made)
}

/// Opt-in, best-effort overwrite, truncate, and unlink of a job-private tmpfs
/// scratch directory before unmount.
///
/// Default teardown stays a fast unmount without calling this helper. This
/// helper does **not** guarantee physical RAM erasure against cold-boot
/// attacks, DMA, rowhammer, swap/zswap, COW snapshots, kernel copies, or
/// hardware caches.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "E10-WAVE2: opt-in pre-unmount tmpfs wipe helper awaiting Wave 2 caller wiring"
    )
)]
pub(super) fn wipe_scratch(dir: &Path) -> io::Result<u64> {
    if !dir.is_absolute() || dir == Path::new("/") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to wipe relative or root directory",
        ));
    }
    Temporary::wipe_dir(dir)
}

/// The first filesystem mounted below `dir`, as `/proc/self/mountinfo` lists them.
fn mounted_below(mountinfo: &[u8], dir: &Path) -> Option<PathBuf> {
    mountinfo
        .split(|&b| b == b'\n')
        .filter_map(|line| line.split(|&b| b == b' ').nth(4))
        .map(|point| PathBuf::from(OsString::from_vec(unescape(point))))
        .find(|point| point != dir && point.starts_with(dir))
}

/// Undoes the octal escapes with which the kernel writes blanks and backslashes.
fn unescape(field: &[u8]) -> Vec<u8> {
    let octal = |digits: &[u8]| u8::from_str_radix(std::str::from_utf8(digits).ok()?, 8).ok();
    // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=field is a kernel mountinfo slice and unescape output is <= field.len() bytes
    let mut out = Vec::with_capacity(field.len());
    let mut rest = field;
    while let Some((&first, tail)) = rest.split_first() {
        if let Some(byte) = tail.get(..3).and_then(octal).filter(|_| first == b'\\') {
            out.push(byte);
            rest = &tail[3..];
        } else {
            out.push(first);
            rest = tail;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wipe_scratch_refuses_relative_and_root_and_clears_contents() {
        assert!(wipe_scratch(Path::new("relative")).is_err());
        assert!(wipe_scratch(Path::new("/")).is_err());

        let base = tempfile::tempdir().unwrap();
        let scratch = base.path().join("scratch");
        let outside = base.path().join("outside");
        std::fs::create_dir_all(scratch.join("nested")).unwrap();
        std::fs::write(&outside, b"keep-me").unwrap();
        std::fs::write(scratch.join("secret"), b"sensitive-bytes").unwrap();
        std::fs::write(scratch.join("nested/more"), vec![0xaa_u8; 4096]).unwrap();
        std::os::unix::fs::symlink(&outside, scratch.join("link")).unwrap();

        let wiped = wipe_scratch(&scratch).unwrap();
        assert!(wiped >= 15 + 4096, "wiped {wiped}");
        assert_eq!(std::fs::read_dir(&scratch).unwrap().count(), 0);
        assert_eq!(std::fs::read(&outside).unwrap(), b"keep-me");
    }

    #[test]
    fn filesystems_below_a_directory_are_found() {
        let list = b"21 1 8:1 / / rw - ext4 /dev/sda1 rw\n\
            22 21 0:5 / /home/alice rw shared:1 - tmpfs tmpfs rw\n\
            23 21 0:6 / /home/alice/bench rw - tmpfs tmpfs rw\n\
            24 21 0:7 / /home/alice/work\\040space/data\\134x rw - nfs s:/d rw\n";
        let below = |dir: &str| mounted_below(list, Path::new(dir));
        assert_eq!(below("/home/alice/benc"), None, "not by its spelling");
        assert_eq!(below("/home/alice/bench"), None, "the directory itself");
        assert_eq!(
            below("/home/alice/work space"),
            Some("/home/alice/work space/data\\x".into())
        );
        assert_eq!(below("/home/alice"), Some("/home/alice/bench".into()));
        assert_eq!(below("/srv"), None);
    }
}
