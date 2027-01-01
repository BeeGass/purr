//! The node's files.
//!
//! The spool holds its own identity (`epoch`) and one directory per run, `job<ID>.<attempt>`.
//! A run directory exists before anything of the run is started and is removed only when the
//! controller has confirmed the report, so a run the controller remembers is never lost
//! silently. Users can reach their script through a run directory but cannot list or change it.

use std::fs::File;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use purr_core::ids::{JobId, Run};
use purr_core::time::Time;
use serde::de::DeserializeOwned;

/// What the shepherd was started with.
pub(crate) const LAUNCH: &str = "launch";
/// How the run went; written once it is over.
pub(crate) const REPORT: &str = "report";
/// Where the shepherd listens for the daemon.
pub(crate) const SOCKET: &str = "sock";
/// The batch script.
pub(crate) const SCRIPT: &str = "slurm_script";
/// What the job records about its results, on its first node.
pub(crate) const OUTCOME: &str = "outcome";
/// What the shepherd had to say about itself.
pub(crate) const LOG: &str = "shepherd.log";
/// What a daemon needs to know about the run, in text.
pub(crate) const RECORD: &str = "record";
/// The shepherd's pid and the job's cgroup, in text.
pub(crate) const SHEPHERD: &str = "shepherd";
/// Marker written once the shepherd process has been spawned for this run directory.
pub(crate) const SPAWNED: &str = "spawned";
/// Why the node should get no new jobs, if the run showed that.
pub(crate) const UNFIT: &str = "unfit";

pub(crate) fn run_name(run: Run) -> String {
    format!("job{}.{}", run.job, run.attempt)
}

pub(crate) fn parse_run(name: &str) -> Option<Run> {
    let (job, attempt) = name.strip_prefix("job")?.split_once('.')?;
    Some(Run {
        job: JobId(job.parse().ok()?),
        attempt: attempt.parse().ok()?,
    })
}

/// Creates a directory with exactly these permissions, whatever the umask says.
pub(crate) fn make_dir(path: &Path, mode: u32) -> io::Result<()> {
    std::fs::create_dir_all(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

/// Refuses a spool that somebody else could plant a launch order in.
pub(crate) fn guard(dir: &Path, uid: u32) -> io::Result<()> {
    let meta = std::fs::metadata(dir)?;
    if (meta.uid() != uid && meta.uid() != 0) || meta.mode() & 0o002 != 0 {
        let why = "belongs to another user or can be written to by anyone";
        return Err(io::Error::other(format!("{}: {why}", dir.display())));
    }
    Ok(())
}

/// Creates a file that only its owner can read, without following a symlink.
pub(crate) fn create(path: &Path, mode: u32) -> io::Result<File> {
    File::options()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}

/// Writes a file so that it is either wholly there or not at all.
/// Syncs the temporary file before renaming so the target never appears empty
/// after a crash; callers that require directory-entry durability follow up
/// with [`sync_dir`].
pub(crate) fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let partial = path.with_extension("tmp");
    let mut file = create(&partial, 0o600)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&partial, path)
}

/// Reads a saved value; `None` if it is missing or damaged.
pub(crate) fn load<T: DeserializeOwned>(path: &Path) -> Option<T> {
    postcard::from_bytes(&std::fs::read(path).ok()?).ok()
}

/// Makes a regular file's contents durable without following a final symlink.
fn sync(path: &Path) -> io::Result<()> {
    File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?
        .sync_all()
}

/// Makes a directory's entries durable without following a final symlink.
pub(crate) fn sync_dir(path: &Path) -> io::Result<()> {
    File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(path)?
        .sync_all()
}

/// The file with the identity of the spool.
const EPOCH: &str = "epoch";

/// True if no daemon has used the spool, or it has been cleared since.
pub(crate) fn is_new(spool: &Path) -> bool {
    !spool.join(EPOCH).exists()
}

