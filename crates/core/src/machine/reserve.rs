//! Keeping nodes for some users, or for maintenance.

use std::collections::BTreeSet;

use super::{Caller, Core, Effect, SHORTEST, Timer};
use crate::cluster::PartitionConfig;
use crate::event::Event;
use crate::ids::{JobId, NodeIdx};
use crate::job::{EndCause, Job, JobState};
use crate::msg::{ApiError, ErrorCode, JobChange, ReserveSpec};
use crate::node_history::{HistoryEntry, ResvSpan};
use crate::reserve::{Period, Reservation};
use crate::sched::Holder;
use crate::time::{Span, Time};

type ReservedNodes = (Vec<String>, Vec<u32>);

fn invalid<T>(why: impl Into<String>) -> Result<T, ApiError> {
    Err(ApiError::new(ErrorCode::Reservation, why))
}

fn normalize_lower(list: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for item in list {
        let lower = item.to_ascii_lowercase();
        if !lower.is_empty() && !out.contains(&lower) {
            out.push(lower);
        }
    }
    out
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
        if let Some(comment) = &spec.comment {
            let cleaned = comment.as_deref().map(str::trim).filter(|s| !s.is_empty());
            if let Some(text) = cleaned
                && (text.len() > 1024 || text.chars().any(char::is_control))
            {
                return invalid("comment is too long or contains control characters");
            }
            new.comment = cleaned.map(str::to_owned);
        }
        if let Some(accounts) = &spec.accounts {
            new.accounts = normalize_lower(accounts);
        }
        if let Some(partitions) = &spec.allowed_partitions {
            let mut out = Vec::new();
            for part in partitions {
                if !self.parts.iter().flatten().any(|p| p.name == *part) {
                    return Err(ErrorCode::InvalidPartition.into());
                }
                if !out.contains(part) {
                    out.push(part.clone());
                }
            }
            new.allowed_partitions = out;
        }
        if let Some(qos) = &spec.qos {
            new.qos = qos
                .as_deref()
                .map(|q| q.trim().to_ascii_lowercase())
                .filter(|q| !q.is_empty());
        }
        if let Some(features) = &spec.features {
            let mut out = Vec::new();
            for feature in features {
                if !feature.is_empty() && !out.contains(feature) {
                    out.push(feature.clone());
                }
            }
            new.features = out;
        }
        new.no_hold_jobs_after = spec.no_hold_jobs_after.unwrap_or(new.no_hold_jobs_after);
        if let Some(purge) = spec.purge_comp {
            if purge.is_some_and(|span| span.0 < 0 || span.is_unlimited()) {
                return invalid("Purge_Comp duration must be non-negative and finite");
            }
            new.purge_comp = purge;
        }
        let has_access = !new.uids.is_empty()
            || !new.gids.is_empty()
            || !new.accounts.is_empty()
            || !new.allowed_partitions.is_empty()
            || new.qos.is_some();
        if !has_access {
            return invalid(
                "say whom it is for: Users, Groups, Accounts, AllowedPartitions or QOS",
            );
        }
        if let Some(licenses) = &spec.licenses {
            new.licenses.clone_from(licenses);
        }
        self.check_licenses(&new)?;
        let prev_nodes = new.nodes.clone();
        if let Some((nodes, core_cnt)) = self.nodes_for(spec, &new)? {
            new.nodes = nodes;
            new.core_cnt = core_cnt;
        } else if spec.update && new.nodes != prev_nodes && new.core_cnt.len() != new.nodes.len() {
            new.core_cnt.clear();
        }
        if new.nodes.is_empty() && new.licenses.is_empty() {
            return invalid("say which nodes: Nodes, NodeCnt or CoreCnt");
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
        let dynamic = self.st.accounts.effective_licenses();
        for (name, count) in &new.licenses {
            let total = self
                .cfg
                .params
                .licenses
                .iter()
                .find(|l| l.0 == *name)
                .map(|l| l.1)
                .or_else(|| dynamic.iter().find(|(k, _)| k == name).map(|(_, c)| *c));
            let others = self.st.reservations.values();
            let others = others.filter(|r| r.name != new.name && r.period.meets(&new.period));
            let taken = others.flat_map(|r| &r.licenses).filter(|l| l.0 == *name);
            let taken = taken.fold(*count, |sum, l| sum.saturating_add(l.1));
            if total.is_none_or(|cap| taken > cap) {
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

    /// Finds the nodes (and optional aligned per-node `CoreCnt=` values) that a reservation is
    /// to have, and checks that nothing is in the way.
    fn nodes_for(
        &self,
        spec: &ReserveSpec,
        new: &Reservation,
    ) -> Result<Option<ReservedNodes>, ApiError> {
        let busy = |why: String| Err(ApiError::new(ErrorCode::ReservationBusy, why));
        let has_features = |node: &str| {
            if new.features.is_empty() {
                return true;
            }
            self.node_ids
                .get(node)
                .and_then(|&idx| self.node_config(idx))
                .is_some_and(|cfg| new.features.iter().all(|f| cfg.features.contains(f)))
        };
        let requested_cores = spec.core_cnt.as_deref();
        if let Some(cores) = requested_cores
            && (cores.is_empty() || cores.contains(&0))
        {
            return invalid("CoreCnt values must be positive");
        }
        if let Some(cores) = requested_cores
            && spec.nodes.is_none()
            && spec.count.is_none()
            && !spec.update
        {
            let part = |p: &&PartitionConfig| spec.partition.as_ref().is_none_or(|n| *n == p.name);
            let Some(part) = self.parts.iter().flatten().find(part) else {
                return Err(ErrorCode::InvalidPartition.into());
            };
            let mut avail_nodes: Vec<(String, u32)> = part
                .nodes
                .iter()
                .filter(|n| has_features(n.as_str()))
                .map(|n| (n.clone(), self.available_cores_for_resv(n, spec, new)))
                .filter(|(_, avail)| *avail > 0)
                .collect();
            avail_nodes.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            let mut chosen: Vec<(String, u32)> = Vec::new();
            if cores.len() == 1 {
                let total = cores[0];
                if let Some((name, _)) = avail_nodes.iter().find(|(_, avail)| *avail >= total) {
                    chosen.push((name.clone(), total));
                } else {
                    let mut left = total;
                    for (name, avail) in &avail_nodes {
                        if left == 0 {
                            break;
                        }
                        let take = left.min(*avail);
                        chosen.push((name.clone(), take));
                        left -= take;
                    }
                    if left > 0 {
                        return busy(format!("only {} cores are free then", total - left));
                    }
                }
            } else {
                let mut used = BTreeSet::new();
                for &want in cores {
                    let Some((name, _)) = avail_nodes
                        .iter()
                        .find(|(n, avail)| !used.contains(n) && *avail >= want)
                    else {
                        return busy("not enough free cores on distinct nodes".into());
                    };
                    used.insert(name.clone());
                    chosen.push((name.clone(), want));
                }
            }
            chosen.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            let (nodes, core_cnt) = chosen.into_iter().unzip();
            return Ok(Some((nodes, core_cnt)));
        }
        if let Some(count) = spec.count.filter(|_| spec.nodes.is_none()) {
            let part = |p: &&PartitionConfig| spec.partition.as_ref().is_none_or(|n| *n == p.name);
            let Some(part) = self.parts.iter().flatten().find(part) else {
                return Err(ErrorCode::InvalidPartition.into());
            };
            let per_node_core = match requested_cores {
                Some([one]) => Some(*one),
                Some(_) => {
                    return invalid(
                        "specify a single CoreCnt value when selecting nodes with NodeCnt",
                    );
                }
                None => None,
            };
            let free = part.nodes.iter().filter(|n| {
                has_features(n.as_str()) && self.in_the_way(n, spec, new, per_node_core).is_none()
            });
            let mut free: Vec<String> = free.cloned().collect();
            if free.len() < count as usize {
                return busy(format!("only {} nodes are free then", free.len()));
            }
            free.truncate(count as usize);
            free.sort_unstable();
            let core_cnt = per_node_core
                .map(|c| vec![c; free.len()])
                .unwrap_or_default();
            return Ok(Some((free, core_cnt)));
        }
        let ordered_names: Vec<String> = if let Some(explicit) = &spec.nodes {
            explicit.clone()
        } else {
            new.nodes.clone()
        };
        let eff_cores: Option<Vec<u32>> = match requested_cores {
            Some(c) => Some(c.to_vec()),
            None if spec.nodes.is_none() && !new.core_cnt.is_empty() => Some(new.core_cnt.clone()),
            None => None,
        };
        if let Some(cores) = eff_cores {
            let mut pairs: Vec<(String, u32)> = Vec::new();
            if cores.len() == 1 && ordered_names.len() > 1 {
                let mut unique = BTreeSet::new();
                for name in &ordered_names {
                    let node = self.node_ids.get(name).copied();
                    if node.is_none_or(|n| self.node_config(n).is_none()) {
                        return Err(ApiError::new(ErrorCode::InvalidNodeName, name.clone()));
                    }
                    if !has_features(name.as_str()) {
                        return Err(ApiError::new(
                            ErrorCode::Feature,
                            format!("{name} lacks required features"),
                        ));
                    }
                    unique.insert(name.clone());
                }
                let mut left = cores[0];
                for name in unique {
                    if left == 0 {
                        break;
                    }
                    let avail = self.available_cores_for_resv(&name, spec, new);
                    let take = left.min(avail);
                    if take > 0 {
                        pairs.push((name, take));
                        left -= take;
                    }
                }
                if left > 0 {
                    return busy(format!(
                        "only {} cores are free across specified nodes",
                        cores[0] - left
                    ));
                }
            } else if cores.len() == ordered_names.len() {
                let mut seen = BTreeSet::new();
                for (name, &want) in ordered_names.iter().zip(&cores) {
                    if !seen.insert(name.clone()) {
                        return invalid("duplicate node names with per-node CoreCnt");
                    }
                    let node = self.node_ids.get(name).copied();
                    if node.is_none_or(|n| self.node_config(n).is_none()) {
                        return Err(ApiError::new(ErrorCode::InvalidNodeName, name.clone()));
                    }
                    if !has_features(name.as_str()) {
                        return Err(ApiError::new(
                            ErrorCode::Feature,
                            format!("{name} lacks required features"),
                        ));
                    }
                    if let Some(why) = self.in_the_way(name, spec, new, Some(want)) {
                        return busy(format!("{name}: {why}"));
                    }
                    pairs.push((name.clone(), want));
                }
            } else {
                return invalid("CoreCnt must be a single total or match the number of Nodes");
            }
            pairs.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            let (nodes, core_cnt) = pairs.into_iter().unzip();
            return Ok(Some((nodes, core_cnt)));
        }
        let names: BTreeSet<&String> = ordered_names.iter().collect();
        for name in &names {
            let node = self.node_ids.get(*name).copied();
            if node.is_none_or(|n| self.node_config(n).is_none()) {
                return Err(ApiError::new(ErrorCode::InvalidNodeName, (*name).clone()));
            }
            if !has_features(name.as_str()) {
                return Err(ApiError::new(
                    ErrorCode::Feature,
                    format!("{name} lacks required features"),
                ));
            }
            if let Some(why) = self.in_the_way(name, spec, new, None) {
                return busy(format!("{name}: {why}"));
            }
        }
        Ok(Some((names.into_iter().cloned().collect(), Vec::new())))
    }

    fn overlapping_reserved_cores(
        &self,
        node: &str,
        node_cores: u32,
        new: &Reservation,
    ) -> (u32, Option<&str>) {
        let mut sum = 0_u32;
        let mut first = None;
        for r in self.st.reservations.values() {
            if r.name == new.name || r.maintenance || !r.period.meets(&new.period) {
                continue;
            }
            if r.nodes.binary_search_by(|n| n.as_str().cmp(node)).is_err() {
                continue;
            }
            if first.is_none() {
                first = Some(r.name.as_str());
            }
            let take = r.reserved_cores_on(node).unwrap_or(node_cores);
            sum = sum.saturating_add(take);
        }
        (sum, first)
    }

    fn held_physical_cores_past(
        &self,
        idx: NodeIdx,
        new: &Reservation,
        threads_per_core: u32,
    ) -> (u32, Option<JobId>) {
        let mut sum = 0_u32;
        let mut first = None;
        for id in self.jobs_on(idx) {
            let Some(job) = self.st.jobs.get(id) else {
                continue;
            };
            let guest = job.alloc.as_ref().is_some_and(|a| a.guest);
            let own = crate::reserve::matches_name(job.spec.res.reservation.as_deref(), &new.name);
            if guest || own || self.expected_end(job) <= new.period.from {
                continue;
            }
            if first.is_none() {
                first = Some(id);
            }
            if let Some(alloc_node) = job
                .alloc
                .as_ref()
                .and_then(|a| a.nodes.iter().find(|n| n.node == idx))
            {
                let phys = if self.cfg.params.select == crate::cluster::SelectBy::Core {
                    alloc_node.cores.len() as u32
                } else {
                    alloc_node.cpus.div_ceil(threads_per_core.max(1))
                };
                sum = sum.saturating_add(phys);
            }
        }
        (sum, first)
    }

    fn available_cores_for_resv(&self, node: &str, spec: &ReserveSpec, new: &Reservation) -> u32 {
        let Some(idx) = self.node_ids.get(node).copied() else {
            return 0;
        };
        let Some(cfg) = self.node_config(idx) else {
            return 0;
        };
        let total = cfg.cores();
        let reserved = if spec.overlap || new.maintenance {
            0
        } else {
            self.overlapping_reserved_cores(node, total, new).0
        };
        let held = if spec.ignore_jobs {
            0
        } else {
            self.held_physical_cores_past(idx, new, u32::from(cfg.threads_per_core))
                .0
        };
        total.saturating_sub(reserved.saturating_add(held))
    }

    /// What is in the way of a reservation on one node.
    fn in_the_way(
        &self,
        node: &str,
        spec: &ReserveSpec,
        new: &Reservation,
        want_cores: Option<u32>,
    ) -> Option<String> {
        let idx = *self.node_ids.get(node)?;
        let cfg = self.node_config(idx)?;
        let total = cfg.cores();
        if let Some(want) = want_cores {
            if want > total {
                return Some(format!("only {total} cores configured"));
            }
            let reserved = if spec.overlap || new.maintenance {
                0
            } else {
                let (sum, blocker) = self.overlapping_reserved_cores(node, total, new);
                if sum.saturating_add(want) > total {
                    return Some(format!("reservation {}", blocker.unwrap_or("other")));
                }
                sum
            };
            if !spec.ignore_jobs {
                let (held, blocker) =
                    self.held_physical_cores_past(idx, new, u32::from(cfg.threads_per_core));
                if held.saturating_add(reserved).saturating_add(want) > total {
                    return blocker.map(|job| format!("job {job} may still be running then"));
                }
            }
            return None;
        }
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
            let own = crate::reserve::matches_name(job.spec.res.reservation.as_deref(), &new.name);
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
            j.holds_resources()
                && crate::reserve::matches_name(j.spec.res.reservation.as_deref(), name)
        };
        if let Some(id) = self.st.jobs.iter().find(inside).map(|j| j.id) {
            let why = format!("job {id} is running in it");
            return Err(ApiError::new(ErrorCode::ReservationBusy, why));
        }
        self.record_reservation_span(name);
        self.emit(Event::Unreserved(name.to_owned()));
        self.rebuild();
        Ok(())
    }

    fn record_reservation_span(&mut self, name: &str) {
        let Some(r) = self.st.reservations.get(name) else {
            return;
        };
        let (start, end) = match r.period.next(self.now) {
            Some((from, until)) if from < self.now => (from, self.now.min(until)),
            Some(_) => return,
            None => (r.period.from, r.period.until),
        };
        if end > start {
            self.effect(Effect::NodeHistory(Box::new(HistoryEntry::Reservation(
                ResvSpan {
                    name: r.name.clone(),
                    start,
                    end,
                    nodes: r.nodes.clone(),
                },
            ))));
        }
    }

    /// Checks that a user's job can use a reservation.
    pub(super) fn may_use_reservation(
        &self,
        who: &Caller,
        name: &str,
        part: &str,
        account: Option<&str>,
        qos: Option<&str>,
    ) -> Result<(), ApiError> {
        let Some(r) = self.st.reservations.get(name) else {
            return invalid(name);
        };
        if self.is_operator(who) {
            return Ok(());
        }
        if !r.allowed_partitions.is_empty() && !r.allowed_partitions.iter().any(|p| p == part) {
            return Err(ApiError::new(ErrorCode::ReservationAccess, name));
        }
        if !r.uids.is_empty() || !r.gids.is_empty() {
            let member = |g: &u32| *g == who.cred.gid || who.cred.groups.contains(g);
            let named = r.uids.contains(&who.cred.uid) || r.gids.iter().any(member);
            if !named {
                return Err(ApiError::new(ErrorCode::ReservationAccess, name));
            }
        }
        if !r.accounts.is_empty() {
            let allowed = account.is_some_and(|acct| {
                let lower = acct.to_ascii_lowercase();
                if self.acct.on
                    && let Some(at) = self.st.accounts.account_assoc(&lower)
                {
                    return self
                        .st
                        .accounts
                        .path(at)
                        .any(|(_, a)| r.accounts.contains(&a.account));
                }
                r.accounts.contains(&lower)
            });
            if !allowed {
                return Err(ApiError::new(ErrorCode::ReservationAccess, name));
            }
        }
        if let Some(req_qos) = &r.qos {
            let allowed = qos.is_some_and(|q| q.eq_ignore_ascii_case(req_qos));
            if !allowed {
                return Err(ApiError::new(ErrorCode::ReservationAccess, name));
            }
        }
        Ok(())
    }

    /// Resolves a single reservation name or comma-separated list (`r_a,r_b`) to the
    /// currently active reservation, or else the one with the earliest upcoming start.
    pub(super) fn resolve_reservation(&self, spec: &str, now: Time) -> Option<&Reservation> {
        let names = crate::reserve::parse_list(spec)?;
        let mut best_upcoming: Option<(Time, &Reservation)> = None;
        for name in names {
            let Some(r) = self.st.reservations.get(name) else {
                continue;
            };
            if r.period.is_on(now) {
                return Some(r);
            }
            if let Some((from, _)) = r.period.next(now)
                && best_upcoming.is_none_or(|(best_from, _)| from < best_from)
            {
                best_upcoming = Some((from, r));
            }
        }
        best_upcoming.map(|(_, r)| r)
    }

    /// Validates that every name in a single reservation or comma-separated list exists and,
    /// when `check_access` is true, permits the caller.
    pub(super) fn check_reservation_list(
        &self,
        who: &Caller,
        spec: &str,
        part: &str,
        account: Option<&str>,
        qos: Option<&str>,
        check_access: bool,
    ) -> Result<(), ApiError> {
        let Some(names) = crate::reserve::parse_list(spec) else {
            return invalid(spec);
        };
        for name in names {
            if check_access {
                self.may_use_reservation(who, name, part, account, qos)?;
            } else if !self.st.reservations.contains_key(name) {
                return invalid(name);
            }
        }
        Ok(())
    }

    /// The time limit of a job that starts now, if its reservation ends before the one it has.
    pub(super) fn cut_to_reservation(&self, job: &Job) -> Option<Span> {
        let name = job.spec.res.reservation.as_ref()?;
        let (_, until) = self
            .resolve_reservation(name, self.now)?
            .period
            .next(self.now)?;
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
        let over: Vec<(String, bool)> = self
            .st
            .reservations
            .values()
            .filter(|r| r.period.next(self.now).is_none())
            .map(|r| (r.name.clone(), r.no_hold_jobs_after))
            .collect();
        let mut purged: Vec<String> = Vec::new();
        let mut next_purge: Option<Time> = None;
        for r in self.st.reservations.values() {
            let Some((from, until)) = r.period.next(self.now) else {
                continue;
            };
            if from > self.now {
                continue;
            }
            let Some(grace) = r.purge_comp else {
                continue;
            };
            let mut has_active = false;
            let mut last_end: Option<Time> = None;
            for job in self.st.jobs.iter() {
                if !crate::reserve::matches_name(
                    job.spec.res.reservation.as_deref(),
                    r.name.as_str(),
                ) {
                    continue;
                }
                if job.end.is_none() {
                    has_active = true;
                    break;
                }
                if let Some(ended) = job.end
                    && ended >= from
                {
                    last_end = Some(last_end.map_or(ended, |prev| prev.max(ended)));
                }
            }
            if !has_active && let Some(ended) = last_end {
                let purge_at = ended + grace;
                if self.now >= purge_at {
                    purged.push(r.name.clone());
                } else if purge_at < until {
                    next_purge = Some(next_purge.map_or(purge_at, |t| t.min(purge_at)));
                }
            }
        }
        let mut release_jobs: Vec<JobId> = Vec::new();
        for (name, no_hold) in &over {
            if *no_hold {
                release_jobs.extend(
                    self.st
                        .jobs
                        .iter()
                        .filter(|j| {
                            j.state == JobState::Pending
                                && j.end.is_none()
                                && crate::reserve::matches_name(
                                    j.spec.res.reservation.as_deref(),
                                    name.as_str(),
                                )
                        })
                        .map(|j| j.id),
                );
            }
        }
        for (name, _) in over {
            self.record_reservation_span(&name);
            self.emit(Event::Unreserved(name));
        }
        for name in purged {
            self.record_reservation_span(&name);
            self.emit(Event::Unreserved(name));
        }
        for &id in &release_jobs {
            self.emit(Event::Changed {
                job: id,
                change: JobChange::Reservation(None),
                parts: None,
            });
        }
        // Nobody keeps a place that they were given under other circumstances.
        self.rebuild();
        for id in release_jobs {
            self.refresh(id);
        }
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
                guest
                    && j.ending.is_none()
                    && !crate::reserve::matches_name(j.spec.res.reservation.as_deref(), name)
            })
        });
        let guests: BTreeSet<JobId> = visited.map(|j| j.id).collect();
        for id in guests {
            if let Some(job) = self.job(id).filter(|j| j.state != JobState::Pending) {
                self.end(&job, EndCause::Yield);
            }
        }
        let turns = self.st.reservations.values();
        let next = turns
            .filter_map(|r| r.period.turn(self.now))
            .chain(next_purge)
            .min();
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
                core_cnt: r.core_cnt.clone(),
            }
        });
        all.collect()
    }

    /// True if no reservation is asked for or at least one named reservation still exists.
    pub(super) fn has_reservation(&self, name: Option<&str>) -> bool {
        name.is_none_or(|n| {
            crate::reserve::parse_list(n).is_some_and(|list| {
                list.iter()
                    .any(|item| self.st.reservations.contains_key(*item))
            })
        })
    }
}
