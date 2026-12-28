//! `add`, which `load` uses too: there, what exists already is made like the new record.

use super::{Editor, Role, apply_qos_settings, effective_count};
use crate::acct::op::{Op, Settings};
use crate::acct::{Account, Assoc, Change, Qos, ROOT, ROOT_ASSOC, Resource, ResourceType, User};

impl Editor<'_> {
    pub(super) fn add_accounts(
        &mut self,
        names: &[String],
        settings: &Settings,
    ) -> Result<(), String> {
        if names.is_empty() {
            return Err("Need name of account to add.".to_owned());
        }
        self.check_tres(settings)?;
        let cluster = self.cx.cluster;
        let parent = settings.parent.as_deref().unwrap_or(ROOT);
        let Some(above) = self.db.account_assoc(parent) else {
            return Err(format!(
                "No parent account '{parent}' on cluster '{cluster}'"
            ));
        };
        self.may_coordinate(parent)?;
        for name in names {
            let existing = self.db.account_assoc(name);
            if existing.is_some() && !self.reconcile {
                let note = format!("Already existing account {name} on cluster {cluster}");
                self.outcome.notes.push(note);
                continue;
            }
            let mut account = self.db.account(name).cloned().unwrap_or_else(|| Account {
                description: name.clone(),
                organization: if parent == ROOT { name } else { parent }.to_owned(),
                ..Account::default()
            });
            if let Some(description) = &settings.description {
                account.description.clone_from(description);
            }
            if let Some(organization) = &settings.organization {
                account.organization.clone_from(organization);
            }
            account.users_are_coords = settings
                .users_are_coords
                .unwrap_or(account.users_are_coords);
            let mut changed = self.db.account(name) != Some(&account);
            if changed {
                self.emit(Change::PutAccount(name.clone(), account))?;
            }
            changed |= self.put_under(existing, settings, above, || Assoc {
                account: name.clone(),
                parent: above,
                ..Assoc::default()
            })?;
            if changed {
                self.outcome.names.push(name.clone());
            }
        }
        Ok(())
    }

    /// Adds an association, or with `load` changes the one there is. True if anything
    /// changed. The root association never gets another parent.
    fn put_under(
        &mut self,
        existing: Option<u32>,
        settings: &Settings,
        above: u32,
        new: impl FnOnce() -> Assoc,
    ) -> Result<bool, String> {
        let before = existing.and_then(|id| self.db.assoc(id).cloned());
        let mut assoc = before.clone().unwrap_or_else(new);
        let id = existing.unwrap_or_else(|| self.db.next_assoc());
        if assoc.user.is_none() && id != ROOT_ASSOC && settings.parent.is_some() {
            if self.db.path(above).any(|(at, _)| at == id) {
                return Err(format!("{} cannot be its own parent", assoc.account));
            }
            assoc.parent = above;
        }
        self.assoc_settings(&mut assoc, settings)?;
        self.within_parent(&assoc, settings)?;
        if before.as_ref() == Some(&assoc) {
            return Ok(false);
        }
        self.outcome.assocs.push(Self::line(&assoc));
        self.emit(Change::PutAssoc(id, assoc))?;
        Ok(true)
    }

    pub(super) fn add_users(
        &mut self,
        names: &[String],
        accounts: &[String],
        partitions: &[String],
        settings: &Settings,
    ) -> Result<(), String> {
        if names.is_empty() {
            return Err("Need name of user to add.".to_owned());
        }
        self.check_tres(settings)?;
        if settings.admin.is_some() && self.role != Role::Root {
            return Err(super::PRIVILEGE.to_owned());
        }
        // Without `account=` the default account is the account.
        let wanted: Vec<&String> = if accounts.is_empty() {
            settings.default_account.iter().collect()
        } else {
            accounts.iter().collect()
        };
        if wanted.is_empty() {
            return Err("Need name of account or wckey to add.".to_owned());
        }
        let mut into = Vec::new();
        for account in wanted {
            if let Some(id) = self.db.account_assoc(account) {
                self.may_coordinate(account)?;
                into.push((account.clone(), id));
            } else {
                let cluster = self.cx.cluster;
                let note = format!("No account {account} on cluster {cluster}, skipping.");
                self.outcome.notes.push(note);
            }
        }
        if into.is_empty() {
            return Ok(());
        }
        let partitions: Vec<Option<&String>> = if partitions.is_empty() {
            vec![None]
        } else {
            partitions.iter().map(Some).collect()
        };
        for name in names {
            self.add_user(name, &into, &partitions, settings)?;
        }
        Ok(())
    }

    /// One user in each of the accounts, for each of the partitions.
    fn add_user(
        &mut self,
        name: &str,
        into: &[(String, u32)],
        partitions: &[Option<&String>],
        settings: &Settings,
    ) -> Result<(), String> {
        let before = self.db.user(name).cloned();
        let new = before.is_none();
        let mut user = before.clone().unwrap_or_else(User::default);
        if let Some(admin) = settings.admin {
            user.admin = admin;
        }
        for (account, above) in into {
            for partition in partitions {
                let slot = partition.map_or("", |p| p.as_str());
                let existing = self.db.find(account, name, slot);
                if existing.is_some() && !self.reconcile {
                    continue;
                }
                self.put_under(existing, settings, *above, || Assoc {
                    account: account.clone(),
                    user: Some(name.to_owned()),
                    partition: partition.cloned(),
                    parent: *above,
                    ..Assoc::default()
                })?;
            }
        }
        if let Some(account) = &settings.default_account {
            let there = self.db.assocs_of(name).any(|(_, a)| a.account == *account);
            // A file may name the default account before the line that adds the user to it.
            if !there && !self.reconcile {
                return Err(format!("User {name} is not in account {account}"));
            }
            user.default_account = Some(account.clone());
        } else if user.default_account.is_none() {
            user.default_account = into.first().map(|(a, _)| a.clone());
        }
        if before.as_ref() != Some(&user) {
            self.emit(Change::PutUser(name.to_owned(), user))?;
        }
        if new {
            self.outcome.names.push(name.to_owned());
        }
        Ok(())
    }

    pub(super) fn add_qos(&mut self, names: &[String], settings: &Settings) -> Result<(), String> {
        self.admin()?;
        if names.is_empty() {
            return Err("Need name of qos to add.".to_owned());
        }
        self.check_tres(settings)?;
        for name in names {
            let existing = self.db.qos_id(name);
            if existing.is_some() && !self.reconcile {
                continue;
            }
            let id = existing.unwrap_or_else(|| self.db.next_qos());
            let mut qos = (self.db.qos(id).cloned()).unwrap_or_else(|| Qos::new(name));
            apply_qos_settings(&mut qos, settings);
            if self.db.qos(id) != Some(&qos) {
                self.emit(Change::PutQos(id, qos))?;
                self.outcome.names.push(name.clone());
            }
        }
        // A file may name a QOS in `Preempt` before the line that adds it.
        if self.reconcile {
            return Ok(());
        }
        self.check_preemption()
    }

    pub(super) fn add_cluster(&mut self, name: &str) -> Result<(), String> {
        self.admin()?;
        let own = self.cx.cluster;
        if name != own {
            return Err(format!(
                "purr keeps the accounts of its own cluster only, and this is {own}"
            ));
        }
        let note = format!("This cluster {name} already exists.  Not adding.");
        self.outcome.notes.push(note);
        Ok(())
    }

    pub(super) fn add_coordinators(
        &mut self,
        accounts: &[String],
        users: &[String],
    ) -> Result<(), String> {
        let missing =
            |what: &str, name: &String| format!("You specified a non-existent {what} '{name}'.");
        let no_account = accounts.iter().filter(|a| self.db.account(a).is_none());
        let no_user = users.iter().filter(|u| self.db.user(u).is_none());
        let wrong: Vec<String> = no_account
            .map(|a| missing("account", a))
            .chain(no_user.map(|u| missing("user", u)))
            .collect();
        if !wrong.is_empty() {
            return Err(wrong.join("\n "));
        }
        for name in accounts {
            self.may_coordinate(name)?;
            let Some(mut account) = self.db.account(name).cloned() else {
                continue;
            };
            let before = account.coordinators.len();
            account.coordinators.extend(users.iter().cloned());
            if account.coordinators.len() != before {
                self.emit(Change::PutAccount(name.clone(), account))?;
                self.outcome.names.push(name.clone());
            }
        }
        Ok(())
    }

    pub(super) fn add_resources(
        &mut self,
        names: &[String],
        settings: &Settings,
    ) -> Result<(), String> {
        self.admin()?;
        if names.is_empty() {
            return Err("Need name of resource to add.".to_owned());
        }
        if settings.new_name.is_some() {
            return Err("NewName is not valid when adding resources".to_owned());
        }
        let server = settings.server.as_deref().filter(|s| !s.is_empty());
        let server_type = settings.server_type.as_deref().filter(|s| !s.is_empty());
        Self::check_resource_server_type(server_type)?;
        let default_count = settings.count.flatten().unwrap_or(0);
        let default_allowed = settings.allowed.flatten().unwrap_or(100);
        Self::check_resource_bounds(default_count, default_allowed)?;
        let cluster = self.cx.cluster;
        for name in names {
            let key = self.check_license_key(name, server)?;
            let existing = self.db.resources().get(&key).cloned();
            if existing.is_some() && !self.reconcile {
                let note = format!("Already existing resource {key} on cluster {cluster}");
                self.outcome.notes.push(note);
                continue;
            }
            if existing.is_none() {
                let total_pools = self
                    .cx
                    .static_pools
                    .saturating_add(self.db.resources().len())
                    .saturating_add(1);
                if total_pools > usize::from(u16::MAX) {
                    return Err(format!("Too many license pools: limit is {}", u16::MAX));
                }
            }
            let mut resource = existing.clone().unwrap_or_else(|| Resource {
                kind: ResourceType::License,
                name: name.clone(),
                server: server.map(str::to_owned),
                server_type: server_type.map(str::to_owned),
                description: name.clone(),
                count: default_count,
                allowed: default_allowed,
            });
            if let Some(kind) = settings.resource_type {
                resource.kind = kind;
            }
            if existing.is_some() {
                if let Some(st) = settings.server_type.as_deref() {
                    resource.server_type = (!st.is_empty()).then(|| st.to_owned());
                }
                if let Some(c) = settings.count {
                    resource.count = c.unwrap_or(0);
                }
                if let Some(a) = settings.allowed {
                    resource.allowed = a.unwrap_or(100);
                }
            }
            if let Some(description) = &settings.description {
                resource.description.clone_from(description);
            }
            Self::check_resource_bounds(resource.count, resource.allowed)?;
            if existing.is_some() {
                let new_eff = effective_count(resource.count, resource.allowed);
                let peak = (self.cx.peak_reserved_license)(&key);
                if new_eff < peak {
                    return Err(format!(
                        "Cannot lower resource '{key}' effective count to {new_eff} below peak \
                         overlapping reservation demand ({peak})"
                    ));
                }
            }
            if existing.as_ref() != Some(&resource) {
                self.emit(Change::PutResource(key.clone(), resource))?;
                self.outcome.names.push(key);
            }
        }
        Ok(())
    }

    /// `load`: the additions of a file in their order, then what had to wait for all of them.
    pub(super) fn load(&mut self, ops: &[Op], clean: bool) -> Result<(), String> {
        if self.role != Role::Root && self.role != Role::Operator {
            return Err(super::PRIVILEGE.to_owned());
        }
        if clean {
            self.remove_everything()?;
        }
        for op in ops {
            if matches!(op, Op::Load { .. } | Op::Remove { .. }) {
                return Err("A file only adds and sets".to_owned());
            }
            self.run(op)?;
        }
        self.check_preemption()?;
        // A default account that the file does not put its user into is replaced.
        let lost: Vec<(String, User)> = (self.db.users())
            .filter_map(|(name, user)| {
                let wanted = user.default_account.as_deref()?;
                let mut own = self.db.assocs_of(name).map(|(_, a)| a.account.clone());
                let first = own.next()?;
                let there = first == wanted || own.any(|a| a == wanted);
                (!there).then(|| {
                    let user = User {
                        default_account: Some(first),
                        ..user.clone()
                    };
                    (name.to_owned(), user)
                })
            })
            .collect();
        for (name, user) in lost {
            self.emit(Change::PutUser(name, user))?;
        }
        Ok(())
    }
}
