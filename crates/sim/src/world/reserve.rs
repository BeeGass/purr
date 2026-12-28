//! Reservations: the operator who makes, changes and deletes them, and what must hold of
//! them, with arithmetic of its own.

use purr_core::ids::{JobId, PartIdx};
use purr_core::job::{Alloc, Job, Reason};
use purr_core::machine::Core;
use purr_core::msg::{JobChange, Reply, Request, ReserveSpec};
use purr_core::reserve::{Period, Reservation};
use purr_core::spec::JobSpec;
use purr_core::state::State;
use purr_core::time::{Span, Time};

use super::World;
use super::client::{Role, USERS};

/// Names of reservations, few enough that they meet.
const NAMES: [&str; 3] = ["r0", "r1", "r2"];

/// A run does not start with less than this left of its reservation, unless it asked for less.
/// A reservation that is no longer from beginning to end is used as long as it lasts.
const LEAST: Span = Span::from_secs(60);

/// The shortest time limit there is.
const MOMENT: Span = Span::from_secs(1);

/// The occurrence that is not over at a time: from when until when.
pub(super) fn occurrence(p: &Period, at: Time) -> Option<(Time, Time)> {
    if at < p.until {
        return Some((p.from, p.until));
    }
    let every = p.every?.0.max(1);
    let shift = (at.0 - p.until.0) / every * every + every;
    Some((Time(p.from.0 + shift), Time(p.until.0 + shift)))
}

/// True if it is that time.
fn covers(p: &Period, at: Time) -> bool {
    occurrence(p, at).is_some_and(|(from, _)| from <= at)
}

/// True if any moment from `from` up to `until` is that time.
fn touches(p: &Period, from: Time, until: Time) -> bool {
    occurrence(p, from).is_some_and(|(begins, _)| begins < until)
}

/// When it next begins or ends after a time.
pub(super) fn turn(p: &Period, at: Time) -> Option<Time> {
    let (from, until) = occurrence(p, at)?;
    Some(if at < from { from } else { until })
}

/// True if a reservation began or ended after `since` and up to `now`.
pub(super) fn turned(st: &State, since: Time, now: Time) -> bool {
    let turns = st
        .reservations
        .values()
        .filter_map(|r| turn(&r.period, since));
    turns.into_iter().any(|t| t <= now)
}

/// The names of the nodes of an allocation on which the job still has to be heard of.
fn held_on<'a>(st: &'a State, job: &'a Job) -> impl Iterator<Item = &'a str> + 'a {
    let nodes = job.alloc.iter().flat_map(|a| a.nodes.iter().enumerate());
    let active = nodes.filter(|(i, _)| job.active.contains(*i));
    active.filter_map(|(_, n)| st.node_names.get(n.node.idx()).map(String::as_str))
}

fn has(r: &Reservation, node: &str) -> bool {
    r.nodes.iter().any(|n| n == node)
}

/// Users, none of whom is an operator here, get jobs only into reservations that are theirs.
pub(super) fn may_submit(st: &State, spec: &JobSpec) -> Result<(), String> {
    let Some(name) = &spec.res.reservation else {
        return Ok(());
    };
    let Some(r) = st.reservations.get(name) else {
        return Err(format!("a job was queued for {name}, which does not exist"));
    };
    let member = |g: &u32| *g == spec.cred.gid || spec.cred.groups.contains(g);
    if !r.uids.contains(&spec.cred.uid) && !r.gids.iter().any(member) {
        return Err(format!(
            "a job of user {} was queued for {name}, which is not theirs",
            spec.cred.uid
        ));
    }
    Ok(())
}

