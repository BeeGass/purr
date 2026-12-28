//! The database: who and what there is, and how a change is carried out.
// GUARDRAIL-ALLOW(DESIGN-PARSE-DONT-VALIDATE): owner=API-DESIGN reason=collection emptiness checks on maps/sets in db state methods

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::{
    Account, Admin, Assoc, Change, Limits, NORMAL, NORMAL_QOS, Qos, ROOT, ROOT_ASSOC, Resource,
    ResourceType, User,
};

/// Associations by account, then by user and partition, both empty if there is none.
type Index = BTreeMap<String, BTreeMap<(String, String), u32>>;

/// The database. Every cluster keeps its own.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "Stored", into = "Stored")]
pub struct Accounts {
    records: BTreeMap<String, Account>,
    users: BTreeMap<String, User>,
    assocs: BTreeMap<u32, Assoc>,
    qos: BTreeMap<u32, Qos>,
    next_assoc: u32,
    next_qos: u32,
    resources: BTreeMap<String, Resource>,
    // Kept from the above.
    index: Index,
    names: BTreeMap<String, u32>,
    children: BTreeMap<u32, BTreeSet<u32>>,
}

/// What of the database is written.
#[derive(Serialize, Deserialize)]
struct Stored {
    records: BTreeMap<String, Account>,
    users: BTreeMap<String, User>,
    assocs: BTreeMap<u32, Assoc>,
    qos: BTreeMap<u32, Qos>,
    next_assoc: u32,
    next_qos: u32,
    #[serde(
        deserialize_with = "crate::format::since_6",
        skip_serializing_if = "crate::format::before_6"
    )]
    resources: BTreeMap<String, Resource>,
}

impl From<Stored> for Accounts {
    fn from(s: Stored) -> Self {
        let mut out = Self {
            records: s.records,
            users: s.users,
            assocs: BTreeMap::new(),
            qos: BTreeMap::new(),
            next_assoc: s.next_assoc,
            next_qos: s.next_qos,
            resources: s.resources,
            index: Index::new(),
            names: BTreeMap::new(),
            children: BTreeMap::new(),
        };
        for (id, assoc) in s.assocs {
            out.put_assoc(id, assoc);
        }
        for (id, qos) in s.qos {
            out.put_qos(id, qos);
        }
        out
    }
}

impl From<Accounts> for Stored {
    fn from(a: Accounts) -> Self {
        Self {
            records: a.records,
            users: a.users,
            assocs: a.assocs,
            qos: a.qos,
            next_assoc: a.next_assoc,
            next_qos: a.next_qos,
            resources: a.resources,
        }
    }
}

/// What a new cluster has: the root account with its user, and the QOS `normal`.
impl Default for Accounts {
    fn default() -> Self {
        let mut out = Self {
            records: BTreeMap::new(),
            users: BTreeMap::new(),
            assocs: BTreeMap::new(),
            qos: BTreeMap::new(),
            next_assoc: 3,
            next_qos: 2,
            resources: BTreeMap::new(),
            index: Index::new(),
            names: BTreeMap::new(),
            children: BTreeMap::new(),
        };
        let root = Account {
            description: "default root account".to_owned(),
            organization: ROOT.to_owned(),
            ..Account::default()
        };
        out.records.insert(ROOT.to_owned(), root);
        let user = User {
            default_account: Some(ROOT.to_owned()),
            admin: Admin::Administrator,
        };
        out.users.insert(ROOT.to_owned(), user);
        let top = Assoc {
            account: ROOT.to_owned(),
            qos: vec![NORMAL.to_owned()],
            ..Assoc::default()
        };
        out.put_assoc(ROOT_ASSOC, top);
        let of_root = Assoc {
            account: ROOT.to_owned(),
            user: Some(ROOT.to_owned()),
            parent: ROOT_ASSOC,
            ..Assoc::default()
        };
        out.put_assoc(2, of_root);
        let mut normal = Qos::new(NORMAL);
        "Normal QOS default".clone_into(&mut normal.description);
        out.put_qos(NORMAL_QOS, normal);
        out
    }
}

