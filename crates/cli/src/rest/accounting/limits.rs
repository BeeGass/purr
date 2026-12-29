//! Numeric limits and resource counts carried by association and QOS records.

use purr_core::acct::{Amount, Count, Limits, ONE, Qos};
use purr_core::view::accounting::AccountsView;

use crate::json::Json;
use crate::sacctmgr;

pub(super) fn number(j: &mut Json, key: &str, value: Option<u64>) {
    j.obj(key, |j| {
        j.raw("set", value.is_some());
        j.raw("infinite", false);
        j.raw("number", value.unwrap_or_default());
    });
}

fn factor(j: &mut Json, key: &str, value: Option<u64>) {
    j.obj(key, |j| {
        j.raw("set", value.is_some());
        j.raw("infinite", false);
        j.raw("number", value.unwrap_or_default() as f64 / ONE as f64);
    });
}

fn resources(j: &mut Json, view: &AccountsView, key: &str, limits: &Limits, kind: Amount) {
    let Some(counts) = limits.tres.get(&kind) else {
        return;
    };
    j.arr(key, |j| {
        for (key, count) in counts {
            let (kind, name) = key.split_once('/').unwrap_or((key, ""));
            j.obj("", |j| {
                if let Some(i) = view.tres.iter().position(|t| t == key) {
                    j.raw("id", sacctmgr::tres_id(key, i));
                }
                j.str("type", kind);
                j.str("name", name);
                j.raw("count", count);
            });
        }
    });
}

fn maximum(j: &mut Json, view: &AccountsView, l: &Limits, qos: bool) {
    let amounts = |j: &mut Json, name, kind| resources(j, view, name, l, kind);
    j.obj("tres", |j| {
        amounts(j, "total", Amount::GrpTres);
        j.obj("per", |j| {
            amounts(j, "job", Amount::MaxTresPj);
            amounts(j, "node", Amount::MaxTresPn);
            amounts(j, "account", Amount::MaxTresPa);
            amounts(j, "user", Amount::MaxTresPu);
        });
        j.obj("minutes", |j| {
            amounts(j, "total", Amount::GrpTresMins);
            j.obj("per", |j| {
                amounts(j, "job", Amount::MaxTresMinsPj);
                if qos {
                    amounts(j, "qos", Amount::GrpTresRunMins);
                    amounts(j, "account", Amount::MaxTresRunMinsPa);
                    amounts(j, "user", Amount::MaxTresRunMinsPu);
                }
            });
        });
        if !qos {
            j.obj("group", |j| {
                amounts(j, "minutes", Amount::GrpTresMins);
                amounts(j, "active", Amount::GrpTresRunMins);
            });
        }
    });
}

pub(super) fn association(j: &mut Json, view: &AccountsView, l: &Limits) {
    j.obj("max", |j| {
        j.obj("jobs", |j| {
            number(j, "total", l.count(Count::GrpSubmit));
            number(j, "active", l.count(Count::GrpJobs));
            number(j, "accruing", l.count(Count::GrpJobsAccrue));
            j.obj("per", |j| {
                number(j, "submitted", l.count(Count::MaxSubmit));
                number(j, "count", l.count(Count::MaxJobs));
                number(j, "accruing", l.count(Count::MaxJobsAccrue));
                number(j, "wall_clock", l.count(Count::MaxWall));
            });
        });
        j.obj("per", |j| {
            j.obj("account", |j| {
                number(j, "wall_clock", l.count(Count::GrpWall));
            });
        });
        maximum(j, view, l, false);
    });
    j.obj("min", |j| {
        number(j, "priority_threshold", l.count(Count::MinPrioThreshold));
    });
}

pub(super) fn qos(j: &mut Json, view: &AccountsView, q: &Qos) {
    let l = &q.limits;
    factor(j, "usage_factor", Some(q.usage_factor));
    factor(j, "usage_threshold", q.usage_threshold);
    j.obj("limits", |j| {
        factor(j, "factor", q.limit_factor);
        j.raw("grace_time", q.grace_secs);
        j.obj("min", |j| {
            number(j, "priority_threshold", l.count(Count::MinPrioThreshold));
            j.obj("tres", |j| {
                j.obj("per", |j| resources(j, view, "job", l, Amount::MinTresPj));
            });
        });
        j.obj("max", |j| {
            let per = |j: &mut Json, user, account| {
                j.obj("per", |j| {
                    number(j, "user", l.count(user));
                    number(j, "account", l.count(account));
                });
            };
            j.obj("jobs", |j| {
                number(j, "count", l.count(Count::GrpSubmit));
                per(j, Count::MaxSubmitPu, Count::MaxSubmitPa);
                j.obj("active_jobs", |j| {
                    per(j, Count::MaxJobsPu, Count::MaxJobsPa);
                });
            });
            j.obj("active_jobs", |j| {
                number(j, "count", l.count(Count::GrpJobs));
                number(j, "accruing", l.count(Count::GrpJobsAccrue));
            });
            j.obj("accruing", |j| {
                per(j, Count::MaxJobsAccruePu, Count::MaxJobsAccruePa);
            });
            j.obj("wall_clock", |j| {
                j.obj("per", |j| {
                    number(j, "qos", l.count(Count::GrpWall));
                    number(j, "job", l.count(Count::MaxWall));
                });
            });
            maximum(j, view, l, true);
        });
    });
}
