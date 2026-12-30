//! `scontrol show assoc_mgr`: what the controller holds of the accounts, users and QOS, each
//! limit with what counts against it now.

use std::collections::BTreeMap;

use purr_core::acct::{
    Amount, Count, FairShare, Limits, PER_MINUTE, PER_SECOND, QosFlags, ROOT_ASSOC, Share, Shares,
    Tres, Whose,
};
use purr_core::view::accounting::AccountsView;
use purr_core::view::{Answer, Query};

use super::Scontrol;
use crate::ctl::CtlError;
use crate::facts::People;
use crate::sacctmgr::tree;

/// What the words after `show assoc_mgr` ask for.
// GUARDRAIL-ALLOW(DESIGN-BOOL-STATE-MATRIX): owner=API-DESIGN reason=orthogonal section flags (user_records, assoc_records, qos_records)
#[derive(Debug, Default)]
struct Wanted {
    accounts: Vec<String>,
    users: Vec<String>,
    qos: Vec<String>,
    user_records: bool,
    assoc_records: bool,
    qos_records: bool,
}

fn wanted(words: &[String]) -> Result<Wanted, String> {
    let mut out = Wanted::default();
    let mut flags = Vec::new();
    for word in words {
        let (key, value) = word.split_once('=').unwrap_or((word, ""));
        let names = || crate::glob::list(Some(&value.to_ascii_lowercase()));
        match key.to_ascii_lowercase().as_str() {
            "accounts" | "account" => out.accounts = names()?,
            "users" | "user" => out.users = names()?,
            "qos" => out.qos = names()?,
            "flags" => flags = names()?,
            _ => return Err(format!("invalid entity:{word} for keyword:show assoc_mgr")),
        }
    }
    for flag in &flags {
        match flag.as_str() {
            "users" => out.user_records = true,
            "assoc" | "associations" => out.assoc_records = true,
            "qos" => out.qos_records = true,
            _ => {
                return Err(format!(
                    "invalid flag '{flag}', valid options are 'Assoc, QOS, and/or Users'"
                ));
            }
        }
    }
    if flags.is_empty() {
        (out.user_records, out.assoc_records, out.qos_records) = (true, true, true);
    }
    Ok(out)
}

/// `N(3)` without a limit, `10(3)` with one.
fn pair(limit: Option<u64>, now: impl std::fmt::Display) -> String {
    match limit {
        Some(limit) => format!("{limit}({now})"),
        None => format!("N({now})"),
    }
}

/// Every resource with its limit and what counts against it.
fn each(view: &AccountsView, limit: Option<&Tres>, now: impl Fn(&str) -> u128) -> String {
    let each = view.tres.iter().map(|name| {
        let max = limit.and_then(|l| l.get(name)).copied();
        format!("{name}={}", pair(max, now(name)))
    });
    each.collect::<Vec<_>>().join(",")
}

fn listed(limit: Option<&Tres>) -> String {
    limit.map_or_else(String::new, crate::limits::tres)
}

fn plain(limits: &Limits, count: Count) -> String {
    limits
        .count(count)
        .map_or_else(String::new, |n| n.to_string())
}

struct Held {
    jobs: u64,
    amounts: Tres,
}

struct Look<'a> {
    view: &'a AccountsView,
    people: People,
    held: BTreeMap<Whose, Held>,
    submitted: BTreeMap<Whose, u64>,
    accruing: BTreeMap<Whose, u64>,
    shares: BTreeMap<u32, Share>,
}

