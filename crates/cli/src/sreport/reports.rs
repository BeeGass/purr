//! The tables of each report.

use std::collections::BTreeMap;

use purr_core::view::accounting::{AccountsView, Held, ReportView};

use super::{Asked, Report, Unit, banner, unit_line};
use crate::sacctmgr::{table, tree};

/// A column: the name `format=` knows it by, its header and width.
type Column = (&'static str, String, i32);

/// The login name and full name of a user.
fn person(uid: u32) -> (String, String) {
    purr_sys::user::by_uid(uid).map_or_else(
        || (uid.to_string(), String::new()),
        |u| {
            let proper = u.gecos.split(',').next().unwrap_or_default().to_owned();
            (u.name, proper)
        },
    )
}

/// Cuts each header to its column, and writes the columns that `format=` chooses.
fn written(asked: &Asked, columns: Vec<Column>, rows: &[Vec<String>]) -> Result<String, String> {
    let chosen: Vec<(usize, i32)> = match &asked.format {
        None => columns.iter().enumerate().map(|(i, c)| (i, c.2)).collect(),
        Some(format) => format
            .split(',')
            .filter(|f| !f.is_empty())
            .map(|one| {
                let (name, width) = one.split_once('%').unwrap_or((one, ""));
                let name = name.to_ascii_lowercase();
                let found = columns
                    .iter()
                    .position(|c| c.0 == name)
                    .or_else(|| columns.iter().position(|c| c.0.starts_with(&name)))
                    .ok_or(format!("Unknown field '{one}'"))?;
                Ok((found, width.parse().unwrap_or(columns[found].2)))
            })
            .collect::<Result<_, String>>()?,
    };
    let headers: Vec<(String, i32)> = chosen
        .iter()
        .map(|&(i, width)| {
            let size = width.unsigned_abs() as usize;
            (columns[i].1.chars().take(size).collect(), width)
        })
        .collect();
    let headers: Vec<(&str, i32)> = headers.iter().map(|(h, w)| (h.as_str(), *w)).collect();
    let picked: Vec<Vec<String>> = rows
        .iter()
        .map(|row| chosen.iter().map(|&(i, _)| row[i].clone()).collect())
        .collect();
    Ok(table(&headers, &picked, asked.header, asked.parsable))
}

fn column(name: &'static str, header: &str, width: i32) -> Column {
    (name, header.to_owned(), width)
}

/// The amounts of one resource, by its position in the view.
fn of(held: &Held, at: usize) -> u64 {
    held.seconds.get(at).copied().unwrap_or(0)
}

/// Seconds of the whole cluster in the period, of one resource.
fn capacity(view: &ReportView, at: usize) -> u64 {
    let length = u64::try_from((view.end - view.start).secs()).unwrap_or(0);
    view.configured
        .get(at)
        .copied()
        .unwrap_or(0)
        .saturating_mul(length)
}

fn position(view: &ReportView, name: &str) -> usize {
    view.tres
        .iter()
        .position(|t| t == name)
        .unwrap_or(usize::MAX)
}

fn utilization(
    asked: &Asked,
    view: &ReportView,
    tres: &[String],
) -> (Vec<Column>, Vec<Vec<String>>) {
    let wide = tres.len() > 1 || matches!(asked.unit, Unit::SecPer | Unit::MinPer | Unit::HourPer);
    let size = if wide { 17 } else { 8 };
    let mut columns = vec![column("cluster", "Cluster", 9)];
    if wide {
        columns.push(column("tresname", "TRES Name", 14));
    }
    for (name, header) in [
        ("allocated", "Allocated"),
        ("down", "Down"),
        ("plnddown", "PLND Down"),
        ("idle", "Idle"),
        ("planned", "Planned"),
        ("reported", "Reported"),
    ] {
        columns.push(column(name, header, size));
    }
    let rows = tres
        .iter()
        .map(|name| {
            let at = position(view, name);
            let reported = capacity(view, at);
            let allocated: u64 = view.held.iter().map(|h| of(h, at)).sum();
            let allocated = allocated.min(reported);
            let mut row = vec![view.cluster.clone()];
            if wide {
                row.push(name.clone());
            }
            // Node states are not kept, so no time counts as down or planned.
            let show = |seconds| asked.unit.show(seconds, reported);
            row.extend([
                show(allocated),
                show(0),
                show(0),
                show(reported - allocated),
                show(0),
                show(reported),
            ]);
            row
        })
        .collect();
    (columns, rows)
}

/// The accounts in the order of the tree, each with its depth and all below it, then those of
/// jobs that the tree does not have.
struct Accounts {
    order: Vec<(String, usize)>,
    below: BTreeMap<String, Vec<String>>,
}

impl Accounts {
    fn of(view: &ReportView, accounts: &AccountsView) -> Self {
        let db = &accounts.accounts;
        let mut order = Vec::new();
        let mut below: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (id, depth) in tree(db) {
            let Some(assoc) = db.assoc(id).filter(|a| a.user.is_none()) else {
                continue;
            };
            let name = assoc.account.clone();
            for (_, above) in db.path(id) {
                below
                    .entry(above.account.clone())
                    .or_default()
                    .push(name.clone());
            }
            order.push((name, depth));
        }
        let known = |name: &str| db.account_assoc(name).is_some();
        let mut others: Vec<String> = (view.held.iter().map(|h| h.account.clone()))
            .chain(view.sizes.iter().map(|s| s.account.clone()))
            .filter(|a| !a.is_empty() && !known(a))
            .collect();
        others.sort();
        others.dedup();
        for name in others {
            below.insert(name.clone(), vec![name.clone()]);
            order.push((name, 1));
        }
        Self { order, below }
    }

    /// True if `account` is `under` or below it; everything is below the root.
    fn within(&self, account: &str, under: &str) -> bool {
        if crate::glob::magic(under) {
            return self.order.iter().any(|(name, _)| {
                crate::glob::matches(under, name, false)
                    && (name == purr_core::acct::ROOT
                        || self
                            .below
                            .get(name)
                            .is_some_and(|all| all.iter().any(|a| a == account)))
            });
        }
        under == purr_core::acct::ROOT
            || self
                .below
                .get(under)
                .is_some_and(|all| all.iter().any(|a| a == account))
    }
}

/// What the jobs of the chosen users and accounts held.
fn chosen<'a>(asked: &Asked, view: &'a ReportView, accounts: &Accounts) -> Vec<&'a Held> {
    let users: Vec<u32> = asked
        .users
        .iter()
        .filter_map(|u| crate::args::uid(u))
        .collect();
    let people = crate::facts::People::default();
    let globs = asked.users.iter().any(|n| crate::glob::magic(n));
    view.held
        .iter()
        .filter(|h| {
            asked.users.is_empty()
                || users.contains(&h.uid)
                || globs && crate::glob::any(&asked.users, &people.user(h.uid))
        })
        .filter(|h| {
            asked.accounts.is_empty()
                || asked
                    .accounts
                    .iter()
                    .any(|a| accounts.within(&h.account, a))
        })
        .collect()
}

