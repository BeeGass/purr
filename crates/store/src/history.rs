//! Records of finished attempts, in append-only segments with a small index in memory.
//!
//! For every run of up to [`BLOCK`] records the index keeps which jobs, users and scopes
//! are in it and the range of their times, so a query reads only the blocks that can match.
//! A full segment has its part of the index written beside it; the index of the newest
//! segment is built again from its records at start.
//!
//! With [`History::keep_for`] records are forgotten after a time: queries no longer show
//! them, and a full segment is removed once all of its records have been forgotten and no
//! snapshot needs it to recover. Old segments can also be removed while the controller is
//! stopped.

use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use purr_core::ids::PartIdx;
use purr_core::job::Job;
use purr_core::msg::JobSel;
use purr_core::scope::is_within;
use purr_core::view::{HistoryFilter, Names};

use crate::blobs::locked;
use crate::format::{HEAD, Kind, decode_as, frame, le64};

use index::{Index, hashed};

mod append;
mod index;
#[cfg(test)]
mod tests;

pub(crate) use append::Appender;
pub(crate) use index::Keys;

/// Records in one block of the index.
const BLOCK: u32 = 128;

/// How much of a segment is read at a time.
const READ: usize = 64 << 10;

/// Where the history ends: the number of the newest segment and its length. Zeros before
/// the first record.
pub(crate) type Position = (u64, u64);

/// A segment to read in a query: its number, salt, version and the blocks that may match.
type Reading = (u64, u32, u32, Vec<(u64, u64)>);

/// Milliseconds since the epoch, as records have their times.
fn now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

#[derive(Debug)]
struct Shared {
    dir: PathBuf,
    index: Mutex<Index>,
    caught_up: Condvar,
    /// Last ticket the controller committed.
    committed: AtomicU64,
    /// For how many milliseconds records are kept, or zero for ever.
    keep: AtomicI64,
}

/// Read access to the records of finished jobs. It can be moved to another thread.
#[derive(Clone, Debug)]
pub struct History {
    shared: Arc<Shared>,
}

impl History {
    /// Everything up to this ticket has to be visible to queries from now on.
    pub(crate) fn committed_up_to(&self, ticket: u64) {
        self.shared.committed.store(ticket, Ordering::Release);
    }

    /// Records that ended longer than this ago are forgotten, from now on. `None` keeps
    /// them all.
    pub fn keep_for(&self, keep: Option<Duration>) {
        let millis = keep.map_or(0, |keep| {
            i64::try_from(keep.as_millis()).unwrap_or(i64::MAX).max(1)
        });
        self.shared.keep.store(millis, Ordering::Relaxed);
    }

    /// Records that ended before this are forgotten.
    fn cutoff(&self) -> i64 {
        match self.shared.keep.load(Ordering::Relaxed) {
            0 => i64::MIN,
            keep => now().saturating_sub(keep),
        }
    }

    /// Records that match, by job id and attempt. Unless `filter.duplicates`, only the last
    /// attempt of each job. Everything committed before the call is seen.
    pub fn query(&self, filter: &HistoryFilter, names: &Names) -> io::Result<Vec<Arc<Job>>> {
        let found = self.query_within(filter, names, usize::MAX, true)?;
        Ok(found.unwrap_or_default())
    }

    /// Like [`History::query`], but `None` as soon as the records found take more than
    /// `most` bytes, so that no question makes its caller hold more. The records are read
    /// one at a time. Without `tails` the ends of the outputs are dropped as they are read.
    pub fn query_within(
        &self,
        filter: &HistoryFilter,
        names: &Names,
        most: usize,
        tails: bool,
    ) -> io::Result<Option<Vec<Arc<Job>>>> {
        // Keyed by job and attempt, so a record that was written twice appears once.
        let mut found: BTreeMap<(u32, u32), (usize, Job)> = BTreeMap::new();
        let mut held = 0_usize;
        let complete = self.scan(filter, names, |mut size, mut job| {
            if !tails && let Some(tail) = job.tail.take() {
                size = size.saturating_sub(tail.text.len());
            }
            if let Some((before, _)) = found.insert((job.id.0, job.attempt), (size, job)) {
                held -= before;
            }
            held = held.saturating_add(size);
            held <= most
        })?;
        if !complete {
            return Ok(None);
        }
        let found = found.into_values();
        Ok(Some(found.map(|(_, job)| Arc::new(job)).collect()))
    }