impl Look<'_> {
    fn running(&self, whose: Whose) -> u64 {
        self.held.get(&whose).map_or(0, |h| h.jobs)
    }

    fn amount(&self, whose: Whose, name: &str) -> u128 {
        let held = self.held.get(&whose).and_then(|h| h.amounts.get(name));
        u128::from(held.copied().unwrap_or(0))
    }

    fn submitted(&self, whose: Whose) -> u64 {
        self.submitted.get(&whose).copied().unwrap_or(0)
    }

    fn accruing(&self, whose: Whose) -> u64 {
        self.accruing.get(&whose).copied().unwrap_or(0)
    }

    /// The path of accounts and the user that lead to an association.
    fn lineage(&self, id: u32) -> String {
        let db = &self.view.accounts;
        let mut names: Vec<String> = db
            .path(id)
            .filter(|(at, _)| *at != ROOT_ASSOC)
            .map(|(_, a)| match &a.user {
                Some(user) => match &a.partition {
                    Some(partition) => format!("0-{user}/{partition}"),
                    None => format!("0-{user}"),
                },
                None => a.account.clone(),
            })
            .collect();
        names.reverse();
        if names.is_empty() {
            "/".to_owned()
        } else {
            format!("/{}/", names.join("/"))
        }
    }

    fn association(&self, id: u32) -> Option<Vec<String>> {
        let db = &self.view.accounts;
        let a = db.assoc(id)?;
        let user = a.user.as_deref();
        let uid = user.and_then(purr_sys::user::by_name).map(|u| u.uid);
        let named = user.map_or_else(String::new, |u| {
            uid.map_or_else(|| u.to_owned(), |uid| format!("{u}({uid})"))
        });
        let share = self.shares.get(&id).cloned().unwrap_or_default();
        let level: u64 = db
            .below(a.parent)
            .filter_map(|c| match db.assoc(c)?.shares {
                Shares::Count(n) => Some(u64::from(n)),
                Shares::Parent => None,
            })
            .sum();
        let raw = match a.shares {
            Shares::Count(n) => n.to_string(),
            Shares::Parent => "parent".to_owned(),
        };
        let usage = self.view.usage.assocs.get(&id);
        let used = usage.map_or(0, |u| u.billing / PER_SECOND);
        let factor = self.view.factors.iter().find(|(at, _)| *at == id);
        let factor = factor.map_or_else(|| share.factor.unwrap_or(0.0), |f| f.1);
        let parent = db.assoc(a.parent).filter(|_| a.user.is_none());
        let parent = parent.map_or_else(String::new, |p| format!("{}({})", p.account, a.parent));
        let default = user
            .and_then(|u| db.user(u))
            .is_some_and(|u| u.default_account.as_deref() == Some(a.account.as_str()));
        let whose = Whose::Assoc(id);
        let l = &a.limits;
        let near = db.inherited(id);
        let amounts = |kind: Amount| l.tres.get(&kind);
        let tres_minutes = |name: &str| {
            let used = usage.and_then(|u| u.tres.get(name)).copied().unwrap_or(0);
            used / PER_MINUTE
        };
        let remaining = self.view.remaining.iter().find(|(at, _)| *at == id);
        let run_minutes = |name: &str| {
            let left = remaining.and_then(|(_, t)| t.get(name)).copied();
            u128::from(left.unwrap_or(0))
        };
        let wall = usage.map_or(0.0, |u| u.wall as f64 / PER_MINUTE as f64);
        Some(vec![
            format!(
                "ClusterName={} Account={} UserName={named} Partition={} Priority={} ID={id}",
                self.view.cluster,
                a.account,
                a.partition.as_deref().unwrap_or_default(),
                db.priority(id).unwrap_or(0),
            ),
            format!(
                "SharesRaw/Norm/Level/Factor={raw}/{:.2}/{level}/{factor:.2}",
                share.norm_shares
            ),
            format!(
                "UsageRaw/Norm/Efctv={:.2}/{:.2}/{:.2}",
                used as f64, share.norm_usage, share.effective_usage
            ),
            format!(
                "ParentAccount={parent} Lineage={} DefAssoc={}",
                self.lineage(id),
                if default { "Yes" } else { "No" }
            ),
            format!(
                "GrpJobs={} GrpJobsAccrue={}",
                pair(l.count(Count::GrpJobs), self.running(whose)),
                pair(l.count(Count::GrpJobsAccrue), self.accruing(whose))
            ),
            format!(
                "GrpSubmitJobs={} GrpWall={}",
                pair(l.count(Count::GrpSubmit), self.submitted(whose)),
                pair(l.count(Count::GrpWall), format!("{wall:.2}"))
            ),
            format!(
                "GrpTRES={}",
                each(self.view, amounts(Amount::GrpTres), |n| self
                    .amount(whose, n))
            ),
            format!(
                "GrpTRESMins={}",
                each(self.view, amounts(Amount::GrpTresMins), tres_minutes)
            ),
            format!(
                "GrpTRESRunMins={}",
                each(self.view, amounts(Amount::GrpTresRunMins), run_minutes)
            ),
            format!(
                "MaxJobs={} MaxJobsAccrue={} MaxSubmitJobs={} MaxWallPJ={}",
                plain(&near, Count::MaxJobs),
                if user.is_some() {
                    pair(near.count(Count::MaxJobsAccrue), self.accruing(whose))
                } else {
                    plain(&near, Count::MaxJobsAccrue)
                },
                plain(&near, Count::MaxSubmit),
                plain(&near, Count::MaxWall)
            ),
            format!("MaxTRESPJ={}", listed(near.tres.get(&Amount::MaxTresPj))),
            format!("MaxTRESPN={}", listed(near.tres.get(&Amount::MaxTresPn))),
            format!(
                "MaxTRESMinsPJ={}",
                listed(near.tres.get(&Amount::MaxTresMinsPj))
            ),
            format!("MinPrioThresh={}", plain(&near, Count::MinPrioThreshold)),
            "Comment=(null)".to_owned(),
        ])
    }

    fn quality(&self, id: u32) -> Option<Vec<String>> {
        let db = &self.view.accounts;
        let q = db.qos(id)?;
        let whose = Whose::Qos(id);
        let l = &q.limits;
        let usage = self.view.usage.qos.get(&id);
        let used = usage.map_or(0.0, |u| u.billing as f64 / PER_SECOND as f64);
        let wall = usage.map_or(0.0, |u| u.wall as f64 / PER_MINUTE as f64);
        let tres_minutes = |name: &str| {
            let used = usage.and_then(|u| u.tres.get(name)).copied().unwrap_or(0);
            used / PER_MINUTE
        };
        let amounts = |kind: Amount| l.tres.get(&kind);
        let preempt = crate::sacctmgr::preempt_mode(q.preempt_mode).to_ascii_uppercase();
        let preempt = if preempt == "CLUSTER" {
            "OFF"
        } else {
            &preempt
        };
        let mut out = vec![
            format!("QOS={}({id})", q.name),
            format!("UsageRaw={used:.6}"),
            format!(
                "GrpJobs={} GrpJobsAccrue={} GrpSubmitJobs={} GrpWall={}",
                pair(l.count(Count::GrpJobs), self.running(whose)),
                pair(l.count(Count::GrpJobsAccrue), self.accruing(whose)),
                pair(l.count(Count::GrpSubmit), self.submitted(whose)),
                pair(l.count(Count::GrpWall), format!("{wall:.2}"))
            ),
            format!(
                "GrpTRES={}",
                each(self.view, amounts(Amount::GrpTres), |n| self
                    .amount(whose, n))
            ),
            format!(
                "GrpTRESMins={}",
                each(self.view, amounts(Amount::GrpTresMins), tres_minutes)
            ),
            format!(
                "GrpTRESRunMins={}",
                each(self.view, amounts(Amount::GrpTresRunMins), |_| 0)
            ),
            format!("MaxWallPJ={}", plain(l, Count::MaxWall)),
            format!("MaxTRESPJ={}", listed(amounts(Amount::MaxTresPj))),
            format!("MaxTRESPN={}", listed(amounts(Amount::MaxTresPn))),
            format!("MaxTRESMinsPJ={}", listed(amounts(Amount::MaxTresMinsPj))),
            format!("MinPrioThresh={}", plain(l, Count::MinPrioThreshold)),
            format!("MinTRESPJ={}", listed(amounts(Amount::MinTresPj))),
            format!("PreemptMode={preempt}"),
            format!("Priority={}", q.priority),
        ];
        if q.flags.has(QosFlags::DENY_ON_LIMIT) {
            out.push("Flags=DenyOnLimit".to_owned());
        }
        out.push("Account Limits".to_owned());
        let accounts: Vec<(u32, Whose)> = (self.held.keys().chain(self.submitted.keys()))
            .filter_map(|&w| match w {
                Whose::QosAccount(qos, account) if qos == id => Some((account, w)),
                Whose::Assoc(_) | Whose::Qos(_) | Whose::QosUser(..) | Whose::QosAccount(..) => {
                    None
                }
            })
            .collect::<BTreeMap<_, _>>()
            .into_iter()
            .collect();
        if accounts.is_empty() {
            out.push("    No Accounts".to_owned());
        }
        for (account, whose) in accounts {
            let name = db
                .assoc(account)
                .map_or_else(String::new, |a| a.account.clone());
            out.push(format!("    {name}"));
            out.push(format!(
                "      MaxJobsPA={} MaxJobsAccruePA={} MaxSubmitJobsPA={}",
                pair(l.count(Count::MaxJobsPa), self.running(whose)),
                pair(l.count(Count::MaxJobsAccruePa), self.accruing(whose)),
                pair(l.count(Count::MaxSubmitPa), self.submitted(whose))
            ));
            out.push(format!(
                "      MaxTRESPA={}",
                each(self.view, amounts(Amount::MaxTresPa), |n| self
                    .amount(whose, n))
            ));
        }
        out.push("User Limits".to_owned());
        let users: Vec<(u32, Whose)> = (self.held.keys().chain(self.submitted.keys()))
            .filter_map(|&w| match w {
                Whose::QosUser(qos, uid) if qos == id => Some((uid, w)),
                Whose::Assoc(_) | Whose::Qos(_) | Whose::QosUser(..) | Whose::QosAccount(..) => {
                    None
                }
            })
            .collect::<BTreeMap<_, _>>()
            .into_iter()
            .collect();
        if users.is_empty() {
            out.push("    No Users".to_owned());
        }
        for (uid, whose) in users {
            out.push(format!("    {}({uid})", self.people.user(uid)));
            out.push(format!(
                "      MaxJobsPU={} MaxJobsAccruePU={} MaxSubmitJobsPU={}",
                pair(l.count(Count::MaxJobsPu), self.running(whose)),
                pair(l.count(Count::MaxJobsAccruePu), self.accruing(whose)),
                pair(l.count(Count::MaxSubmitPu), self.submitted(whose))
            ));
            out.push(format!(
                "      MaxTRESPU={}",
                each(self.view, amounts(Amount::MaxTresPu), |n| self
                    .amount(whose, n))
            ));
        }
        Some(out)
    }
}