fn key(assoc: &Assoc) -> (String, String) {
    let user = assoc.user.clone().unwrap_or_default();
    (user, assoc.partition.clone().unwrap_or_default())
}

impl Accounts {
    fn put_assoc(&mut self, id: u32, assoc: Assoc) {
        self.drop_assoc(id);
        let slot = self.index.entry(assoc.account.clone()).or_default();
        slot.insert(key(&assoc), id);
        if assoc.parent != 0 {
            self.children.entry(assoc.parent).or_default().insert(id);
        }
        self.next_assoc = self.next_assoc.max(id.saturating_add(1));
        self.assocs.insert(id, assoc);
    }

    fn drop_assoc(&mut self, id: u32) -> Option<Assoc> {
        let old = self.assocs.remove(&id)?;
        if let Some(slot) = self.index.get_mut(&old.account) {
            slot.remove(&key(&old));
            if slot.is_empty() {
                self.index.remove(&old.account);
            }
        }
        if let Some(below) = self.children.get_mut(&old.parent) {
            below.remove(&id);
            if below.is_empty() {
                self.children.remove(&old.parent);
            }
        }
        Some(old)
    }

    fn put_qos(&mut self, id: u32, qos: Qos) {
        self.drop_qos(id);
        self.names.insert(qos.name.clone(), id);
        self.next_qos = self.next_qos.max(id.saturating_add(1));
        self.qos.insert(id, qos);
    }

    fn drop_qos(&mut self, id: u32) -> Option<Qos> {
        let old = self.qos.remove(&id)?;
        self.names.remove(&old.name);
        Some(old)
    }

    /// Carries out a recorded change. Usage is kept apart, in [`Books`].
    ///
    /// # Errors
    /// If the change contradicts the database.
    // GUARDRAIL-ALLOW(DESIGN-STRINGLY-ERR): owner=API-DESIGN reason=preserves cross-crate Result<_, String> contract
    pub fn apply(&mut self, change: &Change) -> Result<(), String> {
        match change {
            Change::PutAccount(name, account) => {
                self.records.insert(name.clone(), account.clone());
            }
            Change::DropAccount(name) => {
                if self.records.remove(name).is_none() {
                    return Err(format!("account {name} does not exist"));
                }
            }
            Change::PutUser(name, user) => {
                self.users.insert(name.clone(), user.clone());
            }
            Change::DropUser(name) => {
                if self.users.remove(name).is_none() {
                    return Err(format!("user {name} does not exist"));
                }
            }
            Change::PutAssoc(id, assoc) => {
                if assoc.parent != 0 && !self.assocs.contains_key(&assoc.parent) {
                    return Err(format!("association {id} hangs below nothing"));
                }
                self.put_assoc(*id, assoc.clone());
            }
            Change::DropAssoc(id) => {
                if self.drop_assoc(*id).is_none() {
                    return Err(format!("association {id} does not exist"));
                }
            }
            Change::PutQos(id, qos) => self.put_qos(*id, qos.clone()),
            Change::DropQos(id) => {
                if self.drop_qos(*id).is_none() {
                    return Err(format!("QOS {id} does not exist"));
                }
            }
            Change::PutResource(key, resource) => {
                self.resources.insert(key.clone(), resource.clone());
            }
            Change::DropResource(key) => {
                if self.resources.remove(key).is_none() {
                    return Err(format!("resource {key} does not exist"));
                }
            }
            Change::Used(_) | Change::Reset { .. } | Change::ResetAll(_) | Change::Moved { .. } => {
            }
        }
        Ok(())
    }

    /// An account.
    #[must_use]
    pub fn account(&self, name: &str) -> Option<&Account> {
        self.records.get(name)
    }

