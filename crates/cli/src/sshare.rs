//! sshare: the shares of associations, what they have used, and their fair-share factors.

use std::collections::BTreeMap;

use purr_core::acct::{FairShare, PER_MINUTE, PER_SECOND, ROOT_ASSOC, Share, Shares};
use purr_core::view::accounting::AccountsView;
use purr_core::view::{Answer, Query};

use crate::args::{Args, items};
use crate::sacctmgr::{table, tree};
use crate::{Stop, limits, multi};

const OPTIONS: &str = "all:a accounts=A help:h long:l cluster=M clusters= partition:m \
    noheader:n format=o parsable:p parsable2:P users=u Users:U verbose:v version:V json? yaml? \
    usage:";

const HELP: &str = "\
Usage: sshare [OPTIONS]
  -a, --all              the rows of all users
  -A, --accounts=list    only these accounts and those below them
  -l, --long             usage against all, LevelFS and limits on minutes
  -M, --cluster=name     the cluster to ask
  -m, --partition        show the partition of each association
  -n, --noheader         no header lines
  -o, --format=list      the columns to show
  -p, --parsable         output delimited by '|', with one at the end
  -P, --parsable2        the same without the one at the end
  -u, --users=list       the rows of these users
  -U, --Users            only the rows of users
  -h, --help             this text
  -V, --version          the version
";

/// Every column with its header and width.
const COLUMNS: &[(&str, &str, i32)] = &[
    ("account", "Account", -20),
    ("cluster", "Cluster", 10),
    ("effectvusage", "EffectvUsage", 13),
    ("fairshare", "FairShare", 10),
    ("grptresmins", "GrpTRESMins", 30),
    ("grptresraw", "GrpTRESRaw", 30),
    ("id", "ID", 6),
    ("levelfs", "LevelFS", 10),
    ("normshares", "NormShares", 11),
    ("normusage", "NormUsage", 11),
    ("partition", "Partition", 12),
    ("rawshares", "RawShares", 10),
    ("rawusage", "RawUsage", 11),
    ("tresrunmins", "TRESRunMins", 30),
    ("user", "User", 10),
];

const SHORT: &str = "account,user,rawshares,normshares,rawusage,effectvusage,fairshare";
const LONG: &str = "account,user,rawshares,normshares,rawusage,normusage,effectvusage,fairshare,\
    levelfs,grptresmins,tresrunmins";

/// The columns of `-o`, with widths given as `name%width`.
fn columns(format: &str) -> Result<Vec<(&'static str, &'static str, i32)>, String> {
    items(Some(format))
        .map(|one| {
            let (name, width) = one.split_once('%').unwrap_or((one, ""));
            let name = name.to_ascii_lowercase();
            let mut found = COLUMNS.iter().filter(|(n, ..)| n.starts_with(&name));
            let column = COLUMNS
                .iter()
                .find(|(n, ..)| *n == name)
                .or_else(|| found.next().filter(|_| found.next().is_none()));
            let (name, header, default) =
                column.ok_or(format!("Invalid field requested: {one}"))?;
            Ok((*name, *header, width.parse().unwrap_or(*default)))
        })
        .collect()
}

/// What rows to show.
#[derive(Debug, Default)]
struct Wanted {
    accounts: Vec<String>,
    /// None shows every user.
    users: Option<Vec<String>>,
    only_users: bool,
}

/// One association with what is shown of it.
struct Row {
    id: u32,
    depth: usize,
}

/// The associations to show, in the order of the tree.
fn chosen(view: &AccountsView, wanted: &Wanted) -> Vec<Row> {
    let db = &view.accounts;
    // Those of an account asked for and everything below them.
    let inside = |id: u32| {
        wanted.accounts.is_empty()
            || db
                .path(id)
                .any(|(_, a)| crate::glob::any(&wanted.accounts, &a.account))
    };
    let shown = tree(db).into_iter().filter(|&(id, _)| inside(id));
    let shown = shown.filter(|&(id, _)| {
        let Some(assoc) = db.assoc(id) else {
            return false;
        };
        match &assoc.user {
            Some(user) => wanted
                .users
                .as_ref()
                .is_none_or(|u| crate::glob::any(u, user)),
            None => !wanted.only_users,
        }
    });
    shown.map(|(id, depth)| Row { id, depth }).collect()
}

/// Seconds of billing that each association has used by now.
pub(crate) fn used(view: &AccountsView) -> impl Fn(u32) -> u128 + '_ {
    |id| {
        let usage = view.usage.assocs.get(&id);
        usage.map_or(0, |u| u.billing / PER_SECOND)
    }
}

/// Every resource with its minutes, zeros included.
fn every(view: &AccountsView, of: impl Fn(&str) -> u128) -> String {
    let each = view.tres.iter().map(|name| format!("{name}={}", of(name)));
    each.collect::<Vec<_>>().join(",")
}

