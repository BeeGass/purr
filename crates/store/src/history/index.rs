//! The index of the records: blocks and segments in memory, and the files beside full ones.

use std::collections::HashMap;
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;

use purr_core::job::Job;
use purr_core::scope::{DEEPEST, outwards};
use purr_core::view::HistoryFilter;
use serde::{Deserialize, Serialize};

use crate::StoreError;
use crate::format::{
    Frames, HEAD, HEADER, Kind, Next, VERSION, create, decode, decode_as, encode, header, seal,
};

use super::BLOCK;

/// What the index needs to know about a record.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Keys {
    pub(super) id: u32,
    /// Id of the array, or the job's own.
    base: u32,
    pub(super) attempt: u32,
    uid: u32,
    submit: i64,
    end: i64,
    /// Its scope and those around it, hashed. Zeros where there is none.
    scopes: [u64; DEEPEST],
}

impl Keys {
    pub(crate) fn of(job: &Job) -> Self {
        let mut scopes = [0; DEEPEST];
        if let Some(path) = &job.spec.scope {
            for (slot, outer) in scopes.iter_mut().zip(outwards(path)) {
                *slot = hashed(outer);
            }
        }
        Self {
            id: job.id.0,
            base: job.array.map_or(job.id, |a| a.base).0,
            attempt: job.attempt,
            uid: job.spec.cred.uid,
            submit: job.submit.0,
            end: job.end.map_or(i64::MAX, |t| t.0),
            scopes,
        }
    }
}