fn account_by_user(
    asked: &Asked,
    view: &ReportView,
    accounts: &Accounts,
    tres: &[String],
) -> (Vec<Column>, Vec<Vec<String>>) {
    let multi = tres.len() > 1;
    let mut columns = vec![
        column("cluster", "Cluster", 9),
        if asked.tree {
            column("account", "Account", -20)
        } else {
            column("accounts", "Account", 15)
        },
        column("login", "Login", 9),
        column("proper", "Proper Name", 15),
    ];
    if multi {
        columns.push(column("tresname", "TRES Name", 14));
    }
    columns.push(column("used", "Used", 8));
    columns.push(column("energy", "Energy", 8));
    let held = chosen(asked, view, accounts);
    let mut rows = Vec::new();
    for (name, depth) in &accounts.order {
        let listed =
            asked.accounts.is_empty() || asked.accounts.iter().any(|a| accounts.within(name, a));
        let inside: Vec<&&Held> = held
            .iter()
            .filter(|h| accounts.within(&h.account, name))
            .collect();
        if !listed || inside.is_empty() {
            continue;
        }
        let shown = if asked.tree {
            format!("{:depth$}{name}", "")
        } else {
            name.clone()
        };
        let mut row = |login: &str, proper: &str, at: usize, resource: &str, seconds: u64| {
            let mut out = vec![view.cluster.clone(), shown.clone()];
            out.extend([login.to_owned(), proper.to_owned()]);
            if multi {
                out.push(resource.to_owned());
            }
            out.push(asked.unit.show(seconds, capacity(view, at)));
            out.push("0".to_owned());
            rows.push(out);
        };
        for resource in tres {
            let at = position(view, resource);
            let total = inside.iter().map(|h| of(h, at)).sum();
            row("", "", at, resource, total);
        }
        let mut users: Vec<(String, String, &&Held)> = inside
            .iter()
            .filter(|h| h.account == *name)
            .map(|h| {
                let (login, proper) = person(h.uid);
                (login, proper, *h)
            })
            .collect();
        users.sort_by(|a, b| a.0.cmp(&b.0));
        for (login, proper, held) in users {
            for resource in tres {
                let at = position(view, resource);
                row(&login, &proper, at, resource, of(held, at));
            }
        }
    }
    (columns, rows)
}

