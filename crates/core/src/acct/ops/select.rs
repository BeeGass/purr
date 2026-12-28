//! What the conditions after `where` name.

use super::Editor;
use crate::acct::op::Filter;

/// True if there is no condition, or the value meets one.
fn among(wanted: &[String], value: &str) -> bool {
    wanted.is_empty() || wanted.iter().any(|w| w == value)
}

impl Editor<'_> {
    /// True if the conditions on clusters leave out this one.
    pub(super) fn elsewhere(&self, filter: &Filter) -> bool {
        !among(&filter.clusters, self.cx.cluster)
    }

    /// The account above an account.
    pub(super) fn parent_of(&self, account: &str) -> Option<&str> {
        let id = self.db.account_assoc(account)?;
        let above = self.db.assoc(id)?.parent;
        self.db.assoc(above).map(|a| a.account.as_str())
    }

    /// The accounts that the conditions name.
    pub(super) fn accounts_where(&self, filter: &Filter) -> Vec<String> {
        if self.elsewhere(filter) {
            return Vec::new();
        }
        let named: Vec<String> = filter
            .names
            .iter()
            .chain(&filter.accounts)
            .cloned()
            .collect();
        let meets = |name: &str| {
            let Some(account) = self.db.account(name) else {
                return false;
            };
            among(&named, name)
                && among(&filter.descriptions, &account.description)
                && among(&filter.organizations, &account.organization)
                && (filter.parents.is_empty()
                    || self
                        .parent_of(name)
                        .is_some_and(|p| among(&filter.parents, p)))
        };
        let all = self.db.accounts().map(|(n, _)| n);
        all.filter(|n| meets(n)).map(str::to_owned).collect()
    }

    /// The users that the conditions name, those who only have associations in the accounts
    /// or partitions asked for.
    pub(super) fn users_where(&self, filter: &Filter) -> Vec<String> {
        if self.elsewhere(filter) {
            return Vec::new();
        }
        let named: Vec<String> = filter.names.iter().chain(&filter.users).cloned().collect();
        let meets = |name: &str| {
            let Some(user) = self.db.user(name) else {
                return false;
            };
            let default = user.default_account.as_deref().unwrap_or_default();
            let there = filter.accounts.is_empty() && filter.partitions.is_empty()
                || !self
                    .user_assocs_where(&[name.to_owned()], filter)
                    .is_empty();
            among(&named, name)
                && among(&filter.default_accounts, default)
                && filter.admin.is_none_or(|a| a == user.admin)
                && there
        };
        let all = self.db.users().map(|(n, _)| n);
        all.filter(|n| meets(n)).map(str::to_owned).collect()
    }

    /// The associations of these users in the accounts and partitions asked for.
    pub(super) fn user_assocs_where(&self, users: &[String], filter: &Filter) -> Vec<u32> {
        let meets = |user: &str, account: &str, partition: &str| {
            users.iter().any(|u| u == user)
                && among(&filter.accounts, account)
                && among(&filter.partitions, partition)
        };
        let all = self.db.assocs().filter(|(_, a)| {
            let partition = a.partition.as_deref().unwrap_or_default();
            (a.user.as_deref()).is_some_and(|u| meets(u, &a.account, partition))
        });
        all.map(|(id, _)| id).collect()
    }

    /// The QOS that the conditions name.
    pub(super) fn qos_where(&self, filter: &Filter) -> Vec<(u32, String)> {
        let all = self.db.all_qos().filter(|(_, q)| {
            among(&filter.names, &q.name) && among(&filter.descriptions, &q.description)
        });
        all.map(|(id, q)| (id, q.name.clone())).collect()
    }

    /// The cluster resource keys that the conditions name.
    pub(super) fn resources_where(&self, filter: &Filter) -> Vec<String> {
        if self.elsewhere(filter) {
            return Vec::new();
        }
        self.db
            .resources()
            .iter()
            .filter(|(key, r)| {
                (filter.names.is_empty() || filter.names.iter().any(|w| w == *key || w == &r.name))
                    && among(&filter.servers, r.server.as_deref().unwrap_or_default())
                    && among(
                        &filter.server_types,
                        r.server_type.as_deref().unwrap_or_default(),
                    )
                    && among(&filter.descriptions, &r.description)
                    && filter.resource_type.is_none_or(|t| t == r.kind)
            })
            .map(|(key, _)| key.clone())
            .collect()
    }
}
