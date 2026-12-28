//! `modify`.

use std::collections::BTreeSet;

use super::{Editor, Line, PRIVILEGE, Role, apply_qos_settings, effective_count};
use crate::acct::op::{Entity, Filter, Settings};
use crate::acct::{Account, Assoc, Change, ROOT_ASSOC, User};

/// True if `set` says anything about associations.
fn about_assocs(s: &Settings) -> bool {
    s.shares.is_some()
        || s.priority.is_some()
        || s.default_qos.is_some()
        || !s.qos.is_empty()
        || !s.counts.is_empty()
        || !s.tres.is_empty()
        || s.reset_usage
}

/// True if an association below a changed one takes over any of what was changed.
fn takes_over(assoc: &Assoc, s: &Settings) -> bool {
    let inherits_qos = || assoc.qos.iter().all(|q| q.starts_with(['+', '-']));
    s.parent.is_some()
        || !s.qos.is_empty() && inherits_qos()
        || s.default_qos.is_some() && assoc.default_qos.is_none()
        || s.priority.is_some() && assoc.priority.is_none()
        || (s.counts.iter()).any(|(k, _)| k.inherited() && assoc.limits.count(*k).is_none())
        || (s.tres.iter())
            .any(|(k, name, ..)| k.inherited() && assoc.limits.amount(*k, name).is_none())
}