/// A run starts only where and when the reservations let it.
pub(super) fn may_start(
    core: &Core,
    st: &State,
    now: Time,
    job: &Job,
    part: PartIdx,
    alloc: &Alloc,
    patience: Span,
) -> Result<(), String> {
    let id = job.id;
    let needs = core
        .part_config(part)
        .is_some_and(|p| p.require_reservation);
    if needs && job.spec.res.reservation.is_none() {
        return Err(format!(
            "job {id} started without a reservation where one is needed"
        ));
    }
    let grace = core.config().params.over_time;
    let names: Vec<&str> = (alloc.nodes.iter())
        .filter_map(|n| st.node_names.get(n.node.idx()).map(String::as_str))
        .collect();
    let own = job.spec.res.reservation.as_deref();
    if let Some(name) = own {
        let Some(r) = st.reservations.get(name) else {
            return Err(format!("job {id} started in {name}, which does not exist"));
        };
        let Some((from, until)) = occurrence(&r.period, now).filter(|(from, _)| *from <= now)
        else {
            return Err(format!("job {id} started in {name} while it is not on"));
        };
        if !r.nodes.is_empty()
            && let Some(node) = names.iter().find(|n| !has(r, n))
        {
            return Err(format!(
                "job {id} of {name} started on {node}, which it has not"
            ));
        }
        let asked = job.uncut.unwrap_or(job.limit);
        let short = until - from <= LEAST + grace;
        if !short && until - now < asked.min(LEAST) {
            return Err(format!(
                "job {id} started with {:?} left of {name}, it asked for {asked:?}",
                until - now
            ));
        }
        // What is left covers `OverTimeLimit` and, after that, at least a moment.
        if until - now < grace + asked.min(MOMENT) || now + job.limit + grace > until {
            return Err(format!(
                "job {id} of {name} may run {:?} from {now:?}, beyond its end at {until:?}",
                job.limit + grace
            ));
        }
    }
    // Guests leave when they are told, which takes so long at most. Whoever has a reservation
    // of their own is gone when that ends.
    let own_end = own.and_then(|name| st.reservations.get(name));
    let own_end = own_end
        .and_then(|r| occurrence(&r.period, now))
        .map(|o| o.1);
    let stays = if alloc.guest {
        own_end.map_or(patience, |until| patience.min(until - now))
    } else {
        job.limit + grace
    };
    for r in (st.reservations.values()).filter(|r| own != Some(&*r.name)) {
        if names.iter().any(|n| has(r, n)) && touches(&r.period, now, now + stays) {
            return Err(format!(
                "job {id} started on a node of reservation {} and may stay {stays:?}; guest {}",
                r.name, alloc.guest
            ));
        }
    }
    Ok(())
}