impl Scontrol {
    /// `scontrol show assoc_mgr [accounts=..] [users=..] [qos=..] [flags=..]`.
    pub(super) fn show_assoc_mgr(&mut self, words: &[String]) {
        let wanted = match wanted(words) {
            Ok(wanted) => wanted,
            Err(why) => return self.fail(why),
        };
        let asked = self.ask("slurm_load_assoc_mgr_info", |c| {
            match c.ask(Query::Accounts)? {
                Answer::Accounts(view) => Ok(view),
                Answer::Jobs(_)
                | Answer::Queue(_)
                | Answer::Cluster(_)
                | Answer::Config(_)
                | Answer::Stats(_)
                | Answer::History(_)
                | Answer::Script(_)
                | Answer::Pong { .. }
                | Answer::Explained(_)
                | Answer::News(_)
                | Answer::Scopes(_, _)
                | Answer::Priorities(_)
                | Answer::Report(_)
                | Answer::Accounting(_)
                | Answer::Bundle(_)
                | Answer::ConfigFile(_, _, _)
                | Answer::Crontab(_)
                | Answer::Triggers(_)
                | Answer::Ecosystem(_) => Err(CtlError::Unexpected),
            }
        });
        let Some(view) = asked else { return };
        let usage = |id: u32| {
            let used = view.usage.assocs.get(&id);
            used.map_or(0, |u| u.billing / PER_SECOND)
        };
        let shares = FairShare::compute(&view.accounts, &usage, &view.policy);
        let held = view.held.iter().map(|(whose, jobs, amounts)| {
            let held = Held {
                jobs: *jobs,
                amounts: amounts.clone(),
            };
            (*whose, held)
        });
        let look = Look {
            view: &view,
            people: People::default(),
            held: held.collect(),
            submitted: view.submitted.iter().copied().collect(),
            accruing: view.accruing.iter().copied().collect(),
            shares,
        };
        let among = |list: &[String], name: &str| list.is_empty() || crate::glob::any(list, name);
        let db = &view.accounts;
        crate::emit("Current Association Manager state\n\n");
        if wanted.user_records {
            crate::emit("User Records\n\n");
            let users = db.users().filter(|(n, _)| among(&wanted.users, n));
            let records: Vec<Vec<String>> = users
                .map(|(name, user)| {
                    let uid = purr_sys::user::by_name(name)
                        .map_or_else(|| name.to_owned(), |u| format!("{name}({})", u.uid));
                    let default = user.default_account.as_deref().unwrap_or_default();
                    vec![format!(
                        "UserName={uid} DefAccount={default} DefWckey= AdminLevel={:?}",
                        user.admin
                    )]
                })
                .collect();
            self.records(&records);
        }
        if wanted.assoc_records {
            crate::emit("Association Records\n\n");
            let records: Vec<Vec<String>> = tree(db)
                .into_iter()
                .filter(|(id, _)| {
                    db.assoc(*id).is_some_and(|a| {
                        among(&wanted.accounts, &a.account)
                            && a.user.as_deref().is_none_or(|u| among(&wanted.users, u))
                    })
                })
                .filter_map(|(id, _)| look.association(id))
                .collect();
            self.records(&records);
        }
        if wanted.qos_records {
            crate::emit("QOS Records\n\n");
            let records: Vec<Vec<String>> = db
                .all_qos()
                .filter(|(_, q)| among(&wanted.qos, &q.name))
                .filter_map(|(id, _)| look.quality(id))
                .collect();
            self.records(&records);
        }
    }
}
