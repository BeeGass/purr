//! Which account, association and QOS a job gets, and what a partition refuses.

use super::{Accounts, NORMAL, Policy};
use crate::cluster::PartitionConfig;
use crate::job::Reason;

/// Why a job is not taken at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The user has no association with the account in the partition.
    Account,
    /// There is no such QOS, or the association may not use it.
    Qos,
}

/// What a job is asked to be submitted with.
#[derive(Clone, Copy, Debug, Default)]
pub struct Asked<'a> {
    /// The name of the submitting user, if the host knows one.
    pub user: Option<&'a str>,
    /// `--account`.
    pub account: Option<&'a str>,
    /// `--qos`.
    pub qos: Option<&'a str>,
}

/// What a job gets in a partition.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Grant {
    /// The account it is charged to.
    pub account: Option<String>,
    /// The association of the user in it; zero if there is none.
    pub assoc: u32,
    /// Its QOS.
    pub qos: Option<u32>,
}

impl Accounts {
    /// What a job gets in one partition.
    ///
    /// # Errors
    /// If the configuration insists on an association or an allowed QOS and there is none.
    pub fn grant(
        &self,
        asked: Asked<'_>,
        partition: &str,
        policy: &Policy,
    ) -> Result<Grant, Refusal> {
        let user = asked.user.and_then(|u| self.user(u).map(|r| (u, r)));
        let account = asked
            .account
            .or_else(|| user.and_then(|(_, r)| r.default_account.as_deref()));
        let assoc = user
            .zip(account)
            .and_then(|((name, _), account)| self.assoc_for(account, name, partition));
        let enforce = policy.enforce;
        if assoc.is_none() && enforce.associations {
            return Err(Refusal::Account);
        }
        let qos = match asked.qos {
            Some(name) => Some(self.qos_id(name).ok_or(Refusal::Qos)?),
            None => assoc.and_then(|a| self.usual_qos(a)),
        };
        if enforce.qos
            && let Some(assoc) = assoc
        {
            let name = qos.and_then(|id| self.qos(id)).map(|q| q.name.as_str());
            if name.is_none_or(|n| !self.allowed_qos(assoc).contains(n)) {
                return Err(Refusal::Qos);
            }
        }
        Ok(Grant {
            account: account.map(str::to_owned),
            assoc: assoc.unwrap_or(0),
            qos,
        })
    }

    /// The QOS of a job that names none: `DefaultQOS`, else the only one allowed, else
    /// `normal`.
    fn usual_qos(&self, assoc: u32) -> Option<u32> {
        if let Some(name) = self.default_qos(assoc) {
            return self.qos_id(name);
        }
        let allowed = self.allowed_qos(assoc);
        match allowed.first() {
            Some(only) if allowed.len() == 1 => self.qos_id(only),
            _ => self.qos_id(NORMAL),
        }
    }

    /// True if an account is one of the list, or below one of them.
    fn within(&self, account: &str, list: &[String]) -> bool {
        match self.account_assoc(account) {
            Some(at) => self.path(at).any(|(_, a)| list.contains(&a.account)),
            None => list.iter().any(|a| a == account),
        }
    }

    /// Why a partition does not take a job of this account and QOS, if it does not.
    #[must_use]
    pub fn partition_refuses(
        &self,
        part: &PartitionConfig,
        account: Option<&str>,
        qos: Option<u32>,
        root: bool,
    ) -> Option<Reason> {
        let account_among = |list| account.is_some_and(|a| self.within(a, list));
        let account_out = if part.allow_accounts.is_empty() {
            account_among(&part.deny_accounts)
        } else {
            !account_among(&part.allow_accounts)
        };
        if account_out {
            return Some(Reason::AccountNotAllowed);
        }
        let name = qos.and_then(|id| self.qos(id)).map_or(NORMAL, |q| &q.name);
        let listed = |list: &[String]| list.iter().any(|q| q == name);
        let qos_out = if part.allow_qos.is_empty() {
            listed(&part.deny_qos)
        } else {
            !root && !listed(&part.allow_qos)
        };
        qos_out.then_some(Reason::QosNotAllowed)
    }
}