impl World<'_> {
    /// The operator makes, changes or deletes a reservation.
    pub(super) fn reservation_request(&mut self) {
        let known: Vec<String> = self.disk.state.reservations.keys().cloned().collect();
        let request = match self.rng.pick(&known) {
            Some(name) if self.rng.percent(20) => Request::Unreserve(name.clone()),
            _ => Request::Reserve(Box::new(self.reserve_spec(&known))),
        };
        self.add_client(0, Role::Once(Box::new(request)));
    }

    fn reserve_spec(&mut self, known: &[String]) -> ReserveSpec {
        let name = self.rng.percent(90).then(|| self.reservation_name());
        let exists = name.as_ref().is_some_and(|n| known.contains(n));
        let update = self.rng.percent(if exists { 75 } else { 5 });
        let start =
            (self.rng.percent(60)).then(|| Time(self.now.0 + self.rng.range(-5_000, 90_000)));
        let duration = (self.rng.percent(if update { 30 } else { 95 })).then(|| {
            Span(if self.rng.percent(80) {
                self.rng.range(30_000, 200_000)
            } else {
                self.rng.range(1_000, 30_000)
            })
        });
        let end = (self.rng.percent(6)).then(|| self.now + Span(self.rng.range(1_000, 100_000)));
        let every = (self.rng.percent(20)).then(|| {
            let lasts = duration.unwrap_or(Span(60_000));
            self.rng
                .percent(80)
                .then(|| lasts + Span(self.rng.range(1, 120_000)))
        });
        let nodes = self.nodes.len() as u64;
        let count = (self.rng.percent(25)).then(|| 1 + self.rng.below(nodes) as u32);
        let names = (count.is_none() && (!update || self.rng.percent(50))).then(|| {
            let mut names: Vec<String> = (0..nodes)
                .filter(|_| self.rng.percent(55))
                .map(|n| format!("n{n}"))
                .collect();
            if names.is_empty() {
                names.push(format!("n{}", self.rng.below(nodes)));
            }
            names
        });
        let some_users = |w: &mut Self| {
            let users = USERS.iter().copied().filter(|_| w.rng.percent(60));
            users.collect::<Vec<u32>>()
        };
        let uids = (!update || self.rng.percent(30)).then(|| some_users(self));
        let gids = self.rng.percent(10).then(|| some_users(self));
        let licenses = self.reserved_licenses();
        // Sometimes of licences alone.
        let (names, count) = match &licenses {
            Some(_) if !update && self.rng.percent(40) => (None, None),
            _ => (names, count),
        };
        ReserveSpec {
            name,
            update,
            licenses,
            start,
            end,
            duration,
            nodes: names,
            count,
            partition: (count.is_some() && self.rng.percent(20)).then(|| "debug".to_owned()),
            uids,
            gids,
            maintenance: self.rng.percent(30).then(|| self.rng.percent(60)),
            every,
            ignore_jobs: self.rng.percent(25),
            overlap: self.rng.percent(20),
            ..ReserveSpec::default()
        }
    }

    fn reserved_licenses(&mut self) -> Option<Vec<(String, u32)>> {
        if self.setup.licenses.is_empty() || !self.rng.percent(30) {
            return None;
        }
        let mut kept = Vec::new();
        for (name, total) in self.setup.licenses.clone() {
            if self.rng.percent(60) {
                kept.push((name, 1 + self.rng.below(total.into()) as u32));
            }
        }
        Some(kept)
    }

    fn reservation_name(&mut self) -> String {
        (*self.rng.pick(&NAMES).unwrap_or(&NAMES[0])).to_owned()
    }

    /// The reservation that somebody asks for: mostly one that there is.
    pub(super) fn some_reservation(&mut self) -> String {
        let known: Vec<String> = self.disk.state.reservations.keys().cloned().collect();
        match self.rng.pick(&known) {
            Some(name) if self.rng.percent(85) => name.clone(),
            _ => self.reservation_name(),
        }
    }

    /// A change of the reservation that a job asks for.
    pub(super) fn reservation_change(&mut self) -> JobChange {
        JobChange::Reservation(self.rng.percent(70).then(|| self.some_reservation()))
    }

    /// Whoever was running when a reservation was made with `IGNORE_JOBS` may stay.
    pub(super) fn note_ignored(&mut self, request: &Request, reply: &Reply) {
        let (Request::Reserve(spec), Reply::Reserved(name)) = (request, reply) else {
            return;
        };
        if let Some(ctl) = &self.ctl
            && spec.ignore_jobs
        {
            let running = ctl.replay.jobs.iter().filter(|j| j.holds_resources());
            self.ignored
                .extend(running.map(|j| (j.run(), name.clone())));
        }
    }

    /// What must hold of the reservations when the controller has settled.
    pub(super) fn check_reservations(&mut self) {
        let Some(ctl) = &self.ctl else {
            return;
        };
        // Why a job waits is derived, which only the live state knows.
        let (core, st, now) = (&ctl.core, ctl.core.state(), self.now);
        let grace = core.config().params.over_time;
        if grace > self.over_time {
            // An administrator gave more time to all that runs.
            let running = st.jobs.iter().filter(|j| j.holds_resources());
            self.stretched.extend(running.map(|j| j.run()));
        }
        self.over_time = grace;
        let mut why = None;
        for r in st.reservations.values() {
            let Some(next) = turn(&r.period, now) else {
                why = Some(format!("reservation {} is over and still there", r.name));
                break;
            };
            if core.next_deadline().is_none_or(|alarm| alarm > next) {
                why = Some(format!(
                    "reservation {} turns at {next:?}, the next alarm is at {:?}",
                    r.name,
                    core.next_deadline()
                ));
            }
            if !covers(&r.period, now) {
                continue;
            }
            for job in st.jobs.iter().filter(|j| j.holds_resources()) {
                let own = job.spec.res.reservation.as_deref() == Some(&*r.name);
                // One that is over its limit is being ended by its node.
                let due = job
                    .start
                    .is_some_and(|s| s + job.suspended_for + job.limit + grace <= now);
                // Suspended, or given more time, by an administrator: it runs on later than
                // the reservation was told.
                let stretched = job.suspended.is_some()
                    || job.suspended_for > Span(0)
                    || self.stretched.contains(&job.run());
                let ignored = self.ignored.contains(&(job.run(), r.name.clone()));
                if own || job.ending.is_some() || due || stretched || ignored {
                    continue;
                }
                if let Some(node) = held_on(st, job).find(|n| has(r, n)) {
                    why = Some(format!(
                        "job {} is on {node} of reservation {}, which is on",
                        job.id, r.name
                    ));
                }
            }
        }
        let waiting = |id: JobId| {
            let job = st.jobs.get(id)?;
            (job.end.is_none() && !job.holds_resources()).then_some(job)
        };
        for job in st.jobs.iter().filter_map(|j| waiting(j.id)) {
            let gone = (job.spec.res.reservation.as_deref())
                .is_some_and(|name| !st.reservations.contains_key(name));
            let says = job.reason == Reason::ReservationDeleted;
            let would_be_looked_at = job.reason.is_for_nodes()
                || matches!(job.reason, Reason::None | Reason::Reservation);
            if says && !gone || gone && would_be_looked_at {
                why = Some(format!(
                    "job {} waits with reason {:?} and asks for {:?}",
                    job.id, job.reason, job.spec.res.reservation
                ));
            }
        }
        if let Some(why) = why {
            self.fail(why);
        }
    }
}
