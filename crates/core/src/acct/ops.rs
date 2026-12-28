//! Deciding what an [`Op`] does: the checks and words of `sacctmgr`, and the changes that
//! record it. Nothing here touches the real database; the changes do that.

mod add;
mod modify;
mod remove;
mod select;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use super::op::{Filter, ListOp, Op, Settings};
use super::{Accounts, Amount, Assoc, Change, Count, Limits, ONE, PreemptMode, Qos, license_key};
use crate::budget::PREFIX as BUDGET_PREFIX;
use crate::ids::JobId;
use crate::time::Span;

/// Maximum configured license seat count accepted in accounting resources.
/// Matches `Pool`'s `ZERO - 1` signed-skyline ceiling in `sched::license`.
pub(super) const MAX_LICENSE_COUNT: u32 = (1 << 31) - 1;

/// Effective license count using the same formula and cap as
/// [`Accounts::effective_licenses`].
pub(super) fn effective_count(count: u32, allowed: u8) -> u32 {
    let effective = (u64::from(count) * u64::from(allowed)) / 100;
    effective.min(u64::from(MAX_LICENSE_COUNT)) as u32
}

/// True if a license name or server component is non-empty, ASCII graphic,
/// and free of delimiters and glob metacharacters.
pub(super) fn valid_license_part(part: &str) -> bool {
    !part.is_empty()
        && part.bytes().all(|b| {
            b.is_ascii_graphic()
                && !matches!(
                    b,
                    b',' | b';' | b'|' | b':' | b'@' | b'=' | b'*' | b'?' | b'[' | b']'
                )
        })
}

/// An association that was added, changed or removed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Line {
    /// The account.
    pub account: String,
    /// The user, if it is one's.
    pub user: String,
    /// The partition, if it is for one.
    pub partition: String,
    /// The parent account, when an account's own association was changed.
    pub parent: String,
}

/// What an operation did, for `sacctmgr` to report.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outcome {
    /// Accounts, users or QOS that were added, changed or removed.
    pub names: Vec<String>,
    /// Associations that were added, changed or removed.
    pub assocs: Vec<Line>,
    /// Users who went because nothing was left of them.
    pub orphans: Vec<String>,
    /// What was passed over, in `sacctmgr`'s words.
    pub notes: Vec<String>,
}

impl Outcome {
    /// True if nothing was changed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.names.is_empty() && self.assocs.is_empty() && self.orphans.is_empty()
    }
}

/// Running jobs charged to any of these associations or QOS, with their association.
pub(crate) type Running<'a> = dyn Fn(&BTreeSet<u32>, &BTreeSet<u32>) -> Vec<(JobId, u32)> + 'a;

/// What the decision needs to know about the cluster.
pub(crate) struct Context<'a> {
    pub(crate) cluster: &'a str,
    pub(crate) half_life: Span,
    /// Whether a resource of this name exists.
    pub(crate) tres: &'a dyn Fn(&str) -> bool,
    pub(crate) running: &'a Running<'a>,
    /// License names configured statically in `slurm.conf` `Licenses=`.
    pub(crate) static_licenses: &'a BTreeSet<String>,
    /// Number of non-DB pools (`params.pools().len()`, including budgets and memory pools).
    pub(crate) static_pools: usize,
    /// Active jobs currently holding the named license key.
    pub(crate) held_license: &'a dyn Fn(&str) -> Vec<JobId>,
    /// Pending (unended, non-holding) jobs requesting the named license key.
    pub(crate) pending_license: &'a dyn Fn(&str) -> Vec<JobId>,
    /// Live reservations referencing the named license key with their reserved counts.
    pub(crate) reserved_license: &'a dyn Fn(&str) -> Vec<(String, u32)>,
    /// Peak overlapping demand from live reservations for the named license key.
    pub(crate) peak_reserved_license: &'a dyn Fn(&str) -> u32,
}

/// Who asks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    /// Root, the user purr runs as, or an `Administrator`.
    Root,
    /// An `Operator`.
    Operator,
    /// Anybody else, who may coordinate some accounts.
    User(Option<String>),
}

const PRIVILEGE: &str = "Your user doesn't have privilege to perform this action";

/// Works through one operation on a copy of the database.
struct Editor<'a> {
    db: Accounts,
    role: Role,
    cx: Context<'a>,
    changes: Vec<Change>,
    outcome: Outcome,
    /// `load`: records that exist are made like the new ones.
    reconcile: bool,
}

impl Accounts {
    /// What `op` would do, asked by `role`: the changes and what to say about them.
    pub(crate) fn evaluate(
        &self,
        op: &Op,
        role: Role,
        cx: Context<'_>,
    ) -> Result<(Vec<Change>, Outcome), String> {
        let mut editor = Editor {
            db: self.clone(),
            role,
            cx,
            changes: Vec::new(),
            outcome: Outcome::default(),
            reconcile: matches!(op, Op::Load { .. }),
        };
        editor.run(op)?;
        Ok((editor.changes, editor.outcome))
    }
}

