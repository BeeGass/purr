//! Keeps a job's number from being given to another job after a power cut.
//!
//! With `CommitMode=crash` or `fast` somebody can learn the number of a job before it is on disk. If
//! the machine loses its power then, the job is forgotten, and its number must not come back: a
//! note, a script or a node may still mean the first job by it. So a number is only told early
//! if it is below a floor that is on disk, and after a power cut the numbers go on from there
//! (`NoReuse` in `proof/tla/CommitModes.tla`). The file also says whether jobs could be started
//! before the disk knew, which is what has to be cleared up first then.

use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use purr_core::cluster::CommitMode;
use purr_net::poll::Waker;

/// So many numbers may be lost to a power cut.
const STEP: u32 = 1000;
/// The floor is raised while there are still so many left below it.
const LOW: u32 = 500;
/// After a failure, retry on traffic after this interval. An idle controller stays idle.
const RETRY: Duration = Duration::from_secs(1);

const FILE: &str = "ids";

/// What the last controller left behind: its boot and directory identity, the number it went
/// on from, the floor and its mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Left {
    /// A restart of this store can reuse its first number. Copies and new boots skip the
    /// range previously reserved for early answers.
    pub first: u32,
    /// Jobs may have been started without a trace.
    pub doubt: bool,
}

pub(super) fn left(dir: &Path) -> io::Result<Left> {
    read(&dir.join(FILE), || purr_store::runtime_owner(dir))
}

fn read(path: &Path, owner: impl FnOnce() -> io::Result<String>) -> io::Result<Left> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Left::default()),
        Err(e) => return Err(e),
    };
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid job-number fence in {}", path.display()),
        )
    };
    let mut fields = text.strip_suffix('\n').ok_or_else(invalid)?.split(' ');
    let old = fields.next().ok_or_else(invalid)?;
    let from = fields
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .ok_or_else(invalid)?;
    let floor = fields
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .ok_or_else(invalid)?;
    let mode = fields
        .next()
        .and_then(CommitMode::parse)
        .ok_or_else(invalid)?;
    if fields.next().is_some() || floor < from {
        return Err(invalid());
    }
    // A store without a fence has no early IDs to recover and needs no boot identifier.
    let owner = owner()?;
    if old == owner && !owner.is_empty() {
        return Ok(Left {
            first: from,
            doubt: false,
        });
    }
    Ok(Left {
        first: floor,
        doubt: mode == CommitMode::Fast,
    })
}

/// The numbers that may be told before the disk has them.
///
/// Do not raise it until recovery has settled. Another restart must still see the old fence.
pub(super) struct Floor {
    path: PathBuf,
    /// The start of the machine, and the number this controller went on from.
    head: String,
    mode: CommitMode,
    /// On disk: every number below it may be told.
    below: Arc<AtomicU32>,
    writer: Option<JoinHandle<io::Result<()>>>,
    retry_after: Option<Instant>,
    wake: Waker,
}

impl Floor {
    pub(super) fn new(dir: &Path, first: u32, mode: CommitMode, wake: Waker) -> io::Result<Self> {
        Ok(Self {
            path: dir.join(FILE),
            head: format!("{} {first}", purr_store::runtime_owner(dir)?),
            mode,
            below: Arc::default(),
            writer: None,
            retry_after: None,
            wake,
        })
    }

    /// True if all numbers below `next` may be told. Otherwise the disk is waited for, as it is
    /// for everything in `CommitMode=disk`.
    pub(super) fn covers(&self, next: u32) -> bool {
        next <= self.below.load(Ordering::Acquire)
    }

    /// Raises the floor in the background if `next`, the number of the next job, comes near it.
    pub(super) fn raise(&mut self, next: u32) -> io::Result<()> {
        if self.covers(next.saturating_add(LOW))
            || self
                .writer
                .as_ref()
                .is_some_and(|thread| !thread.is_finished())
            || self.retry_after.is_some_and(|at| Instant::now() < at)
        {
            return Ok(());
        }
        self.retry_after = None;
        let result = self.finish().and_then(|()| self.start(next));
        if result.is_err() {
            self.retry_after = Some(Instant::now() + RETRY);
        }
        result
    }

    fn finish(&mut self) -> io::Result<()> {
        if let Some(thread) = self.writer.take() {
            thread
                .join()
                .map_err(|_| io::Error::other("job-number writer panicked"))??;
        }
        Ok(())
    }

    fn start(&mut self, next: u32) -> io::Result<()> {
        let to = next.saturating_add(STEP);
        let (below, wake) = (Arc::clone(&self.below), self.wake.clone());
        let (path, text) = (self.path.clone(), self.text(to));
        let raise = move || {
            // A failed write leaves the previous bound in force. Only success can
            // unblock an early answer, so failure must not schedule another turn.
            write(&path, &text)?;
            below.store(to, Ordering::Release);
            wake.wake();
            Ok(())
        };
        let thread = std::thread::Builder::new()
            .name("ids".into())
            .stack_size(64 << 10)
            .spawn(raise)?;
        self.writer = Some(thread);
        Ok(())
    }

    fn text(&self, floor: u32) -> String {
        format!("{} {floor} {}\n", self.head, self.mode.name())
    }
}

impl Drop for Floor {
    fn drop(&mut self) {
        if let Err(error) = self.finish() {
            eprintln!("purr: failed to persist job-number fence at shutdown: {error}");
        }
    }
}

