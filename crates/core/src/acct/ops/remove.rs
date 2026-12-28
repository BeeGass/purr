//! `delete`. What running jobs are charged to stays, and so does a user's default account as
//! long as they have another.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use super::{Editor, Line, PRIVILEGE, Role};
use crate::acct::op::{Entity, Filter};
use crate::acct::{Account, Assoc, Change, NORMAL, NORMAL_QOS, Qos, ROOT, ROOT_ASSOC, User};

impl Editor<'_> {
    pub(super) fn remove(&mut self, entity: Entity, filter: &Filter) -> Result<(), String> {
        if filter.is_empty() {
            return Err("Nothing is named to be deleted".to_owned());
        }
        match entity {
            Entity::Account => self.remove_accounts(filter),
            Entity::User => self.remove_users(filter),
            Entity::Qos => self.remove_qos(filter),
            Entity::Cluster => self.remove_cluster(filter),
            Entity::Coordinator => self.remove_coordinators(filter),
            Entity::Resource => self.remove_resources(filter),
        }
    }

    fn remove_accounts(&mut self, filter: &Filter) -> Result<(), String> {
        let names = self.accounts_where(filter);
        if names.iter().any(|n| n == ROOT) {
            return Err("You are not allowed to remove the root account.\n \
                        Use remove cluster instead."
                .to_owned());
        }
        let mut gone = BTreeSet::new();
        for name in &names {
            let parent = self.parent_of(name).unwrap_or(ROOT).to_owned();
            self.may_coordinate(&parent)?;
            if let Some(id) = self.db.account_assoc(name) {
                gone.extend(self.subtree(id));
            }
        }
        self.check_free(&gone, &BTreeSet::new())?;
        self.check_defaults(
            &gone,
            "Please either remove the accounts listed above from list and resubmit,\n \
             or change these users' default accounts to remove the account(s).",
        )?;
        self.drop_assocs(&gone)?;
        for name in names {
            self.emit(Change::DropAccount(name.clone()))?;
            self.outcome.names.push(name);
        }
        self.forget_defaults()
    }

    /// Refuses to take a user's default account away while other accounts are left to them.
    fn check_defaults(&self, gone: &BTreeSet<u32>, advice: &str) -> Result<(), String> {
        let cluster = self.cx.cluster;
        let mut stuck = String::new();
        for (name, user) in self.db.users() {
            let Some(default) = &user.default_account else {
                continue;
            };
            let own: Vec<(u32, &Assoc)> = self.db.assocs_of(name).collect();
            let in_default = |taken: bool| {
                (own.iter()).any(|(id, a)| a.account == *default && gone.contains(id) == taken)
            };
            let stays = own.iter().any(|(id, _)| !gone.contains(id));
            if in_default(true) && !in_default(false) && stays {
                let _ = write!(
                    stuck,
                    "\n  C = {cluster:<15} A = {default:<10} U = {name:<9}"
                );
            }
        }
        if stuck.is_empty() {
            return Ok(());
        }
        Err(format!(
            "You can not remove the default account of a user{stuck}\n {advice}"
        ))
    }

    /// Drops associations, those furthest down first.
    fn drop_assocs(&mut self, gone: &BTreeSet<u32>) -> Result<(), String> {
        let mut by_depth: Vec<(usize, u32)> = (gone.iter())
            .map(|&id| (self.db.path(id).count(), id))
            .collect();
        by_depth.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        for (_, id) in by_depth {
            if let Some(assoc) = self.db.assoc(id) {
                let line = Self::line(assoc);
                self.outcome.assocs.push(line);
                self.emit(Change::DropAssoc(id))?;
            }
        }
        Ok(())
    }

    /// A default account that a user is no longer in is no default.
    fn forget_defaults(&mut self) -> Result<(), String> {
        let lost: Vec<(String, User)> = (self.db.users())
            .filter(|(name, user)| {
                let default = user.default_account.as_deref();
                default.is_some_and(|d| !self.db.assocs_of(name).any(|(_, a)| a.account == d))
            })
            .map(|(name, user)| {
                let user = User {
                    default_account: None,
                    ..user.clone()
                };
                (name.to_owned(), user)
            })
            .collect();
        for (name, user) in lost {
            self.emit(Change::PutUser(name, user))?;
        }
        Ok(())
    }

    fn remove_users(&mut self, filter: &Filter) -> Result<(), String> {
        let whole = filter.accounts.is_empty() && filter.partitions.is_empty();
        let users = self.users_where(filter);
        let gone: BTreeSet<u32> = self.user_assocs_where(&users, filter).into_iter().collect();
        for &id in &gone {
            let account = self.db.assoc(id).map(|a| a.account.clone());
            self.may_coordinate(&account.unwrap_or_default())?;
        }
        if gone.is_empty() && !users.is_empty() {
            self.admin()?;
        }
        self.check_free(&gone, &BTreeSet::new())?;
        self.check_defaults(
            &gone,
            "You must change the default account of these users or remove the users \
             completely from the affected clusters to allow these changes.",
        )?;
        self.drop_assocs(&gone)?;
        for name in users {
            let left = self.db.assocs_of(&name).next().is_some();
            if whole {
                self.drop_user(&name)?;
                self.outcome.names.push(name);
            } else if !left {
                self.drop_user(&name)?;
                self.outcome.orphans.push(name);
            }
        }
        Ok(())
    }

    fn drop_user(&mut self, name: &str) -> Result<(), String> {
        let coordinated: Vec<(String, Account)> = (self.db.accounts())
            .filter(|(_, a)| a.coordinators.contains(name))
            .map(|(n, a)| (n.to_owned(), a.clone()))
            .collect();
        for (account, mut record) in coordinated {
            record.coordinators.remove(name);
            self.emit(Change::PutAccount(account, record))?;
        }
        self.emit(Change::DropUser(name.to_owned()))
    }

    fn remove_qos(&mut self, filter: &Filter) -> Result<(), String> {
        self.admin()?;
        let chosen = self.qos_where(filter);
        if chosen.iter().any(|(id, _)| *id == NORMAL_QOS) {
            return Err(format!(
                "The QOS {NORMAL} is where jobs go by default and cannot be removed"
            ));
        }
        let ids: BTreeSet<u32> = chosen.iter().map(|(id, _)| *id).collect();
        let names: BTreeSet<&str> = chosen.iter().map(|(_, n)| n.as_str()).collect();
        let cluster = self.cx.cluster;
        let mut defaults = String::new();
        for (_, a) in self.db.assocs() {
            if let Some(qos) = a.default_qos.as_deref().filter(|q| names.contains(q)) {
                let account = &a.account;
                let _ = write!(
                    defaults,
                    "\n  DefQOS = {qos:<10} C = {cluster:<10} A = {account:<20}"
                );
                if let Some(user) = &a.user {
                    let _ = write!(defaults, " U = {user:<9}");
                }
            }
        }
        if !defaults.is_empty() {
            return Err(format!(
                "Associations listed below have these as their Default QOS.{defaults}\n \
                 Please either remove the qos' listed above from list and resubmit,\n \
                 or change the default qos to remove the qos."
            ));
        }
        self.check_free(&BTreeSet::new(), &ids)?;
        let named = |q: &String| names.contains(q.trim_start_matches(['+', '-']));
        let holders: Vec<(u32, Assoc)> = (self.db.assocs())
            .filter(|(_, a)| a.qos.iter().any(named))
            .map(|(id, a)| (id, a.clone()))
            .collect();
        for (id, mut assoc) in holders {
            assoc.qos.retain(|q| !named(q));
            self.emit(Change::PutAssoc(id, assoc))?;
        }
        let preempting: Vec<(u32, Qos)> = (self.db.all_qos())
            .filter(|(_, q)| q.preempt.iter().any(named))
            .map(|(id, q)| (id, q.clone()))
            .collect();
        for (id, mut qos) in preempting {
            qos.preempt.retain(|q| !named(q));
            self.emit(Change::PutQos(id, qos))?;
        }
        for (id, name) in chosen {
            self.emit(Change::DropQos(id))?;
            self.outcome.names.push(name);
        }
        Ok(())
    }

    fn remove_cluster(&mut self, filter: &Filter) -> Result<(), String> {
        self.admin()?;
        let cluster = self.cx.cluster;
        if !filter.names.iter().any(|n| n == cluster) {
            return Ok(());
        }
        self.remove_everything()?;
        self.outcome.names.push(cluster.to_owned());
        Ok(())
    }

    /// Takes away every account and user but root's, and what was set on the root.
    /// Cluster resources (dynamic database licenses) are intentionally preserved and
    /// must be deleted explicitly with `delete resource`.
    pub(super) fn remove_everything(&mut self) -> Result<(), String> {
        if self.role != Role::Root && self.role != Role::Operator {
            return Err(PRIVILEGE.to_owned());
        }
        let of_root = self.db.find(ROOT, ROOT, "");
        let gone: BTreeSet<u32> = (self.db.assocs().map(|(id, _)| id))
            .filter(|&id| id != ROOT_ASSOC && Some(id) != of_root)
            .collect();
        self.check_free(&gone, &BTreeSet::new())?;
        self.drop_assocs(&gone)?;
        let users: Vec<String> = (self.db.users())
            .map(|(n, _)| n.to_owned())
            .filter(|n| n != ROOT)
            .collect();
        for name in users {
            self.drop_user(&name)?;
        }
        let accounts: Vec<String> = (self.db.accounts())
            .map(|(n, _)| n.to_owned())
            .filter(|n| n != ROOT)
            .collect();
        for name in accounts {
            self.emit(Change::DropAccount(name))?;
        }
        if let Some(root) = self.db.assoc(ROOT_ASSOC) {
            let fresh = Assoc {
                account: ROOT.to_owned(),
                qos: vec![NORMAL.to_owned()],
                ..Assoc::default()
            };
            if *root != fresh {
                self.emit(Change::PutAssoc(ROOT_ASSOC, fresh))?;
            }
        }
        self.outcome.assocs.clear();
        Ok(())
    }

    fn remove_coordinators(&mut self, filter: &Filter) -> Result<(), String> {
        let wanted: Vec<&String> = filter.names.iter().chain(&filter.users).collect();
        let among = |n: &String| wanted.is_empty() || wanted.contains(&n);
        let records: Vec<(String, Account)> = (self.db.accounts())
            .filter(|(n, a)| {
                (filter.accounts.is_empty() || filter.accounts.iter().any(|w| w == n))
                    && a.coordinators.iter().any(among)
            })
            .map(|(n, a)| (n.to_owned(), a.clone()))
            .collect();
        for (name, mut account) in records {
            self.may_coordinate(&name)?;
            let removed: Vec<String> = (account.coordinators.iter())
                .filter(|u| among(u))
                .cloned()
                .collect();
            account.coordinators.retain(|u| !among(u));
            self.emit(Change::PutAccount(name.clone(), account))?;
            for user in removed {
                self.outcome.assocs.push(Line {
                    account: name.clone(),
                    user,
                    ..Line::default()
                });
            }
        }
        Ok(())
    }

    fn remove_resources(&mut self, filter: &Filter) -> Result<(), String> {
        self.admin()?;
        self.single_cluster_resource(filter)?;
        let chosen = self.resources_where(filter);
        for key in &chosen {
            let held = (self.cx.held_license)(key);
            if !held.is_empty() {
                let mut out = "Job(s) active, cancel job(s) before remove".to_owned();
                for job in held.iter().take(10) {
                    let _ = write!(out, "\n  JobID = {job:<10} Resource = {key}");
                }
                return Err(out);
            }
            let reserved = (self.cx.reserved_license)(key);
            if !reserved.is_empty() {
                let names: Vec<String> = reserved
                    .iter()
                    .take(10)
                    .map(|(name, count)| format!("{name}:{count}"))
                    .collect();
                return Err(format!(
                    "Resource '{key}' is referenced by reservation(s): {}",
                    names.join(", ")
                ));
            }
            let pending = (self.cx.pending_license)(key);
            if !pending.is_empty() {
                let ids: Vec<String> = pending.iter().take(10).map(ToString::to_string).collect();
                return Err(format!(
                    "Resource '{key}' is requested by pending job(s): {}",
                    ids.join(", ")
                ));
            }
        }
        for key in chosen {
            self.emit(Change::DropResource(key.clone()))?;
            self.outcome.names.push(key);
        }
        Ok(())
    }
}