    /// Every account by name.
    pub fn accounts(&self) -> impl Iterator<Item = (&str, &Account)> {
        self.records.iter().map(|(n, a)| (n.as_str(), a))
    }

    /// A user.
    #[must_use]
    pub fn user(&self, name: &str) -> Option<&User> {
        self.users.get(name)
    }

    /// Every user by name.
    pub fn users(&self) -> impl Iterator<Item = (&str, &User)> {
        self.users.iter().map(|(n, u)| (n.as_str(), u))
    }

    /// An association.
    #[must_use]
    pub fn assoc(&self, id: u32) -> Option<&Assoc> {
        self.assocs.get(&id)
    }

    /// Every association by id.
    pub fn assocs(&self) -> impl Iterator<Item = (u32, &Assoc)> {
        self.assocs.iter().map(|(id, a)| (*id, a))
    }

    /// The associations directly below one.
    pub fn below(&self, id: u32) -> impl Iterator<Item = u32> + '_ {
        self.children.get(&id).into_iter().flatten().copied()
    }

    /// An association and all above it, up to the root.
    pub fn path(&self, id: u32) -> impl Iterator<Item = (u32, &Assoc)> {
        let start = self.assocs.get(&id).map(|a| (id, a));
        let up = |(_, a): &(u32, &Assoc)| self.assocs.get(&a.parent).map(|p| (a.parent, p));
        std::iter::successors(start, up).take(self.assocs.len())
    }

    /// The association of exactly these.
    #[must_use]
    pub fn find(&self, account: &str, user: &str, partition: &str) -> Option<u32> {
        let slot = self.index.get(account)?;
        slot.get(&(user.to_owned(), partition.to_owned())).copied()
    }

    /// The association of an account.
    #[must_use]
    pub fn account_assoc(&self, account: &str) -> Option<u32> {
        self.find(account, "", "")
    }

    /// The association that a job of this user in this account is charged to in a partition.
    #[must_use]
    pub fn assoc_for(&self, account: &str, user: &str, partition: &str) -> Option<u32> {
        let own = self.find(account, user, partition);
        own.or_else(|| self.find(account, user, ""))
    }

    /// The associations of a user, by account.
    pub fn assocs_of<'a>(&'a self, user: &'a str) -> impl Iterator<Item = (u32, &'a Assoc)> {
        let of = move |(_, a): &(u32, &Assoc)| a.user.as_deref() == Some(user);
        self.assocs().filter(of)
    }

    /// A QOS.
    #[must_use]
    pub fn qos(&self, id: u32) -> Option<&Qos> {
        self.qos.get(&id)
    }

    /// Every QOS by id.
    pub fn all_qos(&self) -> impl Iterator<Item = (u32, &Qos)> {
        self.qos.iter().map(|(id, q)| (*id, q))
    }

    /// The id of a QOS.
    #[must_use]
    pub fn qos_id(&self, name: &str) -> Option<u32> {
        self.names.get(name).copied()
    }

    /// The QOS that an association may use.
    #[must_use]
    pub fn allowed_qos(&self, assoc: u32) -> BTreeSet<&str> {
        let mut chain: Vec<&Assoc> = self.path(assoc).map(|(_, a)| a).collect();
        chain.reverse();
        let mut allowed = BTreeSet::new();
        for node in chain {
            let plain = |q: &&String| !q.starts_with(['+', '-']);
            if node.qos.iter().any(|q| plain(&q)) {
                allowed = node.qos.iter().filter(plain).map(String::as_str).collect();
            }
            for q in &node.qos {
                if let Some(added) = q.strip_prefix('+') {
                    allowed.insert(added);
                } else if let Some(taken) = q.strip_prefix('-') {
                    allowed.remove(taken);
                }
            }
        }
        allowed
    }

    /// `DefaultQOS` of an association, or of the nearest one above it that has one.
    #[must_use]
    pub fn default_qos(&self, assoc: u32) -> Option<&str> {
        self.path(assoc).find_map(|(_, a)| a.default_qos.as_deref())
    }

    /// True if a job of QOS `a` may displace one of QOS `b`. Which of them runs where is for
    /// the scheduler to say.
    #[must_use]
    pub fn may_preempt(&self, a: u32, b: u32) -> bool {
        let (Some(by), Some(other)) = (self.qos.get(&a), self.qos.get(&b)) else {
            return false;
        };
        by.preempt.contains(&other.name) || a == b && by.preempt_mode.within
    }

    /// The users who may act for an account: its coordinators and those of the accounts above
    /// it, and the users of those with `UsersAreCoords`.
    #[must_use]
    pub fn coordinates(&self, user: &str, account: &str) -> bool {
        let Some(at) = self.account_assoc(account) else {
            return false;
        };
        self.path(at).any(|(_, node)| {
            self.records.get(&node.account).is_some_and(|a| {
                a.coordinators.contains(user)
                    || a.users_are_coords && self.find(&node.account, user, "").is_some()
            })
        })
    }

    /// The accounts that a user coordinates, with those below them.
    #[must_use]
    pub fn coordinated(&self, user: &str) -> Vec<&str> {
        let all = self.records.keys().map(String::as_str);
        all.filter(|a| self.coordinates(user, a)).collect()
    }

    /// Every tracked cluster resource by canonical key.
    #[must_use]
    pub const fn resources(&self) -> &BTreeMap<String, Resource> {
        &self.resources
    }

    /// True if any cluster resource is recorded.
    #[must_use]
    pub fn has_resources(&self) -> bool {
        !self.resources.is_empty()
    }

    /// Effective license counts computed as `(count * allowed) / 100`,
    /// clamped to `u32::MAX.min((1 << 31) - 1)`.
    #[must_use]
    pub fn effective_licenses(&self) -> Vec<(String, u32)> {
        const CAP: u64 = (1_u64 << 31) - 1;
        self.resources
            .iter()
            .filter(|(_, r)| r.kind == ResourceType::License)
            .map(|(key, r)| {
                let effective = (u64::from(r.count) * u64::from(r.allowed)) / 100;
                (key.clone(), effective.min(CAP) as u32)
            })
            .collect()
    }

    /// True if there is anything beyond what a new cluster has.
    #[must_use]
    pub fn in_use(&self) -> bool {
        // A new cluster has two associations, one account, one user, one QOS and no resources.
        let sizes = (
            self.records.len(),
            self.users.len(),
            self.assocs.len(),
            self.qos.len(),
        );
        sizes != (1, 1, 2, 1) || !self.resources.is_empty() || *self != Self::default()
    }
}

