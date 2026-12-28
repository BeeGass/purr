//! Keeping nodes for some users, or for maintenance.

use std::collections::BTreeSet;

use super::{Caller, Core, SHORTEST, Timer};
use crate::cluster::PartitionConfig;
use crate::event::Event;
use crate::ids::{JobId, NodeIdx};
use crate::job::{EndCause, Job, JobState};
use crate::msg::{ApiError, ErrorCode, ReserveSpec};
use crate::reserve::{Period, Reservation};
use crate::sched::Holder;
use crate::time::Span;

fn invalid<T>(why: impl Into<String>) -> Result<T, ApiError> {
    Err(ApiError::new(ErrorCode::Reservation, why))
}

impl Core {
    /// Creates or changes a reservation, and returns its name.
    pub(super) fn reserve(&mut self, who: &Caller, spec: &ReserveSpec) -> Result<String, ApiError> {
        if !self.is_operator(who) {
            return Err(ErrorCode::AccessDenied.into());
        }
        let known = spec.name.as_ref().and_then(|n| self.st.reservations.get(n));
        let mut new = match (&spec.name, known) {
            (Some(_), Some(known)) if spec.update => known.clone(),
            (Some(name), Some(_)) => return invalid(format!("{name} exists already")),
            (name, None) if spec.update => {
                return invalid(name.clone().unwrap_or_default());
            }
            (Some(name), None) => Reservation {
                name: name.clone(),
                ..Reservation::default()
            },
            (None, _) => Reservation {
                name: self.name_for(spec),
                ..Reservation::default()
            },
        };
        let fine = |c: char| c.is_ascii_graphic() && !",=[]".contains(c);
        if new.name.is_empty() || new.name.len() > 64 || !new.name.chars().all(fine) {
            return invalid("the name is empty, too long or has special characters");
        }
        new.period = self.period(spec, new.period)?;
        new.uids = spec.uids.clone().unwrap_or(new.uids);
        new.gids = spec.gids.clone().unwrap_or(new.gids);
        new.maintenance = spec.maintenance.unwrap_or(new.maintenance);
        if new.uids.is_empty() && new.gids.is_empty() {
            return invalid("say whom it is for: Users or Groups");
        }
        if let Some(licenses) = &spec.licenses {
            new.licenses.clone_from(licenses);
        }
        self.check_licenses(&new)?;
        if let Some(nodes) = self.nodes_for(spec, &new)? {
            new.nodes = nodes;
        }
        if new.nodes.is_empty() && new.licenses.is_empty() {
            return invalid("say which nodes: Nodes or NodeCnt");
        }
        let name = new.name.clone();
        self.emit(Event::Reserved(Box::new(new)));
        // It may begin right now.
        self.turn_reservations();
        Ok(name)
    }

    /// Refuses to reserve licences that the cluster does not have, or more of them than it has,
    /// together with other reservations of the same time.
    fn check_licenses(&self, new: &Reservation) -> Result<(), ApiError> {
        for (name, count) in &new.licenses {
            let total = self.cfg.params.licenses.iter().find(|l| l.0 == *name);
            let others = self.st.reservations.values();
            let others = others.filter(|r| r.name != new.name && r.period.meets(&new.period));
            let taken = others.flat_map(|r| &r.licenses).filter(|l| l.0 == *name);
            let taken = taken.fold(*count, |sum, l| sum.saturating_add(l.1));
            if total.is_none_or(|l| taken > l.1) {
                return Err(ErrorCode::License.into());
            }
        }
        Ok(())
    }

    /// A name after the first user, as Slurm makes them up.
    fn name_for(&self, spec: &ReserveSpec) -> String {
        let uid = spec.uids.iter().flatten().next().copied().unwrap_or(0);
        let mut names = (1..).map(|i| format!("resv_{uid}_{i}"));
        names
            .find(|n| !self.st.reservations.contains_key(n))
            .unwrap_or_default()
    }