/// The users of accounts with what they held, the most first.
fn by_user(
    asked: &Asked,
    view: &ReportView,
    accounts: &Accounts,
    tres: &[String],
) -> (Vec<Column>, Vec<Vec<String>>) {
    let multi = tres.len() > 1;
    let mut columns = vec![
        column("cluster", "Cluster", 9),
        column("login", "Login", 9),
        column("proper", "Proper Name", 15),
        column("account", "Account", 15),
    ];
    if multi {
        columns.push(column("tresname", "TRES Name", 14));
    }
    columns.push(column("used", "Used", 8));
    columns.push(column("energy", "Energy", 8));
    let first = tres.first().map_or(0, |t| position(view, t));
    let mut held: Vec<(&Held, String, String)> = chosen(asked, view, accounts)
        .into_iter()
        .map(|h| {
            let (login, proper) = person(h.uid);
            (h, login, proper)
        })
        .collect();
    held.sort_by(|a, b| {
        let used = of(b.0, first).cmp(&of(a.0, first));
        used.then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.0.account.cmp(&b.0.account))
    });
    if asked.report == Report::TopUsage {
        held.truncate(asked.top);
    }
    let mut rows = Vec::new();
    for (held, login, proper) in held {
        for resource in tres {
            let at = position(view, resource);
            let mut row = vec![
                view.cluster.clone(),
                login.clone(),
                proper.clone(),
                held.account.clone(),
            ];
            if multi {
                row.push(resource.clone());
            }
            row.push(asked.unit.show(of(held, at), capacity(view, at)));
            row.push("0".to_owned());
            rows.push(row);
        }
    }
    (columns, rows)
}

/// The names `format=` knows size classes by.
const SIZE_CLASSES: [&str; 8] = ["s0", "s1", "s2", "s3", "s4", "s5", "s6", "s7"];