/// Notes that a doubt is settled, for a controller in which everything waits for the disk.
pub(super) fn settle(dir: &Path, first: u32) -> io::Result<()> {
    let text = format!(
        "{} {first} {first} {}\n",
        purr_store::runtime_owner(dir)?,
        CommitMode::Disk.name()
    );
    write(&dir.join(FILE), &text)
}

fn write(path: &Path, text: &str) -> io::Result<()> {
    let partial = path.with_extension("tmp");
    let mut file = std::fs::File::options()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&partial)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&partial, path)?;
    path.parent()
        .map_or(Ok(()), |dir| std::fs::File::open(dir)?.sync_all())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(path: &Path, owner: &str) -> io::Result<Left> {
        super::read(path, || Ok(owner.to_owned()))
    }

    const fn left(first: u32, doubt: bool) -> Left {
        Left { first, doubt }
    }

    #[test]
    fn a_missing_fence_needs_no_boot_id_but_an_existing_fence_needs_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let no_boot = || Err(io::Error::other("boot identity unavailable"));
        assert_eq!(super::read(&path, no_boot).unwrap(), Left::default());
        write(&path, "boot 40 1500 fast\n").unwrap();
        assert!(super::read(&path, no_boot).is_err());
        let missing = dir.path().join("missing");
        assert!(Floor::new(&missing, 7, CommitMode::Fast, Waker::new().unwrap()).is_err());
    }

    #[test]
    fn numbers_are_skipped_only_after_the_machine_has_started_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        assert_eq!(
            read(&path, "a").unwrap(),
            left(0, false),
            "never told early"
        );
        for (mode, doubt) in [("disk", false), ("crash", false), ("fast", true)] {
            write(&path, &format!("a 40 1500 {mode}\n")).unwrap();
            let same = "the same start: nothing is forgotten, and 40 was the first after a cut";
            assert_eq!(read(&path, "a").unwrap(), left(40, false), "{same}");
            assert_eq!(read(&path, "b").unwrap(), left(1500, doubt));
            assert_eq!(
                read(&path, "").unwrap(),
                left(1500, doubt),
                "it cannot be told"
            );
        }
        write(&path, " 40 1500 crash\n").unwrap();
        assert_eq!(read(&path, "").unwrap(), left(1500, false));
        for damaged in [
            "",
            "a",
            "a x",
            "a 1 2",
            "a 1 2 x",
            "\0\0\0\0",
            "a 3 1 fast\n",
            "a 1 2 fast unexpected\n",
            "a 1 2 fast",
        ] {
            std::fs::write(&path, damaged).unwrap();
            assert_eq!(
                read(&path, "b").unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(read(&path, "a").is_err());
    }

    #[test]
    fn the_floor_is_on_disk_before_it_counts() {
        let dir = tempfile::tempdir().unwrap();
        let wake = Waker::new().unwrap();
        let mut floor = Floor::new(dir.path(), 7, CommitMode::Fast, wake).unwrap();
        assert!(!floor.covers(1));
        let raise = |floor: &mut Floor, next| {
            floor.raise(next).unwrap();
            floor.finish().unwrap();
        };
        raise(&mut floor, 7);
        assert!(floor.covers(7 + STEP) && !floor.covers(8 + STEP));
        let path = dir.path().join(FILE);
        assert_eq!(read(&path, "another start").unwrap(), left(7 + STEP, true));
        assert_eq!(super::left(dir.path()).unwrap(), left(7, false));
        let copy = tempfile::tempdir().unwrap();
        std::fs::copy(&path, copy.path().join(FILE)).unwrap();
        assert_eq!(super::left(copy.path()).unwrap(), left(7 + STEP, true));
        raise(&mut floor, 400);
        assert!(!floor.covers(8 + STEP), "there is enough room yet");
        raise(&mut floor, 600);
        assert!(floor.covers(600 + STEP));
        settle(dir.path(), 9).unwrap();
        assert_eq!(read(&path, "another start").unwrap(), left(9, false));
    }

    #[test]
    fn a_failed_reservation_neither_wakes_nor_spins_and_the_last_bound_stays_valid() {
        let dir = tempfile::tempdir().unwrap();
        let wake = Waker::new().unwrap();
        let poller = purr_net::poll::Poller::new().unwrap();
        poller.add(&wake, 1, false).unwrap();
        let mut floor = Floor::new(dir.path(), 7, CommitMode::Crash, wake.clone()).unwrap();
        floor.raise(7).unwrap();
        floor.finish().unwrap();
        wake.clear();
        let blocked = dir.path().join("ids.tmp");
        std::fs::create_dir(&blocked).unwrap();
        floor.raise(700).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !floor.writer.as_ref().unwrap().is_finished() {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert!(floor.raise(700).is_err());
        let mut events = Vec::new();
        poller.wait(Some(Duration::ZERO), &mut events).unwrap();
        assert_eq!(events, []);
        assert!(floor.covers(7 + STEP) && !floor.covers(8 + STEP));
        assert!(floor.retry_after.is_some());
        std::fs::remove_dir(blocked).unwrap();
        for _ in 0..100 {
            floor.raise(700).unwrap();
            assert!(floor.writer.is_none());
        }
        // Advance the retry deadline without sleeping in the test.
        floor.retry_after = Some(Instant::now());
        floor.raise(700).unwrap();
        drop(floor);
        assert_eq!(
            read(&dir.path().join(FILE), "next boot").unwrap(),
            left(700 + STEP, false)
        );
        poller.wait(Some(Duration::ZERO), &mut events).unwrap();
        assert_eq!(events.len(), 1);
    }
}