    fn period(&self, spec: &ReserveSpec, old: Period) -> Result<Period, ApiError> {
        let from = spec
            .start
            .unwrap_or(if spec.update { old.from } else { self.now });
        // What is moved keeps its length, unless an end is given too.
        let lasts = spec
            .duration
            .or(spec.update.then_some(old.until - old.from));
        let until = match (spec.end, lasts) {
            (Some(end), _) => end,
            (None, Some(lasts)) => from + lasts,
            (None, None) => return invalid("say how long: Duration or EndTime"),
        };
        let every = spec.every.unwrap_or(old.every);
        if until <= from.max(self.now) {
            return invalid("it would be over already");
        }
        if every.is_some_and(|every| every <= until - from) {
            return invalid("it would come again before it is over");
        }
        Ok(Period { from, until, every })
    }

    /// Finds the nodes that a reservation is to have, if that is to change, and checks that
    /// nothing is in the way.
    fn nodes_for(
        &self,
        spec: &ReserveSpec,
        new: &Reservation,
    ) -> Result<Option<Vec<String>>, ApiError> {
        let busy = |why: String| Err(ApiError::new(ErrorCode::ReservationBusy, why));
        if let Some(count) = spec.count.filter(|_| spec.nodes.is_none()) {
            let part = |p: &&PartitionConfig| spec.partition.as_ref().is_none_or(|n| *n == p.name);
            let Some(part) = self.parts.iter().flatten().find(part) else {
                return Err(ErrorCode::InvalidPartition.into());
            };
            let free = part
                .nodes
                .iter()
                .filter(|n| self.in_the_way(n, spec, new).is_none());
            let mut free: Vec<String> = free.cloned().collect();
            if free.len() < count as usize {
                return busy(format!("only {} nodes are free then", free.len()));
            }
            free.truncate(count as usize);
            free.sort_unstable();
            return Ok(Some(free));
        }
        let names: BTreeSet<&String> = spec.nodes.as_ref().unwrap_or(&new.nodes).iter().collect();
        for name in &names {
            let node = self.node_ids.get(*name).copied();
            if node.is_none_or(|n| self.node_config(n).is_none()) {
                return Err(ApiError::new(ErrorCode::InvalidNodeName, (*name).clone()));
            }
            if let Some(why) = self.in_the_way(name, spec, new) {
                return busy(format!("{name}: {why}"));
            }
        }
        Ok(Some(names.into_iter().cloned().collect()))
    }

    /// What is in the way of a reservation on one node.
    fn in_the_way(&self, node: &str, spec: &ReserveSpec, new: &Reservation) -> Option<String> {
        let idx = *self.node_ids.get(node)?;
        if !(spec.overlap || new.maintenance) {
            let mut others = self.st.reservations.values();
            let other = others.find(|r| {
                let here = r.nodes.binary_search_by(|n| n.as_str().cmp(node)).is_ok();
                here && r.name != new.name && !r.maintenance && r.period.meets(&new.period)
            });
            if let Some(other) = other {
                return Some(format!("reservation {}", other.name));
            }
        }
        if spec.ignore_jobs {
            return None;
        }
        let stays = |id: &JobId| {
            let Some(job) = self.st.jobs.get(*id) else {
                return false;
            };
            let guest = job.alloc.as_ref().is_some_and(|a| a.guest);
            let own = job.spec.res.reservation.as_ref() == Some(&new.name);
            !guest && !own && self.expected_end(job) > new.period.from
        };
        let job = self.jobs_on(idx).find(stays)?;
        Some(format!("job {job} may still be running then"))
    }

    pub(super) fn unreserve(&mut self, who: &Caller, name: &str) -> Result<(), ApiError> {
        if !self.is_operator(who) {
            return Err(ErrorCode::AccessDenied.into());
        }
        if !self.st.reservations.contains_key(name) {
            return invalid(name);
        }
        let inside = |j: &&std::sync::Arc<Job>| {
            j.holds_resources() && j.spec.res.reservation.as_deref() == Some(name)
        };
        if let Some(id) = self.st.jobs.iter().find(inside).map(|j| j.id) {
            let why = format!("job {id} is running in it");
            return Err(ApiError::new(ErrorCode::ReservationBusy, why));
        }
        self.emit(Event::Unreserved(name.to_owned()));
        self.rebuild();
        Ok(())
    }