impl Editor<'_> {
    fn run(&mut self, op: &Op) -> Result<(), String> {
        match op {
            Op::AddAccounts { names, settings } => self.add_accounts(names, settings),
            Op::AddUsers {
                names,
                accounts,
                partitions,
                settings,
            } => self.add_users(names, accounts, partitions, settings),
            Op::AddQos { names, settings } => self.add_qos(names, settings),
            Op::AddCluster(name) => self.add_cluster(name),
            Op::AddCoordinators { accounts, users } => self.add_coordinators(accounts, users),
            Op::Modify {
                entity,
                filter,
                settings,
            } => self.modify(*entity, filter, settings),
            Op::Remove { entity, filter } => self.remove(*entity, filter),
            Op::Load { ops, clean } => self.load(ops, *clean),
            Op::AddResources { names, settings } => self.add_resources(names, settings),
        }
    }

    fn emit(&mut self, change: Change) -> Result<(), String> {
        let moved = match &change {
            Change::PutAssoc(id, new) => (self.db.assoc(*id))
                .filter(|old| old.parent != new.parent)
                .map(|old| (*id, old.parent)),
            Change::PutAccount(..)
            | Change::DropAccount(_)
            | Change::PutUser(..)
            | Change::DropUser(_)
            | Change::DropAssoc(_)
            | Change::PutQos(..)
            | Change::DropQos(_)
            | Change::Used(_)
            | Change::Reset { .. }
            | Change::ResetAll(_)
            | Change::Moved { .. }
            | Change::PutResource(..)
            | Change::DropResource(_) => None,
        };
        self.db.apply(&change)?;
        self.changes.push(change);
        match moved {
            Some((assoc, from)) => self.emit(Change::Moved {
                assoc,
                from,
                half_life: self.cx.half_life,
            }),
            None => Ok(()),
        }
    }

    fn admin(&self) -> Result<(), String> {
        match self.role {
            Role::Root | Role::Operator => Ok(()),
            Role::User(_) => Err(PRIVILEGE.to_owned()),
        }
    }

    /// Rejects resource mutations that target any cluster other than this one.
    fn single_cluster_resource(&self, filter: &Filter) -> Result<(), String> {
        let own = self.cx.cluster;
        if let Some(other) = filter.clusters.iter().find(|c| c.as_str() != own) {
            return Err(format!(
                "purr keeps the resources of its own cluster only, and this is {own} (not {other})"
            ));
        }
        Ok(())
    }

    /// Validates license name/server syntax, reserved prefix, and static collisions.
    fn check_license_key(&self, name: &str, server: Option<&str>) -> Result<String, String> {
        if !valid_license_part(name) {
            return Err(format!("Invalid license resource name '{name}'"));
        }
        if name.starts_with(BUDGET_PREFIX) {
            return Err(format!(
                "names starting with {BUDGET_PREFIX} are reserved and cannot be added as resources"
            ));
        }
        if let Some(server) = server
            && !valid_license_part(server)
        {
            return Err(format!("Invalid license server name '{server}'"));
        }
        let key = license_key(name, server);
        if key.starts_with(BUDGET_PREFIX) {
            return Err(format!(
                "names starting with {BUDGET_PREFIX} are reserved and cannot be added as resources"
            ));
        }
        if self.cx.static_licenses.contains(&key) {
            return Err(format!(
                "Resource '{key}' collides with a static Licenses= entry in slurm.conf"
            ));
        }
        Ok(key)
    }

    /// Validates resource count and cluster allowed percentage bounds.
    fn check_resource_bounds(count: u32, allowed: u8) -> Result<(), String> {
        if count > MAX_LICENSE_COUNT {
            return Err(format!(
                "Resource count {count} exceeds maximum {MAX_LICENSE_COUNT}"
            ));
        }
        if allowed > 100 {
            return Err(format!(
                "PercentAllowed must be between 0 and 100, got {allowed}"
            ));
        }
        Ok(())
    }

    /// Validates optional license server type syntax.
    fn check_resource_server_type(server_type: Option<&str>) -> Result<(), String> {
        if let Some(st) = server_type
            && (st.bytes().any(|b| b == 0 || b.is_ascii_control())
                || st.bytes().any(|b| b.is_ascii_whitespace()))
        {
            return Err(format!("Invalid license server type '{st}'"));
        }
        Ok(())
    }

    /// Checks that the caller may change what hangs below an account.
    fn may_coordinate(&self, account: &str) -> Result<(), String> {
        match &self.role {
            Role::User(Some(name)) if self.db.coordinates(name, account) => Ok(()),
            Role::User(_) => Err(PRIVILEGE.to_owned()),
            Role::Root | Role::Operator => Ok(()),
        }
    }

    fn check_tres(&self, settings: &Settings) -> Result<(), String> {
        match settings
            .tres
            .iter()
            .find(|(_, name, ..)| !(self.cx.tres)(name))
        {
            Some((_, name, ..)) => Err(format!("no TRES known by type {name}")),
            None => Ok(()),
        }
    }

    /// Checks that every QOS named exists.
    fn check_qos_names<'n>(
        &self,
        names: impl IntoIterator<Item = &'n String>,
    ) -> Result<(), String> {
        for name in names {
            if self.db.qos_id(name).is_none() {
                let valid: Vec<&str> = (self.db.all_qos()).map(|(_, q)| q.name.as_str()).collect();
                return Err(format!(
                    "You gave a bad qos '{name}'. Valid QOS's are {}",
                    valid.join(",")
                ));
            }
        }
        Ok(())
    }

    /// Applies what `set` says about an association.
    fn assoc_settings(&self, assoc: &mut Assoc, settings: &Settings) -> Result<(), String> {
        if let Some(shares) = settings.shares {
            assoc.shares = shares.unwrap_or_default();
        }
        if let Some(priority) = settings.priority {
            assoc.priority = priority;
        }
        if let Some(default) = &settings.default_qos {
            if let Some(name) = default
                && self.db.qos_id(name).is_none()
            {
                return Err(format!(
                    "You gave a bad default qos '{name}'.  Use 'list qos' to get complete list."
                ));
            }
            assoc.default_qos.clone_from(default);
        }
        for (op, names) in &settings.qos {
            self.check_qos_names(names)?;
            edit_qos_list(&mut assoc.qos, *op, names);
        }
        limit_settings(&mut assoc.limits, settings);
        Ok(())
    }

    /// Checks that a coordinator does not give more than the accounts above allow.
    fn within_parent(&self, assoc: &Assoc, settings: &Settings) -> Result<(), String> {
        if !matches!(self.role, Role::User(_)) {
            return Ok(());
        }
        let above: Vec<&Assoc> = self.db.path(assoc.parent).map(|(_, a)| a).collect();
        let raised = || "A coordinator may not raise a limit above the parent account".to_owned();
        for (kind, value) in &settings.counts {
            let Some(value) = value else {
                continue;
            };
            let mut bounds = above.iter().filter_map(|a| a.limits.count(*kind));
            let bound = if kind.inherited() {
                bounds.next()
            } else {
                bounds.min()
            };
            // A threshold is a floor, the others are ceilings.
            let floor = *kind == Count::MinPrioThreshold;
            if bound.is_some_and(|b| if floor { *value < b } else { *value > b }) {
                return Err(raised());
            }
        }
        for (kind, tres, _, value) in &settings.tres {
            let Some(value) = value else {
                continue;
            };
            let mut bounds = above.iter().filter_map(|a| a.limits.amount(*kind, tres));
            let bound = if kind.inherited() {
                bounds.next()
            } else {
                bounds.min()
            };
            if *kind != Amount::MinTresPj && bound.is_some_and(|b| *value > b) {
                return Err(raised());
            }
        }
        if let Some(Some(priority)) = settings.priority {
            let parent = self.db.priority(assoc.parent);
            if parent.is_some_and(|p| priority > p) {
                return Err(raised());
            }
        }
        if !settings.qos.is_empty() {
            let allowed = self.db.allowed_qos(assoc.parent);
            let mut would = assoc.qos.clone();
            for (op, names) in &settings.qos {
                edit_qos_list(&mut would, *op, names);
            }
            let given = would.iter().filter(|q| !q.starts_with('-'));
            if given
                .map(|q| q.trim_start_matches('+'))
                .any(|q| !allowed.contains(q))
            {
                return Err("A coordinator may only give QOS that the parent allows".to_owned());
            }
        }
        Ok(())
    }

    /// The line that reports an association.
    fn line(assoc: &Assoc) -> Line {
        Line {
            account: assoc.account.clone(),
            user: assoc.user.clone().unwrap_or_default(),
            partition: assoc.partition.clone().unwrap_or_default(),
            parent: String::new(),
        }
    }

    /// An association and everything below it.
    fn subtree(&self, id: u32) -> Vec<u32> {
        let mut out = vec![id];
        let mut next = 0;
        while let Some(&at) = out.get(next) {
            out.extend(self.db.below(at));
            next += 1;
        }
        out
    }

    /// Refuses to take away what a running job is charged to.
    fn check_free(&self, assocs: &BTreeSet<u32>, qos: &BTreeSet<u32>) -> Result<(), String> {
        let running = (self.cx.running)(assocs, qos);
        if running.is_empty() {
            return Ok(());
        }
        let mut out = "Job(s) active, cancel job(s) before remove".to_owned();
        for (job, id) in running.iter().take(10) {
            let assoc = self.db.assoc(*id);
            let (account, user) = assoc.map_or(("", ""), |a| {
                (&a.account, a.user.as_deref().unwrap_or_default())
            });
            let cluster = self.cx.cluster;
            let _ = write!(
                out,
                "\n  JobID = {job:<10} C = {cluster:<10} A = {account:<10} U = {user:<9}"
            );
        }
        Err(out)
    }

    /// Every QOS named in a `Preempt` list exists, and none may preempt itself by way of
    /// others.
    fn check_preemption(&self) -> Result<(), String> {
        let lists: BTreeMap<&str, &BTreeSet<String>> = (self.db.all_qos())
            .map(|(_, q)| (q.name.as_str(), &q.preempt))
            .collect();
        self.check_qos_names(lists.values().flat_map(|l| l.iter()))?;
        if lists.keys().any(|name| reaches(&lists, name, name)) {
            return Err("QOS Preemption loop detected".to_owned());
        }
        Ok(())
    }
}

