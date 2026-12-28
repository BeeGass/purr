//! The keys of submissions. The same key of the same user stands for the same job.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::ids::JobId;
use crate::time::Time;

/// How many keys are remembered, those of all users together.
const KEPT: usize = 65_536;

/// Which job each key of each user stands for, including purged ones, and when that was
/// submitted. An array is known by its first job.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Keys(BTreeMap<u32, OfUser>);

type ByJob = BTreeMap<JobId, (String, Time)>;

/// The keys of one user, both ways round.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct OfUser {
    jobs: ByJob,
    keys: HashMap<String, JobId>,
}

impl OfUser {
    /// The key stands for this job from now on, and no longer for another.
    fn insert(&mut self, job: JobId, key: String, at: Time) {
        if let Some(former) = self.keys.insert(key.clone(), job) {
            self.jobs.remove(&former);
        }
        self.jobs.insert(job, (key, at));
    }

    fn remove(&mut self, job: JobId) {
        if let Some((key, _)) = self.jobs.remove(&job) {
            self.keys.remove(&key);
        }
    }
}

impl Keys {
    /// How many there are.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.values().map(|of| of.jobs.len()).sum()
    }

    /// True if there are none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The job that a key stands for, and when it was submitted.
    #[must_use]
    pub fn find(&self, uid: u32, key: &str) -> Option<(JobId, Time)> {
        let of = self.0.get(&uid)?;
        let job = *of.keys.get(key)?;
        of.jobs.get(&job).map(|(_, at)| (job, *at))
    }

    /// True if there is a key that stands for this job.
    #[must_use]
    pub fn has(&self, uid: u32, job: JobId) -> bool {
        self.0
            .get(&uid)
            .is_some_and(|of| of.jobs.contains_key(&job))
    }

    /// All of them, older ones of a user first: user, job and key.
    pub fn iter(&self) -> impl Iterator<Item = (u32, JobId, &str)> {
        self.0.iter().flat_map(|(uid, of)| {
            let jobs = of.jobs.iter();
            jobs.map(move |(job, (key, _))| (*uid, *job, key.as_str()))
        })
    }

    /// Remembers one more. If that is too many, whoever has the most gives up the oldest.
    pub(crate) fn insert(&mut self, uid: u32, job: JobId, key: String, at: Time) {
        self.0.entry(uid).or_default().insert(job, key, at);
        if self.len() > KEPT
            && let Some(most) = self.0.values_mut().max_by_key(|of| of.jobs.len())
            && let Some(oldest) = most.jobs.keys().next().copied()
        {
            most.remove(oldest);
        }
    }

    pub(crate) fn remove(&mut self, uid: u32, job: JobId) {
        if let Some(of) = self.0.get_mut(&uid) {
            of.remove(job);
            if of.jobs.is_empty() {
                self.0.remove(&uid);
            }
        }
    }
}

/// Stored as the jobs of each user.
impl Serialize for Keys {
    fn serialize<S: Serializer>(&self, to: S) -> Result<S::Ok, S::Error> {
        to.collect_map(self.0.iter().map(|(uid, of)| (uid, &of.jobs)))
    }
}

impl<'de> Deserialize<'de> for Keys {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        let stored = BTreeMap::<u32, ByJob>::deserialize(from)?;
        let users = stored.into_iter().map(|(uid, jobs)| {
            let mut of = OfUser::default();
            for (job, (key, at)) in jobs {
                of.insert(job, key, at);
            }
            (uid, of)
        });
        Ok(Self(users.collect()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whoever_has_the_most_makes_room() {
        let mut keys = Keys::default();
        keys.insert(7, JobId(1), "mine".into(), Time(1));
        for id in 2..=KEPT as u32 + 1 {
            keys.insert(8, JobId(id), format!("k{id}"), Time(2));
        }
        assert_eq!(keys.len(), KEPT);
        assert_eq!(keys.find(7, "mine"), Some((JobId(1), Time(1))));
        assert_eq!(keys.find(8, "k2"), None);
        assert_eq!(keys.find(8, "k3"), Some((JobId(3), Time(2))));
        let last = keys.iter().last();
        assert_eq!(
            last.map(|(uid, job, _)| (uid, job.0)),
            Some((8, KEPT as u32 + 1))
        );
        keys.remove(7, JobId(1));
        assert!(keys.iter().all(|(uid, ..)| uid == 8));
        assert_eq!(keys.find(7, "mine"), None);
    }

    #[test]
    fn a_key_stands_for_one_job_at_a_time() {
        let mut keys = Keys::default();
        keys.insert(7, JobId(1), "k".into(), Time(1));
        keys.insert(8, JobId(2), "k".into(), Time(1));
        keys.insert(7, JobId(3), "k".into(), Time(2));
        assert_eq!(keys.find(7, "k"), Some((JobId(3), Time(2))));
        assert!(!keys.has(7, JobId(1)));
        // The first has lost it for good, not only until the second does.
        keys.remove(7, JobId(1));
        assert_eq!(keys.find(7, "k"), Some((JobId(3), Time(2))));
        keys.remove(7, JobId(3));
        assert_eq!(keys.find(7, "k"), None);
        assert_eq!(keys.find(8, "k"), Some((JobId(2), Time(1))));
    }

    #[test]
    fn keys_survive_being_stored() {
        let mut keys = Keys::default();
        keys.insert(7, JobId(1), "a".into(), Time(1));
        keys.insert(7, JobId(4), "b".into(), Time(2));
        keys.insert(9, JobId(2), "a".into(), Time(3));
        let stored = postcard::to_stdvec(&keys).unwrap();
        assert_eq!(postcard::from_bytes::<Keys>(&stored).unwrap(), keys);
    }
}