/// The identity of the spool: 16 random bytes made when it is new. A controller that sees
/// another value knows that the node's records are gone.
pub(crate) fn epoch(spool: &Path) -> io::Result<[u8; 16]> {
    let path = spool.join(EPOCH);
    if let Ok(old) = std::fs::read(&path)
        && let Ok(epoch) = <[u8; 16]>::try_from(old)
    {
        return Ok(epoch);
    }
    let mut epoch = [0; 16];
    let got = rustix::rand::getrandom(&mut epoch, rustix::rand::GetRandomFlags::empty())?;
    if got != epoch.len() {
        return Err(io::Error::other("the kernel gave too few random bytes"));
    }
    create(&path, 0o644)?.write_all(&epoch)?;
    sync(&path)?;
    sync_dir(spool)?;
    Ok(epoch)
}

/// When the machine booted. The kernel derives this from the wall clock, so it can move by a
/// second when the clock is set; what is reported stays the same until the next boot.
pub(crate) fn boot_time(spool: &Path, now: Time) -> Time {
    let path = spool.join("boot");
    let id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_default();
    let id = id.trim();
    let stored = std::fs::read_to_string(&path).ok();
    let stored = stored.as_deref().and_then(|s| s.trim().split_once(' '));
    match stored {
        Some((old, secs)) if old == id && !id.is_empty() => {
            secs.parse().map_or(now, Time::from_secs)
        }
        _ => {
            // Without the file the value is merely less stable.
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort boot timestamp cache write
            let _ = std::fs::write(&path, format!("{id} {}\n", now.secs()));
            now
        }
    }
}

/// A path for a unix socket, which the kernel limits to 107 bytes. A deeper one is reached
/// through its open directory.
#[derive(Debug)]
pub(crate) struct SocketPath {
    pub(crate) path: PathBuf,
    /// Must stay open while the path is used.
    _dir: Option<File>,
}

pub(crate) fn socket_path(path: &Path) -> io::Result<SocketPath> {
    if path.as_os_str().len() <= 100 {
        return Ok(SocketPath {
            path: path.to_owned(),
            _dir: None,
        });
    }
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let dir = File::open(parent)?;
    let through = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
    Ok(SocketPath {
        path: through.join(name),
        _dir: Some(dir),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::{UnixListener, UnixStream};

    #[test]
    fn a_spool_that_anyone_can_write_to_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let uid = rustix::process::geteuid().as_raw();
        guard(dir.path(), uid).unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(guard(dir.path(), uid).is_err());
    }

    #[test]
    fn run_names_parse_back() {
        let run = Run {
            job: JobId(12),
            attempt: 3,
        };
        assert_eq!(parse_run(&run_name(run)), Some(run));
        for bad in ["job12", "12.3", "job.1", "job1.x", "epoch", "job1.2.3"] {
            assert_eq!(parse_run(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_epoch_stays_and_the_boot_time_holds_still() {
        let dir = tempfile::tempdir().unwrap();
        let first = epoch(dir.path()).unwrap();
        assert_eq!(epoch(dir.path()).unwrap(), first);
        let other = tempfile::tempdir().unwrap();
        assert_ne!(epoch(other.path()).unwrap(), first);
        let at = Time::from_secs(1000);
        assert_eq!(boot_time(dir.path(), at), at);
        assert_eq!(boot_time(dir.path(), Time::from_secs(1001)), at);
    }

    #[test]
    fn write_syncs_and_replaces_without_leaving_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("record");
        write(&target, b"first").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"first");
        assert!(!target.with_extension("tmp").exists());
        write(&target, b"second-payload").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"second-payload");
        assert!(!target.with_extension("tmp").exists());
        sync_dir(dir.path()).unwrap();
    }

    #[test]
    fn sync_dir_rejects_symlinks_and_regular_files() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, b"x").unwrap();
        sync_dir(&real).unwrap();
        assert!(sync_dir(&link).is_err());
        assert!(sync_dir(&file).is_err());
    }

    #[test]
    fn sockets_work_in_deeply_nested_directories() {
        let dir = tempfile::tempdir().unwrap();
        let deep = dir.path().join("d".repeat(60)).join("e".repeat(60));
        std::fs::create_dir_all(&deep).unwrap();
        let socket = deep.join("sock");
        assert!(UnixListener::bind(&socket).is_err(), "too long as it is");
        let short = socket_path(&socket).unwrap();
        let listener = UnixListener::bind(&short.path).unwrap();
        assert!(socket.exists(), "created in the right place");
        let again = socket_path(&socket).unwrap();
        UnixStream::connect(&again.path).unwrap();
        listener.accept().unwrap();
    }
}