/// Applies what `set` says about a QOS.
fn apply_qos_settings(qos: &mut Qos, settings: &Settings) {
    if let Some(description) = &settings.description {
        qos.description.clone_from(description);
    }
    if let Some(priority) = settings.priority {
        qos.priority = priority.unwrap_or(0);
    }
    for (op, mask) in &settings.flags {
        match op {
            ListOp::Set => qos.flags.0 = *mask,
            ListOp::Add => qos.flags.0 |= mask,
            ListOp::Remove => qos.flags.0 &= !mask,
        }
    }
    if let Some(factor) = settings.usage_factor {
        qos.usage_factor = factor.unwrap_or(ONE);
    }
    if let Some(threshold) = settings.usage_threshold {
        qos.usage_threshold = threshold;
    }
    if let Some(factor) = settings.limit_factor {
        qos.limit_factor = factor;
    }
    if let Some(grace) = settings.grace_secs {
        qos.grace_secs = grace.unwrap_or(0);
    }
    if let Some(mode) = settings.preempt_mode {
        qos.preempt_mode = mode.unwrap_or_else(PreemptMode::default);
    }
    if let Some(exempt) = settings.preempt_exempt_secs {
        qos.preempt_exempt_secs = exempt;
    }
    for (op, names) in &settings.preempt {
        match op {
            ListOp::Set => qos.preempt = names.iter().cloned().collect(),
            ListOp::Add => qos.preempt.extend(names.iter().cloned()),
            ListOp::Remove => qos.preempt.retain(|q| !names.contains(q)),
        }
    }
    limit_settings(&mut qos.limits, settings);
}

