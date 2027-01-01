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
    replace(path, bytes, true)
}

/// Writes replaceable launch and supervisor metadata without waiting for the disk, unless
/// the run owns hardware whose state outlives the machine's next start.
///
/// Whoever reads it while the machine runs finds all of it or nothing. After the machine has
/// stopped it can be missing or empty, and nothing depends on it then: the controller takes
/// every run of a node that has started again for lost (`Reboot` in `proof/tla/Purr.tla`).
pub(crate) fn note(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    debug_assert!(matches!(name, LAUNCH | RECORD | SHEPHERD));
    replace(&dir.join(name), bytes, owns_hardware(dir))
}

/// A completion is the only record of what actually ran until the controller confirms it.
/// Sync the new inode before rename, then both the entry and its run directory. The shepherd
/// does this before notifying the daemon, outside the daemon's event loop.
pub(crate) fn report(dir: &Path, bytes: &[u8]) -> io::Result<()> {
    write(&dir.join(REPORT), bytes)?;
    sync_report_dirs(dir)
}

fn replace(path: &Path, bytes: &[u8], synced: bool) -> io::Result<()> {
    let partial = path.with_extension("tmp");
    let mut file = create(&partial, 0o600)?;
    file.write_all(bytes)?;
    if synced {
        file.sync_all()?;
    }
    drop(file);
    std::fs::rename(&partial, path)
}

/// True if what a run has done to hardware has to be undone even after a restart of the machine.
/// A marker that cannot be looked for counts as there.
fn owns_hardware(dir: &Path) -> bool {
    [
        crate::equipment::MANAGED,
        crate::gpu_scrub::MARKER,
        crate::tenant::MARKER,
    ]
    .iter()
    .any(|marker| !matches!(dir.join(marker).try_exists(), Ok(false)))
}

/// On takeover the previous writer may have stopped between rename and directory sync.
pub(crate) fn settle(dir: &Path) -> io::Result<()> {
    sync(&dir.join(REPORT))?;
    sync_report_dirs(dir)
}

fn sync_report_dirs(dir: &Path) -> io::Result<()> {
    sync_dir(dir)?;
    dir.parent().map_or(Ok(()), sync_dir)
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
    fn hardware_markers_require_synchronous_launch_notes() {
        let dir = tempfile::tempdir().unwrap();
        let run = dir.path().join("job7.0");
        std::fs::create_dir(&run).unwrap();
        assert!(!owns_hardware(&run));
        note(&run, RECORD, b"owner 1000\n").unwrap();
        note(&run, RECORD, b"owner 1001\n").unwrap();
        assert_eq!(std::fs::read(run.join(RECORD)).unwrap(), b"owner 1001\n");
        assert!(!run.join("record.tmp").exists());
        for marker in [
            crate::equipment::MANAGED,
            crate::gpu_scrub::MARKER,
            crate::tenant::MARKER,
        ] {
            write(&run.join(marker), b"1").unwrap();
            assert!(owns_hardware(&run), "{marker}");
            std::fs::remove_file(run.join(marker)).unwrap();
        }
        // Where it cannot be told, it is waited for.
        assert!(owns_hardware(Path::new("/proc/self/exe/x")));
    }

    #[test]
    fn an_ordinary_report_requires_both_directory_syncs() {
        let root = tempfile::tempdir().unwrap();
        let spool = root.path().join("spool");
        let run = spool.join("job7.0");
        std::fs::create_dir_all(&run).unwrap();
        assert!(!owns_hardware(&run));
        assert!(settle(&run).is_err());
        // Both aliases allow writing the file but fail the corresponding O_NOFOLLOW sync.
        let run_link = root.path().join("alias-run");
        let spool_link = root.path().join("alias-spool");
        std::os::unix::fs::symlink(&run, &run_link).unwrap();
        std::os::unix::fs::symlink(&spool, &spool_link).unwrap();
        for alias in [run_link, spool_link.join("job7.0")] {
            assert!(report(&alias, b"done").is_err());
            assert_eq!(std::fs::read(run.join(REPORT)).unwrap(), b"done");
            assert!(settle(&alias).is_err());
        }
        report(&run, b"durable").unwrap();
        settle(&run).unwrap();
        assert_eq!(std::fs::read(run.join(REPORT)).unwrap(), b"durable");
        assert!(!run.join("report.tmp").exists());
    }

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