    /// Visits the records that match, once for each attempt and in no particular order, so
    /// that as many as there are can be added up.
    pub fn visit(
        &self,
        filter: &HistoryFilter,
        names: &Names,
        mut each: impl FnMut(Job),
    ) -> io::Result<()> {
        let mut seen = HashSet::new();
        self.scan(filter, names, |_, job| {
            if seen.insert((job.id.0, job.attempt)) {
                each(job);
            }
            true
        })?;
        Ok(())
    }

    /// Reads the records that match, one at a time, with the length each takes, until `each`
    /// says to stop. False if it did.
    fn scan(
        &self,
        filter: &HistoryFilter,
        names: &Names,
        mut each: impl FnMut(usize, Job) -> bool,
    ) -> io::Result<bool> {
        let shared = &*self.shared;
        let target = shared.committed.load(Ordering::Acquire);
        let cutoff = self.cutoff();
        let scope = filter.scope.as_deref().map(hashed);
        // Note down what to read, so that the writer is not held up while it is read.
        let (spans, later) = {
            let index = shared
                .caught_up
                .wait_while(locked(&shared.index), |i| i.written < target)
                .unwrap_or_else(PoisonError::into_inner);
            let spans: Vec<Reading> = index
                .segments
                .iter()
                .map(|s| {
                    let blocks = s.blocks.iter();
                    let blocks = blocks.filter(|b| b.may_hold(filter, scope, cutoff));
                    let blocks = blocks.map(|b| (b.at, b.len)).collect();
                    (s.number, s.salt, s.version, blocks)
                })
                .filter(|(.., blocks): &Reading| !blocks.is_empty())
                .collect();
            (spans, Arc::clone(&index.later))
        };
        let mut data = Vec::new();
        for (number, salt, version, blocks) in spans {
            let path = Kind::History.path(&shared.dir, number);
            let file = match File::open(&path) {
                Ok(file) => file,
                // Forgotten and removed meanwhile.
                Err(e) if e.kind() == io::ErrorKind::NotFound && cutoff > i64::MIN => continue,
                Err(e) => return Err(e),
            };
            let mut file = BufReader::with_capacity(READ, file);
            for (mut at, len) in blocks {
                let end = at + len;
                file.seek(SeekFrom::Start(at))?;
                while at < end {
                    let damaged = || {
                        let what = format!("{} is damaged at offset {at}", path.display());
                        io::Error::new(io::ErrorKind::InvalidData, what)
                    };
                    let room = (end - at).checked_sub(HEAD as u64).ok_or_else(damaged)?;
                    data.resize(HEAD, 0);
                    file.read_exact(&mut data)?;
                    // Not yet checked, so never read or make room for more than the block.
                    let body = usize::try_from(le64(&data))
                        .ok()
                        .filter(|&body| body as u64 <= room)
                        .ok_or_else(damaged)?;
                    data.resize(HEAD + body, 0);
                    file.read_exact(&mut data[HEAD..])?;
                    let job = frame(&data, salt).and_then(|body| decode_as::<Job>(version, body));
                    let job = job.ok_or_else(damaged)?;
                    at += (HEAD + body) as u64;
                    let followed = later.get(&job.id.0).is_some_and(|&last| job.attempt < last);
                    if job.end.is_some_and(|end| end.0 < cutoff)
                        || (!filter.duplicates && followed)
                        || !matches(&job, filter, names)
                    {
                        continue;
                    }
                    if !each(body, job) {
                        return Ok(false);
                    }
                }
            }
        }
        Ok(true)
    }
}

fn matches(job: &Job, f: &HistoryFilter, names: &Names) -> bool {
    let selected = |s: &JobSel| {
        let of_array = job
            .array
            .is_some_and(|a| a.base == s.job && s.includes(Some(a.task)));
        of_array || (job.id == s.job && s.tasks.is_none())
    };
    let wanted = |p: &PartIdx| {
        let name = names.partitions.get(p.idx());
        name.is_some_and(|n| f.partitions.contains(n))
    };
    let in_scope = |scope: &String| {
        let own = job.spec.scope.as_ref();
        own.is_some_and(|own| is_within(own, scope))
    };
    (f.jobs.is_empty() || f.jobs.iter().any(selected))
        && (f.uids.is_empty() || f.uids.contains(&job.spec.cred.uid))
        && (f.names.is_empty() || f.names.contains(&job.spec.name))
        && (f.partitions.is_empty() || job.parts.iter().any(wanted))
        && f.since.is_none_or(|t| job.end.is_none_or(|end| end >= t))
        && f.until.is_none_or(|t| job.submit < t)
        && f.scope.as_ref().is_none_or(in_scope)
}