    /// Checks that a user's job can use a reservation.
    pub(super) fn may_use_reservation(&self, who: &Caller, name: &str) -> Result<(), ApiError> {
        let Some(r) = self.st.reservations.get(name) else {
            return invalid(name);
        };
        let member = |g: &u32| *g == who.cred.gid || who.cred.groups.contains(g);
        let named = r.uids.contains(&who.cred.uid) || r.gids.iter().any(member);
        if !named && !self.is_operator(who) {
            return Err(ApiError::new(ErrorCode::ReservationAccess, name));
        }
        Ok(())
    }

    /// The time limit of a job that starts now, if its reservation ends before the one it has.
    pub(super) fn cut_to_reservation(&self, job: &Job) -> Option<Span> {
        let name = job.spec.res.reservation.as_ref()?;
        let (_, until) = self.st.reservations.get(name)?.period.next(self.now)?;
        // It may go past its limit by so much.
        let grace = self.cfg.params.over_time;
        let left = Span((until - self.now).0 - grace.0).max(SHORTEST);
        Some(left).filter(|left| *left < job.limit)
    }

    /// Brings everything in line with the reservations, one of which may have begun, ended or
    /// changed, and sees to it that this happens again in time.
    pub(super) fn turn_reservations(&mut self) {
        if self.st.reservations.is_empty() {
            return;
        }
        let over = |r: &&Reservation| r.period.next(self.now).is_none();
        let over = self.st.reservations.values().filter(over);
        let over: Vec<String> = over.map(|r| r.name.clone()).collect();
        for name in over {
            self.emit(Event::Unreserved(name));
        }
        // Nobody keeps a place that they were given under other circumstances.
        self.rebuild();
        // Guests leave what is kept for others now.
        let on = self
            .st
            .reservations
            .values()
            .filter(|r| r.period.is_on(self.now));
        let on = on.flat_map(|r| r.nodes.iter().map(move |n| (n, &r.name)));
        let visited = on.flat_map(|(node, name)| {
            let node: Option<NodeIdx> = self.node_ids.get(node).copied();
            let jobs = node.into_iter().flat_map(|n| self.jobs_on(n));
            jobs.filter_map(|id| self.st.jobs.get(id)).filter(move |j| {
                let guest = j.alloc.as_ref().is_some_and(|a| a.guest);
                guest && j.ending.is_none() && j.spec.res.reservation.as_ref() != Some(name)
            })
        });
        let guests: BTreeSet<JobId> = visited.map(|j| j.id).collect();
        for id in guests {
            if let Some(job) = self.job(id).filter(|j| j.state != JobState::Pending) {
                self.end(&job, EndCause::Yield);
            }
        }
        let turns = self.st.reservations.values();
        let next = turns.filter_map(|r| r.period.turn(self.now)).min();
        if let Some(at) = next {
            self.timer(at, Timer::Reservations);
        }
    }

    /// The reservations as the scheduler needs them.
    pub(super) fn kept(&self) -> Vec<Holder> {
        let all = self.st.reservations.values().map(|r| {
            let nodes = r.nodes.iter().filter_map(|n| self.node_ids.get(n).copied());
            let mut nodes: Vec<NodeIdx> = nodes.collect();
            nodes.sort_unstable();
            Holder {
                name: r.name.clone(),
                period: r.period,
                nodes: nodes.into(),
                maintenance: r.maintenance,
                anywhere: r.nodes.is_empty(),
                licenses: r.licenses.clone(),
            }
        });
        all.collect()
    }

    /// True if a reservation exists or none is asked for.
    pub(super) fn has_reservation(&self, name: Option<&str>) -> bool {
        name.is_none_or(|n| self.st.reservations.contains_key(n))
    }
}