/// Whether the QOS `a` preempts `b`, directly or through others.
fn reaches(lists: &BTreeMap<&str, &BTreeSet<String>>, a: &str, b: &str) -> bool {
    let mut seen = BTreeSet::new();
    let mut next = vec![a];
    while let Some(name) = next.pop() {
        for other in lists.get(name).into_iter().flat_map(|l| l.iter()) {
            if other == b {
                return true;
            }
            if seen.insert(other.as_str()) {
                next.push(other);
            }
        }
    }
    false
}

/// `QOS=`, `QOS+=` and `QOS-=` on the list of an association. A list of names is changed in
/// place; one that takes over the parent's notes what to add to it and take from it. A list
/// that becomes empty takes over the parent's again.
fn edit_qos_list(list: &mut Vec<String>, op: ListOp, names: &[String]) {
    if op == ListOp::Set {
        *list = names.to_vec();
        return;
    }
    let own = list.iter().any(|q| !q.starts_with(['+', '-']));
    for name in names {
        list.retain(|q| q.trim_start_matches(['+', '-']) != name);
        match (own, op) {
            (true, ListOp::Add) => list.push(name.clone()),
            (true, _) => {}
            (false, ListOp::Add) => list.push(format!("+{name}")),
            (false, _) => list.push(format!("-{name}")),
        }
    }
}

/// The limits that `set` names.
fn limit_settings(limits: &mut Limits, settings: &Settings) {
    for (kind, value) in &settings.counts {
        limits.set_count(*kind, *value);
    }
    for (kind, tres, op, value) in &settings.tres {
        let now = limits.amount(*kind, tres).unwrap_or(0);
        let value = value.map(|v| match op {
            ListOp::Set => v,
            ListOp::Add => now.saturating_add(v),
            ListOp::Remove => now.saturating_sub(v),
        });
        limits.set_amount(*kind, tres, value);
    }
}

#[cfg(test)]
mod tests;
