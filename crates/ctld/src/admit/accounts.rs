//! What `sacctmgr` may ask: its names and lists are kept for as long as the accounts are.

use purr_core::acct::op::{Filter, Op, Settings};

use super::{COMMENT, Check, LIST, LOADED, NAME, at_most, text};

fn names(list: &[String]) -> Check {
    at_most(list.len(), LIST, "names")?;
    list.iter().try_for_each(|n| text(n, NAME, "name"))
}

fn settings(s: &Settings) -> Check {
    for one in [&s.organization, &s.parent, &s.default_account, &s.new_name] {
        one.iter().try_for_each(|n| text(n, NAME, "name"))?;
    }
    s.server.iter().try_for_each(|n| text(n, NAME, "server"))?;
    s.server_type
        .iter()
        .try_for_each(|n| text(n, NAME, "server type"))?;
    let description = s.description.iter();
    description
        .into_iter()
        .try_for_each(|d| text(d, COMMENT, "description"))?;
    s.default_qos
        .iter()
        .flatten()
        .try_for_each(|n| text(n, NAME, "name"))?;
    at_most(
        s.counts.len() + s.tres.len() + s.flags.len(),
        LIST,
        "limits",
    )?;
    s.tres
        .iter()
        .try_for_each(|t| text(&t.1, NAME, "resource"))?;
    at_most(s.qos.len() + s.preempt.len(), LIST, "lists of QOS")?;
    let lists = s.qos.iter().chain(&s.preempt);
    lists.into_iter().try_for_each(|(_, list)| names(list))
}

fn filter(f: &Filter) -> Check {
    [
        &f.names,
        &f.accounts,
        &f.users,
        &f.partitions,
        &f.clusters,
        &f.parents,
        &f.organizations,
        &f.descriptions,
        &f.default_accounts,
        &f.servers,
        &f.server_types,
    ]
    .into_iter()
    .try_for_each(|list| names(list))
}

/// Checks an operation on the accounts.
pub(super) fn operation(op: &Op) -> Check {
    match op {
        Op::AddAccounts {
            names: n,
            settings: s,
        }
        | Op::AddQos {
            names: n,
            settings: s,
        }
        | Op::AddResources {
            names: n,
            settings: s,
        } => {
            names(n)?;
            settings(s)
        }
        Op::AddUsers {
            names: n,
            accounts,
            partitions,
            settings: s,
        } => {
            names(n)?;
            names(accounts)?;
            names(partitions)?;
            // One association for each user, account and partition.
            let made = n.len().max(1) * accounts.len().max(1) * partitions.len().max(1);
            at_most(made, LOADED, "associations")?;
            settings(s)
        }
        Op::AddCluster(name) => text(name, NAME, "name"),
        Op::AddCoordinators { accounts, users } => {
            names(accounts)?;
            names(users)
        }
        Op::Modify {
            filter: f,
            settings: s,
            ..
        } => {
            filter(f)?;
            settings(s)
        }
        Op::Remove { filter: f, .. } => filter(f),
        Op::Load { ops, .. } => {
            at_most(ops.len(), LOADED, "lines")?;
            ops.iter().try_for_each(|op| match op {
                Op::Load { .. } => Err("a file cannot load another".to_owned()),
                op => operation(op),
            })
        }
    }
}