/// How a scope is noted in the index: FNV-1a, which gives the same number on every host and
/// in every version, as the index files hold it. Never zero.
pub(super) fn hashed(path: &str) -> u64 {
    let start = 0xcbf2_9ce4_8422_2325;
    let hash = path.bytes().fold(start, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    hash.max(1)
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Block {
    pub(super) at: u64,
    pub(super) len: u64,
    records: u32,
    submit_min: i64,
    end_max: i64,
    /// Job and array ids, sorted.
    ids: Vec<u32>,
    /// Sorted.
    uids: Vec<u32>,
    /// The hashes of its records' scopes, sorted. Kept apart in the index file, and `None`
    /// if the file was written without them: then the block may hold any scope.
    #[serde(skip)]
    scopes: Option<Vec<u64>>,
}

impl Block {
    /// If a record here could match, when everything that ended before `cutoff` is
    /// forgotten and `scope` is the hash of the filter's.
    pub(super) fn may_hold(&self, f: &HistoryFilter, scope: Option<u64>, cutoff: i64) -> bool {
        let has = |list: &[u32], value: u32| list.binary_search(&value).is_ok();
        let in_scope = |hash: u64| {
            let held = self.scopes.as_ref();
            held.is_none_or(|held| held.binary_search(&hash).is_ok())
        };
        self.end_max >= f.since.map_or(cutoff, |t| t.0.max(cutoff))
            && f.until.is_none_or(|t| self.submit_min < t.0)
            && (f.jobs.is_empty() || f.jobs.iter().any(|s| has(&self.ids, s.job.0)))
            && (f.uids.is_empty() || f.uids.iter().any(|&u| has(&self.uids, u)))
            && scope.is_none_or(in_scope)
    }
}

fn insert_sorted<T: Ord>(list: &mut Vec<T>, value: T) {
    if let Err(i) = list.binary_search(&value) {
        list.insert(i, value);
    }
}

#[derive(Debug)]
pub(super) struct Segment {
    pub(super) number: u64,
    pub(super) salt: u32,
    /// The version that wrote its records.
    pub(super) version: u32,
    pub(super) len: u64,
    pub(super) blocks: Vec<Block>,
    /// Job and attempt of the records of requeued jobs.
    pub(super) later: Vec<(u32, u32)>,
    /// When the earliest of its records ended, if it was built from them. Only the newest
    /// segment is asked, and that one always is.
    pub(super) oldest: i64,
}

impl Segment {
    pub(super) fn new(number: u64, salt: u32) -> Self {
        Self {
            number,
            salt,
            version: VERSION,
            len: HEADER as u64,
            blocks: Vec::new(),
            later: Vec::new(),
            oldest: i64::MAX,
        }
    }

    /// Notes a record whose frame of `len` bytes is at the end of the segment.
    pub(super) fn add(&mut self, len: u64, keys: Keys) {
        if self.blocks.last().is_none_or(|b| b.records >= BLOCK) {
            self.blocks.push(Block {
                at: self.len,
                len: 0,
                records: 0,
                submit_min: i64::MAX,
                end_max: i64::MIN,
                ids: Vec::new(),
                uids: Vec::new(),
                scopes: Some(Vec::new()),
            });
        }
        if let Some(block) = self.blocks.last_mut() {
            block.len += len;
            block.records += 1;
            block.submit_min = block.submit_min.min(keys.submit);
            block.end_max = block.end_max.max(keys.end);
            insert_sorted(&mut block.ids, keys.id);
            insert_sorted(&mut block.ids, keys.base);
            insert_sorted(&mut block.uids, keys.uid);
            if let Some(scopes) = &mut block.scopes {
                for hash in keys.scopes.into_iter().filter(|&hash| hash != 0) {
                    insert_sorted(scopes, hash);
                }
            }
        }
        if keys.attempt > 0 {
            self.later.push((keys.id, keys.attempt));
        }
        self.oldest = self.oldest.min(keys.end);
        self.len += len;
    }
}

#[derive(Debug, Default)]
pub(super) struct Index {
    pub(super) segments: Vec<Segment>,
    /// Highest attempt of every job that was requeued.
    pub(super) later: Arc<HashMap<u32, u32>>,
    /// Last ticket whose records are in.
    pub(super) written: u64,
}

impl Index {
    pub(super) fn note_attempt(&mut self, id: u32, attempt: u32) {
        if attempt > 0 && self.later.get(&id).is_none_or(|&known| known < attempt) {
            Arc::make_mut(&mut self.later).insert(id, attempt);
        }
    }

    pub(super) fn push(&mut self, segment: Segment) {
        for &(id, attempt) in &segment.later {
            self.note_attempt(id, attempt);
        }
        self.segments.push(segment);
    }

    /// Takes out the full segments before number `needed` whose records all ended before
    /// `cutoff`, and returns their numbers.
    pub(super) fn forget(&mut self, needed: u64, cutoff: i64) -> Vec<u64> {
        let full = self.segments.len().saturating_sub(1);
        let over = |s: &Segment| s.number < needed && s.blocks.iter().all(|b| b.end_max < cutoff);
        let gone: Vec<u64> = self.segments[..full]
            .iter()
            .filter(|s| over(s))
            .map(|s| s.number)
            .collect();
        if !gone.is_empty() {
            self.segments.retain(|s| !gone.contains(&s.number));
            let mut later = HashMap::new();
            for &(id, attempt) in self.segments.iter().flat_map(|s| &s.later) {
                let known = later.entry(id).or_insert(attempt);
                *known = attempt.max(*known);
            }
            self.later = Arc::new(later);
        }
        gone
    }
}

/// Builds the index of a segment from its records, all of which have to be intact.
pub(super) fn scan(dir: &Path, number: u64) -> Result<Segment, StoreError> {
    let path = Kind::History.path(dir, number);
    let mut frames = Frames::open(&path, Kind::History, number)?;
    let mut segment = Segment::new(number, frames.salt);
    segment.version = frames.version;
    loop {
        match frames.next().map_err(StoreError::io(&path))? {
            Next::Frame(at) => {
                let Some(job) = decode_as::<Job>(frames.version, &frames.body) else {
                    return Err(StoreError::damaged(&path, at, "a record cannot be decoded"));
                };
                segment.add(frames.pos - at, Keys::of(&job));
            }
            Next::Bad(at) => return Err(StoreError::damaged(&path, at, "bad record")),
            Next::End => return Ok(segment),
        }
    }
}

/// What an index file holds: the length of its segment, the blocks, the requeued jobs and
/// the scopes of each block.
type Saved = (u64, Vec<Block>, Vec<(u32, u32)>, Vec<Vec<u64>>);

/// What it held before there were scopes. Still read.
type SavedBefore = (u64, Vec<Block>, Vec<(u32, u32)>);

pub(super) fn write_index(dir: &Path, sync: bool, segment: &Segment) -> io::Result<()> {
    let mut body = vec![0; HEAD];
    let scopes: Vec<&[u64]> = segment
        .blocks
        .iter()
        .filter_map(|block| block.scopes.as_deref())
        .collect();
    if scopes.len() == segment.blocks.len() {
        let saved = (segment.len, &segment.blocks, &segment.later, scopes);
        encode(&saved, &mut body);
    } else {
        encode(&(segment.len, &segment.blocks, &segment.later), &mut body);
    }
    seal(&mut body, segment.salt);
    create(&Kind::Index.path(dir, segment.number), sync, |out| {
        out.write_all(&header(Kind::Index, segment.number, segment.salt))?;
        out.write_all(&body)
    })
}

/// The saved index of a full segment of `version`, if there is an intact one that fits it.
pub(super) fn read_index(dir: &Path, number: u64, size: u64, version: u32) -> Option<Segment> {
    let path = Kind::Index.path(dir, number);
    let mut frames = Frames::open(&path, Kind::Index, number).ok()?;
    let Ok(Next::Frame(_)) = frames.next() else {
        return None;
    };
    // The index can be newer than the records. Their version is in the history header.
    let (len, blocks, later) = match decode::<Saved>(&frames.body) {
        Some((len, mut blocks, later, scopes)) if scopes.len() == blocks.len() => {
            for (block, scopes) in blocks.iter_mut().zip(scopes) {
                block.scopes = Some(scopes);
            }
            (len, blocks, later)
        }
        Some(_) => return None,
        None => decode::<SavedBefore>(&frames.body)?,
    };
    let salt = frames.salt;
    (len == size).then_some(Segment {
        number,
        salt,
        version,
        len,
        blocks,
        later,
        oldest: i64::MAX,
    })
}
