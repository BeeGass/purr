//! Fair share: what each association may have against what it has used, by the fair tree
//! (`fair_tree.html`) or the classic formula (`classic_fair_share.html`).
//!
//! The numbers are floating point, as Slurm's are. What comes of them, a priority, is recorded
//! in the log, so that nothing is computed again at recovery.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{Accounts, Policy, ROOT_ASSOC, Shares};

/// What `sshare` says of one association.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Share {
    /// The shares it was given; none for `Fairshare=parent` and for the root.
    pub raw_shares: Option<u32>,
    /// Its part of the shares: of its level in the fair tree, of the whole in the classic one.
    pub norm_shares: f64,
    /// Its part of all usage.
    pub norm_usage: f64,
    /// Its part of the usage of its level (fair tree) or what counts against it (classic).
    pub effective_usage: f64,
    /// `LevelFS` of the fair tree; infinite without usage.
    pub level_fs: Option<f64>,
    /// `FairShare`.
    pub factor: Option<f64>,
}

/// The classic factor, `2^(-usage / shares / dampening)`.
#[must_use]
pub fn classic_factor(usage: f64, shares: f64, dampening: u32) -> f64 {
    if shares <= 0.0 {
        return 0.0;
    }
    (-usage / shares / f64::from(dampening.max(1))).exp2()
}

/// The shares of every association.
pub struct FairShare<'a> {
    db: &'a Accounts,
    /// Billing usage of each association by now, with all below it.
    usage: &'a dyn Fn(u32) -> u128,
    out: BTreeMap<u32, Share>,
    /// Associations of users, and how many of them are yet to be ranked.
    users: u32,
    unranked: u32,
}

fn ratio(part: f64, whole: f64) -> f64 {
    if whole > 0.0 { part / whole } else { 0.0 }
}

impl<'a> FairShare<'a> {
    /// Computes the whole tree.
    #[must_use]
    pub fn compute(
        db: &'a Accounts,
        usage: &'a dyn Fn(u32) -> u128,
        policy: &Policy,
    ) -> BTreeMap<u32, Share> {
        let users = db.assocs().filter(|(_, a)| a.user.is_some()).count();
        let users = u32::try_from(users).unwrap_or(u32::MAX);
        let mut walk = Self {
            db,
            usage,
            out: BTreeMap::new(),
            users,
            unranked: users,
        };
        let total = usage(ROOT_ASSOC) as f64;
        let root = Share {
            effective_usage: ratio(total, total),
            ..Share::default()
        };
        walk.out.insert(ROOT_ASSOC, root);
        if policy.flags.classic_fair_share {
            walk.classic(ROOT_ASSOC, 1.0, total, policy.dampening, true);
        } else {
            let items = walk.level(ROOT_ASSOC, 0.0, total);
            walk.rank(items, total);
        }
        walk.out
    }

    /// Those that share what an account has: its children, with accounts of
    /// `Fairshare=parent` replaced by theirs. Those are given their rows here.
    fn members(&mut self, account: u32, norm_shares: f64, into: &mut Vec<u32>) {
        for child in self.db.below(account) {
            let Some(assoc) = self.db.assoc(child) else {
                continue;
            };
            if assoc.user.is_none() && assoc.shares == Shares::Parent {
                let row = Share {
                    norm_shares,
                    ..Share::default()
                };
                self.out.insert(child, row);
                self.members(child, norm_shares, into);
            } else {
                into.push(child);
            }
        }
    }

    fn shares_of(&self, id: u32) -> Option<u32> {
        match self.db.assoc(id)?.shares {
            Shares::Count(n) => Some(n),
            Shares::Parent => None,
        }
    }

    /// The members of one level of the fair tree, each with its `LevelFS`.
    fn level(&mut self, account: u32, parent_norm: f64, total: f64) -> Vec<(f64, u32)> {
        let mut members = Vec::new();
        self.members(account, parent_norm, &mut members);
        let shares: u64 = (members.iter())
            .filter_map(|&m| self.shares_of(m))
            .map(u64::from)
            .sum();
        let used: u128 = members.iter().map(|&m| (self.usage)(m)).sum();
        // GUARDRAIL-ALLOW(DA-RS-UNTRUSTED-PREALLOC): owner=ALLOC-AUDIT reason=bounded by in-memory Accounts tree child count
        let mut out = Vec::with_capacity(members.len());
        for id in members {
            let raw = self.shares_of(id);
            let norm = raw.map_or(parent_norm, |n| ratio(f64::from(n), shares as f64));
            let own = (self.usage)(id) as f64;
            let effective = ratio(own, used as f64);
            let level_fs = match raw {
                // A user of `Fairshare=parent` comes before its siblings.
                None => f64::INFINITY,
                Some(_) if norm <= 0.0 => 0.0,
                Some(_) if effective <= 0.0 => f64::INFINITY,
                Some(_) => norm / effective,
            };
            let row = Share {
                raw_shares: raw,
                norm_shares: norm,
                norm_usage: ratio(own, total),
                effective_usage: effective,
                level_fs: raw.map(|_| level_fs),
                factor: None,
            };
            self.out.insert(id, row);
            out.push((level_fs, id));
        }
        out
    }

    /// Hands out ranks in the order of `LevelFS`. Accounts that are level merge what is below
    /// them, and a user that is level with them ranks with the first of those.
    fn rank(&mut self, mut items: Vec<(f64, u32)>, total: f64) {
        items.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        for tied in items.chunk_by(|a, b| a.0.total_cmp(&b.0).is_eq()) {
            let first = self.unranked;
            let (users, accounts): (Vec<u32>, Vec<u32>) = (tied.iter().map(|t| t.1))
                .partition(|&id| self.db.assoc(id).is_some_and(|a| a.user.is_some()));
            let mut below = Vec::new();
            for account in accounts {
                let norm = self.out.get(&account).map_or(0.0, |s| s.norm_shares);
                below.extend(self.level(account, norm, total));
            }
            if !below.is_empty() {
                self.rank(below, total);
            }
            for id in users {
                let factor = ratio(f64::from(first), f64::from(self.users));
                if let Some(row) = self.out.get_mut(&id) {
                    row.factor = Some(factor);
                }
                self.unranked = self.unranked.saturating_sub(1);
            }
        }
    }

    /// The classic formula, downwards from an account with what it was given and used.
    fn classic(&mut self, account: u32, norm: f64, total: f64, dampening: u32, top: bool) {
        let mut members = Vec::new();
        self.members(account, norm, &mut members);
        let shares: u64 = (members.iter())
            .filter_map(|&m| self.shares_of(m))
            .map(u64::from)
            .sum();
        let parent_effective = self.out.get(&account).map_or(0.0, |s| s.effective_usage);
        for id in members {
            let raw = self.shares_of(id);
            let part = raw.map(|n| ratio(f64::from(n), shares as f64));
            let norm_shares = part.map_or(norm, |p| p * norm);
            let norm_usage = ratio((self.usage)(id) as f64, total);
            let effective = match part {
                // Those of `Fairshare=parent` count as the account does.
                None => parent_effective,
                Some(_) if top => norm_usage,
                Some(p) => norm_usage + (parent_effective - norm_usage) * p,
            };
            let row = Share {
                raw_shares: raw,
                norm_shares,
                norm_usage,
                effective_usage: effective,
                level_fs: None,
                factor: Some(classic_factor(effective, norm_shares, dampening)),
            };
            self.out.insert(id, row);
            if self.db.assoc(id).is_some_and(|a| a.user.is_none()) {
                self.classic(id, norm_shares, total, dampening, false);
            }
        }
    }
}
