//! What the jobs of one user may take up. Their descriptions stay in memory as long as the
//! jobs do, and are written out in every listing, once for each task of an array. Scripts and
//! environments are kept on disk, once for each distinct content. Without a limit one user
//! could fill either, and then nobody could list the queue or submit.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use purr_core::ids::BlobId;
use purr_core::job::Job;
use purr_core::spec::JobSpec;

/// The most that one user's jobs may take up.
const MOST: Size = Size {
    descriptions: 128 << 20,
    files: 1 << 30,
};

/// How often at most what a user really has is counted, job by job.
const AGAIN: Duration = Duration::from_secs(1);

/// What jobs take up: their encoded descriptions, and their distinct scripts and
/// environments.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Size {
    pub(crate) descriptions: u64,
    pub(crate) files: u64,
}

impl Size {
    const fn plus(self, more: Self) -> Self {
        Self {
            descriptions: self.descriptions.saturating_add(more.descriptions),
            files: self.files.saturating_add(more.files),
        }
    }
}

#[derive(Default)]
struct User {
    /// At least what their jobs take up: it grows with what they add, and is counted afresh
    /// when that does not fit.
    size: Size,
    counted: Option<Instant>,
}

#[derive(Default)]
pub(crate) struct Quota {
    users: HashMap<u32, User>,
}

impl Quota {
    /// Notes that a user is about to add `more`, unless they then had more than they may.
    /// `count` says what their jobs really take up, and is only asked when it matters.
    pub(crate) fn add(
        &mut self,
        uid: u32,
        more: Size,
        count: impl FnOnce() -> Size,
    ) -> Result<(), &'static str> {
        let user = self.users.entry(uid).or_default();
        let total = user.size.plus(more);
        let over = total.descriptions > MOST.descriptions || total.files > MOST.files;
        if over && user.counted.is_none_or(|at| at.elapsed() >= AGAIN) {
            user.size = count();
            user.counted = Some(Instant::now());
        }
        let total = user.size.plus(more);
        if total.descriptions > MOST.descriptions {
            return Err("your jobs' descriptions would take up more than 128 MiB");
        }
        if total.files > MOST.files {
            return Err("your jobs' scripts and environments would take up more than 1 GiB");
        }
        user.size = total;
        Ok(())
    }
}

/// What these jobs take up; `file` is the size of a script or environment.
pub(crate) fn count<'a>(
    jobs: impl Iterator<Item = &'a Arc<Job>>,
    file: impl Fn(BlobId) -> u64,
) -> Size {
    let mut lengths: HashMap<*const JobSpec, u64> = HashMap::new();
    let mut files = HashSet::new();
    let mut size = Size::default();
    let mut encoded = Vec::new();
    for job in jobs {
        // The tasks of an array share their description, which is measured once.
        let length = *lengths.entry(Arc::as_ptr(&job.spec)).or_insert_with(|| {
            encoded.clear();
            purr_net::encode(&*job.spec, &mut encoded);
            encoded.len() as u64
        });
        // With room for the end of the output, which is kept with the record.
        let length = length + u64::from(job.spec.tail);
        size.descriptions = size.descriptions.saturating_add(length);
        files.extend(job.spec.script.into_iter().chain([job.spec.env]));
        if let Some(work) = &job.work {
            files.extend(work.artifacts.iter().map(|a| a.blob));
        }
    }
    size.files = files.into_iter().map(file).sum();
    size
}

#[cfg(test)]
mod tests {
    use purr_core::event::{Event, NameKind};
    use purr_core::ids::{JobId, PartIdx};
    use purr_core::state::State;
    use purr_core::time::{Span, Time};

    use super::*;

    const fn size(descriptions: u64, files: u64) -> Size {
        Size {
            descriptions,
            files,
        }
    }

    #[test]
    fn what_a_user_has_is_counted_when_it_matters() {
        let mut quota = Quota::default();
        let never = || panic!("counted without need");
        quota.add(1, size(MOST.descriptions - 1, 0), never).unwrap();
        quota.add(2, MOST, never).unwrap();
        // It does not fit as noted, but most of those jobs are gone.
        quota.add(1, size(2, 5), || size(10, 10)).unwrap();
        quota.add(1, size(0, MOST.files - 15), never).unwrap();
        // Counted again only after a while, however often it is asked.
        let why = quota.add(1, size(0, 1), never).unwrap_err();
        assert!(why.contains("environments"), "{why}");
        quota.users.get_mut(&1).unwrap().counted = None;
        let why = quota
            .add(1, size(MOST.descriptions, 0), || MOST)
            .unwrap_err();
        assert!(why.contains("descriptions"), "{why}");
    }

    #[test]
    fn an_array_counts_each_task_and_each_file_once() {
        let spec = JobSpec {
            script: Some(BlobId([1; 16])),
            env: BlobId([2; 16]),
            name: "x".repeat(1000),
            tail: 5000,
            ..JobSpec::default()
        };
        let mut st = State::default();
        let names = Event::Named(NameKind::Partition, vec!["main".into()]);
        st.apply(&names).unwrap();
        let submitted = Event::Submitted {
            first: JobId(1),
            spec: Arc::new(spec.clone()),
            tasks: vec![0, 1, 2],
            parts: vec![PartIdx(0)],
            limit: Span::from_mins(1),
            priority: 1,
            at: Time::from_secs(1),
        };
        st.apply(&submitted).unwrap();
        let size = count(st.jobs.iter(), |_| 100);
        let mut one = Vec::new();
        purr_net::encode(&spec, &mut one);
        // Each with room for the end of its output.
        assert_eq!(size.descriptions, 3 * (one.len() as u64 + 5000));
        assert_eq!(size.files, 200);
    }
}