fn job_sizes(
    asked: &Asked,
    view: &ReportView,
    accounts: &Accounts,
) -> (Vec<Column>, Vec<Vec<String>>) {
    let classes = asked.sizes.len() + 1;
    let mut columns = vec![
        column("cluster", "Cluster", 9),
        column("account", "Account", 9),
    ];
    for class in 0..classes {
        let low = class.checked_sub(1).map_or(0, |i| asked.sizes[i]);
        let header = match asked.sizes.get(class) {
            Some(&next) => format!("{low}-{} CPUs", next.saturating_sub(1)),
            None => format!(">= {low} CPUs"),
        };
        columns.push((SIZE_CLASSES[class.min(SIZE_CLASSES.len() - 1)], header, 13));
    }
    columns.push(column("total", "Total Count", 11));
    columns.push(column("percent", "% of cluster", 12));
    let value = |jobs: u64, seconds: u64| if asked.job_counts { jobs } else { seconds };
    // Each row adds up the accounts it stands for.
    let rows_of: Vec<String> = if asked.flat {
        let mut all: Vec<String> = view.sizes.iter().map(|s| s.account.clone()).collect();
        all.sort();
        all.dedup();
        all.retain(|a| {
            asked.accounts.is_empty() || asked.accounts.iter().any(|w| accounts.within(a, w))
        });
        all
    } else if asked.accounts.is_empty() {
        vec![purr_core::acct::ROOT.to_owned()]
    } else if asked.accounts.iter().any(|n| crate::glob::magic(n)) {
        accounts
            .order
            .iter()
            .filter(|(name, _)| crate::glob::any(&asked.accounts, name))
            .map(|(name, _)| name.clone())
            .collect()
    } else {
        asked.accounts.clone()
    };
    let grand: u64 = view
        .sizes
        .iter()
        .map(|s| value(s.jobs, s.cpu_seconds))
        .sum();
    let show = |amount: u64| {
        if asked.job_counts {
            amount.to_string()
        } else {
            asked.unit.show(amount, grand)
        }
    };
    let rows = rows_of
        .iter()
        .filter_map(|account| {
            let mut sums = vec![0_u64; classes];
            let mine = view.sizes.iter().filter(|s| {
                if asked.flat {
                    s.account == *account
                } else {
                    accounts.within(&s.account, account)
                }
            });
            let mut any = false;
            for size in mine {
                any = true;
                if let Some(sum) = sums.get_mut(size.class as usize) {
                    *sum += value(size.jobs, size.cpu_seconds);
                }
            }
            if !any {
                return None;
            }
            let total: u64 = sums.iter().sum();
            let percent = if grand == 0 {
                0.0
            } else {
                total as f64 * 100.0 / grand as f64
            };
            let mut row = vec![view.cluster.clone(), account.clone()];
            row.extend(sums.iter().map(|&s| show(s)));
            row.push(show(total));
            row.push(format!("{percent:.2}%"));
            Some(row)
        })
        .collect();
    (columns, rows)
}

fn reservations(
    asked: &Asked,
    view: &ReportView,
    tres: &[String],
) -> (Vec<Column>, Vec<Vec<String>>) {
    let columns = vec![
        column("cluster", "Cluster", 9),
        column("name", "Name", 9),
        column("start", "Start", 19),
        column("end", "End", 19),
        column("tresname", "TRES Name", 14),
        column("allocated", "Allocated", 20),
        column("idle", "Idle", 20),
    ];
    let mut rows = Vec::new();
    for one in &view.reservations {
        for resource in tres {
            let at = position(view, resource);
            let reserved = one.reserved.get(at).copied().unwrap_or(0);
            let used = one.used.get(at).copied().unwrap_or(0).min(reserved);
            rows.push(vec![
                view.cluster.clone(),
                one.name.clone(),
                crate::text::timestamp(one.from),
                crate::text::timestamp(one.until),
                resource.clone(),
                asked.unit.show(used, reserved),
                asked.unit.show(reserved - used, reserved),
            ]);
        }
    }
    (columns, rows)
}

/// The text of a report.
pub(super) fn render(
    asked: &Asked,
    view: &ReportView,
    accounts: &AccountsView,
    tres: &[String],
) -> Result<String, String> {
    let tree = Accounts::of(view, accounts);
    let unit = unit_line(asked);
    let (title, seconds, unit, (columns, rows)) = match asked.report {
        Report::Utilization => (
            "Cluster Utilization".to_owned(),
            false,
            unit,
            utilization(asked, view, tres),
        ),
        Report::AccountByUser => (
            "Cluster/Account/User Utilization".to_owned(),
            true,
            unit,
            account_by_user(asked, view, &tree, tres),
        ),
        Report::UserByAccount => (
            "Cluster/User/Account Utilization".to_owned(),
            true,
            unit,
            by_user(asked, view, &tree, tres),
        ),
        Report::TopUsage => (
            format!("Top {} Users", asked.top),
            true,
            unit,
            by_user(asked, view, &tree, tres),
        ),
        Report::JobSizes => {
            let unit = if asked.job_counts {
                "Units are in number of jobs ran".to_owned()
            } else {
                format!("Time reported in {}", asked.unit.words())
            };
            (
                "Job Sizes".to_owned(),
                true,
                unit,
                job_sizes(asked, view, &tree),
            )
        }
        Report::Reservations => (
            "Reservation Utilization".to_owned(),
            false,
            unit.replace("CPU", "TRES"),
            reservations(asked, view, tres),
        ),
    };
    let mut out = if asked.header {
        banner(&title, view, seconds, &unit)
    } else {
        String::new()
    };
    out.push_str(&written(asked, columns, &rows)?);
    Ok(out)
}
