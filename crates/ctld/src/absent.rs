//! What jobs hear that wait for nodes which are out of service or kept for others, in Slurm's
//! words.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;

use purr_core::hostlist;
use purr_core::ids::{JobId, NodeIdx};
use purr_core::job::{Job, JobState, Reason};
use purr_core::machine::Core;
use purr_core::sched::Holder;
use purr_core::time::Time;

/// How many names of nodes one answer has at most. If all of a large cluster is down and each of
/// thousands of jobs could use other nodes, the last ones hear only that some are missing.
const NAMES: usize = 1 << 21;

/// What is known about the nodes at one instant.
#[derive(Default)]
pub(crate) struct Nodes {
    /// Those that are out of service, in order.
    away: Vec<NodeIdx>,
    /// Which ones waiting jobs could use, if any are missing.
    reach: Vec<(JobId, Arc<[NodeIdx]>)>,
    reservations: Vec<Holder>,
}

impl Nodes {
    pub(crate) fn empty(&self) -> bool {
        self.away.is_empty() && self.reservations.is_empty() && self.reach.is_empty()
    }

    pub(crate) fn of(core: &Core) -> Self {
        let scheduler = core.scheduler();
        Self {
            away: scheduler.out_of_service().to_vec(),
            reach: scheduler.reaches(),
            reservations: scheduler.reservations().to_vec(),
        }
    }
}

/// Lists are told apart by where they are, since jobs share those that are the same.
type Place = *const NodeIdx;

/// See the module documentation.
pub(crate) struct Absent<'a> {
    now: Time,
    nodes: &'a Nodes,
    names: &'a [String],
    reach: HashMap<JobId, Vec<&'a [NodeIdx]>>,
    /// What was said about the nodes of these lists.
    said: HashMap<Vec<Place>, String>,
    /// Whether nodes of a list are in a reservation, by its position.
    meets: HashMap<(Place, usize), bool>,
    left: usize,
}

/// What two lists in order have in common.
fn common<'a>(a: &'a [NodeIdx], b: &'a [NodeIdx]) -> impl Iterator<Item = NodeIdx> + 'a {
    let (few, many) = if a.len() < b.len() { (a, b) } else { (b, a) };
    let found = few.iter().filter(|n| many.binary_search(n).is_ok());
    found.copied()
}

impl<'a> Absent<'a> {
    pub(crate) fn new(now: Time, nodes: &'a Nodes, names: &'a [String]) -> Self {
        let mut reach: HashMap<JobId, Vec<&[NodeIdx]>> = HashMap::new();
        for (job, list) in &nodes.reach {
            reach.entry(*job).or_default().push(list);
        }
        Self {
            now,
            nodes,
            names,
            reach,
            said: HashMap::new(),
            meets: HashMap::new(),
            left: NAMES,
        }
    }

    /// The reason of a job if there is more to say than its name.
    pub(crate) fn note(&mut self, job: &Job) -> Option<String> {
        if job.state != JobState::Pending || !job.reason.is_for_absent_nodes() {
            return None;
        }
        let lists = self.reach.get(&job.id)?.clone();
        if job.reason == Reason::ReqNodeNotAvail {
            return self.unavailable(&lists);
        }
        let why = if self.is_maintained(job, &lists) {
            "Reserved for maintenance"
        } else {
            "May be reserved for other job"
        };
        Some(format!("ReqNodeNotAvail, {why}"))
    }

    /// `ReqNodeNotAvail, UnavailableNodes:n[1-3]`.
    fn unavailable(&mut self, lists: &[&[NodeIdx]]) -> Option<String> {
        let places = lists.iter().map(|l| l.as_ptr()).collect();
        let said = match self.said.entry(places) {
            Entry::Occupied(said) => said.into_mut(),
            Entry::Vacant(none) => {
                let mut gone: Vec<NodeIdx> = { lists.iter() }
                    .flat_map(|list| common(list, &self.nodes.away))
                    .collect();
                gone.sort_unstable();
                gone.dedup();
                self.left = self.left.checked_sub(gone.len())?;
                let names = gone.iter().filter_map(|n| self.names.get(n.idx()));
                let names = hostlist::compress(&names.collect::<Vec<_>>());
                none.insert(format!("ReqNodeNotAvail, UnavailableNodes:{names}"))
            }
        };
        Some(said.clone())
    }

