//! The job table.
//!
//! Job ids are dense, so jobs are found by position. Jobs sit behind `Arc` in chunks that
//! are themselves behind `Arc`: a snapshot copies one pointer for each chunk, and a later
//! change copies one chunk of pointers and one job.

use std::collections::VecDeque;
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::ids::JobId;
use crate::job::Job;
use crate::spec::JobSpec;

const CHUNK: usize = 64;

#[derive(Clone, Debug)]
struct Chunk([Option<Arc<Job>>; CHUNK]);

impl Default for Chunk {
    fn default() -> Self {
        Self([const { None }; CHUNK])
    }
}

/// Jobs by id. Cloning gives a cheap snapshot.
#[derive(Clone, Debug, Default)]
pub struct JobTable {
    /// Number of the first chunk; it holds ids from `first * CHUNK`.
    first: usize,
    chunks: VecDeque<Option<Arc<Chunk>>>,
    len: usize,
}

impl JobTable {
    /// Number of jobs.
    pub const fn len(&self) -> usize {
        self.len
    }

    /// True if there are no jobs.
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Looks a job up.
    pub fn get(&self, id: JobId) -> Option<&Arc<Job>> {
        let chunk = (id.idx() / CHUNK).checked_sub(self.first)?;
        self.chunks.get(chunk)?.as_ref()?.0[id.idx() % CHUNK].as_ref()
    }

    /// Looks a job up to change it.
    pub fn get_mut(&mut self, id: JobId) -> Option<&mut Job> {
        let chunk = (id.idx() / CHUNK).checked_sub(self.first)?;
        let chunk = self.chunks.get_mut(chunk)?.as_mut()?;
        chunk.0[id.idx() % CHUNK].as_ref()?;
        Arc::make_mut(chunk).0[id.idx() % CHUNK]
            .as_mut()
            .map(Arc::make_mut)
    }

    /// Adds a job, replacing one with the same id.
    pub fn insert(&mut self, job: Job) {
        let at = job.id.idx() / CHUNK;
        if self.chunks.is_empty() {
            self.first = at;
        }
        while at < self.first {
            self.chunks.push_front(None);
            self.first -= 1;
        }
        let chunk = at - self.first;
        if chunk >= self.chunks.len() {
            self.chunks.resize(chunk + 1, None);
        }
        let slot =
            &mut Arc::make_mut(self.chunks[chunk].get_or_insert_default()).0[job.id.idx() % CHUNK];
        if slot.is_none() {
            self.len += 1;
        }
        *slot = Some(Arc::new(job));
    }

    /// Removes a job.
    pub fn remove(&mut self, id: JobId) -> Option<Arc<Job>> {
        let at = (id.idx() / CHUNK).checked_sub(self.first)?;
        let entry = self.chunks.get_mut(at)?;
        let chunk = entry.as_mut()?;
        chunk.0[id.idx() % CHUNK].as_ref()?;
        let chunk = Arc::make_mut(chunk);
        let job = chunk.0[id.idx() % CHUNK].take();
        self.len -= 1;
        if chunk.0.iter().all(Option::is_none) {
            *entry = None;
            while let Some(None) = self.chunks.front() {
                self.chunks.pop_front();
                self.first += 1;
            }
        }
        job
    }

    /// All jobs by increasing id.
    pub fn iter(&self) -> impl Iterator<Item = &Arc<Job>> {
        self.chunks
            .iter()
            .flatten()
            .flat_map(|c| c.0.iter().flatten())
    }
}

/// On disk, tasks of an array share one copy of what was submitted, as they do in memory.
#[derive(Serialize, Deserialize)]
struct Group {
    spec: Arc<JobSpec>,
    jobs: Vec<Job>,
}

impl Serialize for JobTable {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let blank = Arc::new(JobSpec::default());
        let mut groups: Vec<Group> = Vec::new();
        for job in self.iter() {
            let stripped = Job {
                spec: Arc::clone(&blank),
                ..Job::clone(job)
            };
            match groups.last_mut() {
                Some(g) if Arc::ptr_eq(&g.spec, &job.spec) => g.jobs.push(stripped),
                _ => groups.push(Group {
                    spec: Arc::clone(&job.spec),
                    jobs: vec![stripped],
                }),
            }
        }
        groups.serialize(s)
    }
}

impl<'de> Deserialize<'de> for JobTable {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let mut table = Self::default();
        for group in Vec::<Group>::deserialize(d)? {
            for job in group.jobs {
                table.insert(Job {
                    spec: Arc::clone(&group.spec),
                    ..job
                });
            }
        }
        Ok(table)
    }
}