impl Editor<'_> {
    pub(super) fn modify(
        &mut self,
        entity: Entity,
        filter: &Filter,
        settings: &Settings,
    ) -> Result<(), String> {
        self.check_tres(settings)?;
        match entity {
            Entity::Account => self.modify_accounts(filter, settings),
            Entity::User => self.modify_users(filter, settings),
            Entity::Qos => self.modify_qos(filter, settings),
            Entity::Cluster => self.modify_cluster(filter, settings),
            Entity::Coordinator => {
                Err("Coordinators are added and deleted, not modified".to_owned())
            }
            Entity::Resource => self.modify_resources(filter, settings),
        }
    }

    fn modify_accounts(&mut self, filter: &Filter, settings: &Settings) -> Result<(), String> {
        let about_record = settings.description.is_some()
            || settings.organization.is_some()
            || settings.users_are_coords.is_some();
        let about_tree = about_assocs(settings) || settings.parent.is_some();
        let mut reset = BTreeSet::new();
        for name in self.accounts_where(filter) {
            self.may_coordinate(&name)?;
            if about_record && let Some(mut account) = self.db.account(&name).cloned() {
                if let Some(description) = &settings.description {
                    account.description.clone_from(description);
                }
                if let Some(organization) = &settings.organization {
                    account.organization.clone_from(organization);
                }
                account.users_are_coords = settings
                    .users_are_coords
                    .unwrap_or(account.users_are_coords);
                self.emit(Change::PutAccount(name.clone(), account))?;
                self.outcome.names.push(name.clone());
            }
            let Some(id) = self.db.account_assoc(&name) else {
                continue;
            };
            if settings.reset_usage {
                reset.extend(self.subtree(id));
            }
            if about_tree {
                self.change_assoc(id, settings)?;
            }
        }
        self.reset(reset, BTreeSet::new())
    }

    /// Changes one association and reports it with those below that take the change over.
    fn change_assoc(&mut self, id: u32, settings: &Settings) -> Result<(), String> {
        let Some(before) = self.db.assoc(id).cloned() else {
            return Ok(());
        };
        let mut assoc = before.clone();
        let mut parent_before = String::new();
        if assoc.user.is_none() {
            self.parent_of(&assoc.account)
                .unwrap_or_default()
                .clone_into(&mut parent_before);
            if let Some(parent) = &settings.parent {
                // The root account stays at the top.
                if id == ROOT_ASSOC {
                    return Ok(());
                }
                self.reparent(&mut assoc, id, parent)?;
            }
        }
        self.assoc_settings(&mut assoc, settings)?;
        self.within_parent(&assoc, settings)?;
        let line = Line {
            parent: parent_before,
            ..Self::line(&assoc)
        };
        let changed = assoc != before;
        if changed {
            self.emit(Change::PutAssoc(id, assoc))?;
        }
        // `modify` lists what it was about; `load` only what it changed.
        if changed || !self.reconcile {
            self.report(line);
            self.report_below(id, settings);
        }
        Ok(())
    }

    /// Moves the association of an account below another one.
    pub(super) fn reparent(&self, assoc: &mut Assoc, id: u32, parent: &str) -> Result<(), String> {
        let cluster = self.cx.cluster;
        let Some(above) = self.db.account_assoc(parent) else {
            return Err(format!(
                "No parent account '{parent}' on cluster '{cluster}'"
            ));
        };
        if above == assoc.parent {
            return Ok(());
        }
        if self.db.path(above).any(|(at, _)| at == id) {
            let name = &assoc.account;
            return Err(format!(
                "Requested parent account {parent} is a child of {name} on cluster {cluster}. \
                 Please re-parent {parent} before using it as a parent."
            ));
        }
        self.may_coordinate(parent)?;
        assoc.parent = above;
        Ok(())
    }

    /// Adds an association to what was changed, once.
    fn report(&mut self, line: Line) {
        let same = |l: &Line| {
            (&l.account, &l.user, &l.partition) == (&line.account, &line.user, &line.partition)
        };
        if !self.outcome.assocs.iter().any(same) {
            self.outcome.assocs.push(line);
        }
    }

    fn report_below(&mut self, id: u32, settings: &Settings) {
        let children: Vec<u32> = self.db.below(id).collect();
        for child in children {
            let Some(assoc) = self.db.assoc(child) else {
                continue;
            };
            if takes_over(assoc, settings) {
                let line = Self::line(assoc);
                self.report(line);
                self.report_below(child, settings);
            }
        }
    }

    /// `RawUsage=0`.
    fn reset(&mut self, assocs: BTreeSet<u32>, qos: BTreeSet<u32>) -> Result<(), String> {
        if assocs.is_empty() && qos.is_empty() {
            return Ok(());
        }
        self.emit(Change::Reset {
            assocs: assocs.into_iter().collect(),
            qos: qos.into_iter().collect(),
            half_life: self.cx.half_life,
        })
    }

    fn modify_users(&mut self, filter: &Filter, settings: &Settings) -> Result<(), String> {
        let users = self.users_where(filter);
        if settings.default_account.is_some()
            || settings.admin.is_some()
            || settings.new_name.is_some()
        {
            self.change_users(&users, settings)?;
        }
        if !about_assocs(settings) {
            return Ok(());
        }
        let mut reset = BTreeSet::new();
        for id in self.user_assocs_where(&users, filter) {
            let account = self.db.assoc(id).map(|a| a.account.clone());
            self.may_coordinate(&account.unwrap_or_default())?;
            if settings.reset_usage {
                reset.insert(id);
            }
            self.change_assoc(id, settings)?;
        }
        self.reset(reset, BTreeSet::new())
    }

    /// `DefaultAccount`, `AdminLevel` and `NewName` are the user's, not an association's.
    fn change_users(&mut self, users: &[String], settings: &Settings) -> Result<(), String> {
        if settings.admin.is_some() && self.role != Role::Root {
            return Err(PRIVILEGE.to_owned());
        }
        if settings.new_name.is_some() {
            self.admin()?;
            if users.len() > 1 {
                return Err("A new name goes to one user at a time".to_owned());
            }
        }
        for name in users {
            let Some(mut user) = self.db.user(name).cloned() else {
                continue;
            };
            if let Some(account) = &settings.default_account {
                self.may_coordinate(account)?;
                if !self.db.assocs_of(name).any(|(_, a)| a.account == *account) {
                    return Err(format!(
                        "Can't modify because these users aren't associated with new default \
                         account {account}: {name}"
                    ));
                }
                user.default_account = Some(account.clone());
            }
            user.admin = settings.admin.unwrap_or(user.admin);
            match &settings.new_name {
                Some(new) => self.rename(name, new, user)?,
                None => self.emit(Change::PutUser(name.clone(), user))?,
            }
            self.outcome.names.push(name.clone());
        }
        Ok(())
    }

    fn rename(&mut self, old: &str, new: &str, user: User) -> Result<(), String> {
        if self.db.user(new).is_some() {
            return Err(format!("A user {new} exists already"));
        }
        self.emit(Change::PutUser(new.to_owned(), user))?;
        let own: Vec<(u32, Assoc)> = (self.db.assocs_of(old))
            .map(|(id, a)| (id, a.clone()))
            .collect();
        for (id, mut assoc) in own {
            assoc.user = Some(new.to_owned());
            self.emit(Change::PutAssoc(id, assoc))?;
        }
        let coordinated: Vec<(String, Account)> = (self.db.accounts())
            .filter(|(_, a)| a.coordinators.contains(old))
            .map(|(n, a)| (n.to_owned(), a.clone()))
            .collect();
        for (name, mut account) in coordinated {
            account.coordinators.remove(old);
            account.coordinators.insert(new.to_owned());
            self.emit(Change::PutAccount(name, account))?;
        }
        self.emit(Change::DropUser(old.to_owned()))
    }

    fn modify_qos(&mut self, filter: &Filter, settings: &Settings) -> Result<(), String> {
        self.admin()?;
        let mut reset = BTreeSet::new();
        for (id, name) in self.qos_where(filter) {
            let Some(before) = self.db.qos(id).cloned() else {
                continue;
            };
            let mut qos = before.clone();
            apply_qos_settings(&mut qos, settings);
            if qos != before {
                self.emit(Change::PutQos(id, qos))?;
            }
            if settings.reset_usage {
                reset.insert(id);
            }
            self.outcome.names.push(name);
        }
        self.check_preemption()?;
        self.reset(BTreeSet::new(), reset)
    }

    fn modify_cluster(&mut self, filter: &Filter, settings: &Settings) -> Result<(), String> {
        self.admin()?;
        let cluster = self.cx.cluster;
        if self.elsewhere(filter) || filter.names.iter().any(|n| n != cluster) {
            return Ok(());
        }
        if settings.parent.is_some() {
            return Err("The cluster has no parent".to_owned());
        }
        self.change_assoc(ROOT_ASSOC, settings)?;
        if settings.reset_usage {
            let all = self.db.assocs().map(|(id, _)| id).collect();
            self.reset(all, BTreeSet::new())?;
        }
        Ok(())
    }

    fn modify_resources(&mut self, filter: &Filter, settings: &Settings) -> Result<(), String> {
        self.admin()?;
        self.single_cluster_resource(filter)?;
        if settings.new_name.is_some() {
            return Err("Resources cannot be renamed; delete and re-add instead".to_owned());
        }
        let server_type = settings.server_type.as_deref().filter(|s| !s.is_empty());
        Self::check_resource_server_type(server_type)?;
        Self::check_resource_bounds(
            settings.count.flatten().unwrap_or(0),
            settings.allowed.flatten().unwrap_or(100),
        )?;
        let requested_server = settings
            .server
            .as_deref()
            .map(|s| (!s.is_empty()).then_some(s));
        for key in self.resources_where(filter) {
            let Some(before) = self.db.resources().get(&key).cloned() else {
                continue;
            };
            if self.cx.static_licenses.contains(&key) {
                return Err(format!(
                    "Resource '{key}' collides with a static Licenses= entry in slurm.conf"
                ));
            }
            if let Some(wanted_server) = requested_server
                && wanted_server != before.server.as_deref()
            {
                return Err(
                    "Cannot change server of an existing resource; delete and re-add instead"
                        .to_owned(),
                );
            }
            let mut resource = before.clone();
            if let Some(kind) = settings.resource_type {
                resource.kind = kind;
            }
            if let Some(st) = settings.server_type.as_deref() {
                resource.server_type = (!st.is_empty()).then(|| st.to_owned());
            }
            if let Some(description) = &settings.description {
                resource.description.clone_from(description);
            }
            if let Some(count) = settings.count {
                resource.count = count.unwrap_or(0);
            }
            if let Some(allowed) = settings.allowed {
                resource.allowed = allowed.unwrap_or(100);
            }
            Self::check_resource_bounds(resource.count, resource.allowed)?;
            let old_eff = effective_count(before.count, before.allowed);
            let new_eff = effective_count(resource.count, resource.allowed);
            if new_eff < old_eff {
                let peak = (self.cx.peak_reserved_license)(&key);
                if new_eff < peak {
                    return Err(format!(
                        "Cannot lower resource '{key}' effective count to {new_eff} below peak \
                         overlapping reservation demand ({peak})"
                    ));
                }
            }
            let changed = resource != before;
            if changed {
                self.emit(Change::PutResource(key.clone(), resource))?;
            }
            if changed || !self.reconcile {
                self.outcome.names.push(key);
            }
        }
        Ok(())
    }
}