fn value(
    view: &AccountsView,
    shares: &BTreeMap<u32, Share>,
    row: &Row,
    column: &str,
    indent: bool,
) -> String {
    let db = &view.accounts;
    let Some(assoc) = db.assoc(row.id) else {
        return String::new();
    };
    let share = shares.get(&row.id).cloned().unwrap_or_default();
    let root = row.id == ROOT_ASSOC;
    let account_row = assoc.user.is_none();
    let number = |f: f64| format!("{f:.6}");
    let usage = view.usage.assocs.get(&row.id);
    match column {
        "account" => {
            let depth = if indent { row.depth } else { 0 };
            format!("{:depth$}{}", "", assoc.account)
        }
        "cluster" => view.cluster.clone(),
        "user" => assoc.user.clone().unwrap_or_default(),
        "partition" => assoc.partition.clone().unwrap_or_default(),
        "id" => row.id.to_string(),
        "rawshares" | "normusage" if root => String::new(),
        "rawshares" => match assoc.shares {
            Shares::Parent => "parent".to_owned(),
            Shares::Count(n) => n.to_string(),
        },
        "normshares" => number(share.norm_shares),
        "rawusage" => used(view)(row.id).to_string(),
        "normusage" => number(share.norm_usage),
        "effectvusage" if root => number(1.0),
        "effectvusage" => number(share.effective_usage),
        "levelfs" => match share.level_fs {
            Some(l) if l.is_infinite() => "inf".to_owned(),
            Some(l) => number(l),
            None => String::new(),
        },
        // Accounts have no factor of their own in a fair tree.
        "fairshare" if account_row && !view.policy.flags.classic_fair_share => String::new(),
        "fairshare" => share
            .factor
            .filter(|_| !root)
            .map_or_else(String::new, number),
        "grptresmins" => {
            let limit = assoc.limits.tres.get(&purr_core::acct::Amount::GrpTresMins);
            limit.map_or_else(String::new, limits::tres)
        }
        "grptresraw" => every(view, |name| {
            let used = usage.and_then(|u| u.tres.get(name)).copied().unwrap_or(0);
            used / PER_MINUTE
        }),
        "tresrunmins" => {
            let left = view.remaining.iter().find(|(id, _)| *id == row.id);
            every(view, |name| {
                u128::from(left.and_then(|(_, t)| t.get(name)).copied().unwrap_or(0))
            })
        }
        _ => String::new(),
    }
}

/// The text of `sshare` for one cluster.
fn render(view: &AccountsView, wanted: &Wanted, args: &Args) -> Result<String, Stop> {
    let mut default = if args.has("long") { LONG } else { SHORT }.to_owned();
    if args.has("partition") {
        default = default.replace("account,user", "account,user,partition");
    }
    let format = args.get("format").unwrap_or(&default);
    let columns = columns(format).map_err(|why| Stop::error("sshare", why))?;
    let used = used(view);
    let shares = FairShare::compute(&view.accounts, &used, &view.policy);
    let rows: Vec<Vec<String>> = chosen(view, wanted)
        .iter()
        .map(|row| {
            let each = columns.iter();
            each.map(|(name, ..)| value(view, &shares, row, name, !wanted.only_users))
                .collect()
        })
        .collect();
    let headers: Vec<(&str, i32)> = columns.iter().map(|(_, h, w)| (*h, *w)).collect();
    let parsable = if args.has("parsable2") {
        Some(false)
    } else {
        args.has("parsable").then_some(true)
    };
    Ok(table(&headers, &rows, !args.has("noheader"), parsable))
}

/// Runs `sshare` and returns the exit status.
#[must_use]
pub fn run(args: Vec<String>) -> i32 {
    let args = match Args::command("sshare", OPTIONS, HELP, args, &["users", "accounts"]) {
        Ok(args) => args,
        Err(stop) => return stop.report(),
    };
    if args.has("json") || args.has("yaml") {
        return Stop::error("sshare", "--json and --yaml are not supported").report();
    }
    let list = |option| crate::glob::list(args.get(option).map(str::to_ascii_lowercase).as_deref());
    let (accounts, selected_users) = match list("accounts").and_then(|a| Ok((a, list("users")?))) {
        Ok(lists) => lists,
        Err(why) => return Stop::error("sshare", why).report(),
    };
    let login = purr_sys::user::by_uid(rustix::process::getuid().as_raw())
        .map(|u| u.name.to_ascii_lowercase())
        .unwrap_or_default();
    let users = if args.has("all") {
        None
    } else if args.has("users") {
        Some(selected_users)
    } else {
        Some(vec![login])
    };
    let wanted = Wanted {
        accounts,
        users,
        only_users: args.has("Users"),
    };
    let target = match multi::single("sshare", args.get("cluster").or(args.get("clusters"))) {
        Ok(target) => target,
        Err(status) => return status,
    };
    let view = target.connect().and_then(|mut c| c.ask(Query::Accounts));
    let view = match view {
        Ok(Answer::Accounts(view)) => view,
        Ok(_) => return Stop::error("sshare", "Unexpected message received").report(),
        Err(why) => return Stop::error("sshare", why).report(),
    };
    match render(&view, &wanted, &args) {
        Ok(shown) => {
            crate::emit(&shown);
            0
        }
        Err(stop) => stop.report(),
    }
}