    /// True if nodes that a job could use are maintained before it would be over.
    fn is_maintained(&mut self, job: &Job, lists: &[&[NodeIdx]]) -> bool {
        let over = self.now + job.limit;
        let mut all = self.nodes.reservations.iter().enumerate();
        all.any(|(i, r)| {
            let next = r.period.next(self.now).filter(|_| r.maintenance);
            next.is_some_and(|(from, _)| from < over)
                && lists.iter().any(|list| {
                    let meets = self.meets.entry((list.as_ptr(), i));
                    *meets.or_insert_with(|| common(list, &r.nodes).next().is_some())
                })
        })
    }
}

#[cfg(test)]
mod tests {
    use purr_core::event::Event;
    use purr_core::reserve::Period;
    use purr_core::spec::JobSpec;
    use purr_core::state::State;
    use purr_core::time::Span;

    use super::*;

    #[test]
    fn a_job_that_waits_for_nodes_says_for_which() {
        let list = |all: &[u32]| all.iter().copied().map(NodeIdx).collect::<Arc<[_]>>();
        let holder = |nodes: &[u32], from, maintenance| Holder {
            name: String::new(),
            period: Period {
                from: Time::from_secs(from),
                until: Time::from_secs(from + 100),
                every: None,
            },
            nodes: list(nodes),
            maintenance,
            anywhere: false,
            licenses: Vec::new(),
            core_cnt: Vec::new(),
        };
        let (both, last) = (list(&[0, 1, 2]), list(&[2, 3]));
        let nodes = Nodes {
            away: vec![NodeIdx(0), NodeIdx(1), NodeIdx(3)],
            reach: vec![
                (JobId(1), Arc::clone(&both)),
                (JobId(2), Arc::clone(&both)),
                (JobId(3), Arc::clone(&last)),
                // It could run in two partitions.
                (JobId(4), last),
                (JobId(4), both),
            ],
            reservations: vec![holder(&[0], 0, false), holder(&[3], 1000, true)],
        };
        let mut st = State::default();
        let submitted = Event::Submitted {
            first: JobId(1),
            spec: Arc::new(JobSpec::default()),
            tasks: Vec::new(),
            parts: Vec::new(),
            limit: Span(1),
            priority: 1,
            at: Time(0),
        };
        st.apply(&submitted).unwrap();
        let any = st.jobs.get(JobId(1)).unwrap();
        let names = ["a1", "a2", "a3", "b1"].map(str::to_owned);
        let mut absent = Absent::new(Time::from_secs(10), &nodes, &names);
        let mut note = |id: u32, reason: Reason, limit: Span| {
            let mut job = Job::clone(any);
            (job.id, job.reason, job.limit) = (JobId(id), reason, limit);
            absent.note(&job).map(|note| {
                let rest = note.strip_prefix("ReqNodeNotAvail, ").unwrap();
                rest.to_owned()
            })
        };
        let short = Span::from_secs(60);
        let gone = Reason::ReqNodeNotAvail;
        let missing = |nodes: &str| Some(format!("UnavailableNodes:{nodes}"));
        assert_eq!(note(1, gone, short), missing("a[1-2]"));
        assert_eq!(note(2, gone, short), missing("a[1-2]"));
        assert_eq!(note(3, gone, short), missing("b1"));
        assert_eq!(note(4, gone, short), missing("a[1-2],b1"));
        // The scheduler has not looked at it since it came.
        assert_eq!(note(5, gone, short), None);
        assert_eq!(note(1, Reason::Resources, short), None);

        let kept = Reason::NodesReserved;
        let others = Some("May be reserved for other job".to_owned());
        let maintained = Some("Reserved for maintenance".to_owned());
        assert_eq!(note(1, kept, short), others);
        assert_eq!(
            note(3, kept, short),
            others,
            "it is over before that begins"
        );
        assert_eq!(note(3, kept, Span::from_mins(20)), maintained);
        assert_eq!(note(4, kept, Span::UNLIMITED), maintained);
        assert_eq!(note(1, kept, Span::UNLIMITED), others, "that is elsewhere");
    }
}