impl Accounts {
    /// The limits that hold for jobs and users of an association: its own, and of the limits
    /// on one job or user that it does not set, those of the nearest account above that does.
    #[must_use]
    pub fn inherited(&self, id: u32) -> Limits {
        let mut out = self.assoc(id).map(|a| a.limits.clone()).unwrap_or_default();
        for (_, above) in self.path(id).skip(1) {
            for (kind, value) in &above.limits.counts {
                if kind.inherited() {
                    out.counts.entry(*kind).or_insert(*value);
                }
            }
            for (kind, amounts) in &above.limits.tres {
                if !kind.inherited() {
                    continue;
                }
                let own = out.tres.entry(*kind).or_default();
                for (name, value) in amounts {
                    own.entry(name.clone()).or_insert(*value);
                }
            }
        }
        out
    }

    /// `Priority` of an association, or of the nearest one above it that has one.
    #[must_use]
    pub fn priority(&self, id: u32) -> Option<u32> {
        self.path(id).find_map(|(_, a)| a.priority)
    }

    /// The id that the next association gets.
    pub(super) const fn next_assoc(&self) -> u32 {
        self.next_assoc
    }

    /// The id that the next QOS gets.
    pub(super) const fn next_qos(&self) -> u32 {
        self.next_qos
    }
}
