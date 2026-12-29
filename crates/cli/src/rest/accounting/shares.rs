//! The fair-share tree is computed before selection, exactly as in `sshare`.

use std::collections::BTreeMap;

use purr_core::acct::{Amount, FairShare, PER_SECOND, Shares};

use super::{Access, Call, Failure, Json, SHARES, limits, matches, view};
use crate::sshare;

fn ratio(j: &mut Json, key: &str, number: Option<f64>) {
    j.obj(key, |j| {
        j.raw("set", number.is_some());
        j.raw("infinite", number.is_some_and(f64::is_infinite));
        j.raw(
            "number",
            number.filter(|n| n.is_finite()).unwrap_or_default(),
        );
    });
}

pub(in crate::rest) fn shares(call: &mut Call, j: &mut Json) -> Result<(), Failure> {
    let view = view(call, "slurm_load_shares", SHARES)?;
    let access = Access::new(&view);
    let db = &view.accounts;
    let used = sshare::used(&view);
    let tree = FairShare::compute(db, &used, &view.policy);
    let remaining: BTreeMap<_, _> = view
        .remaining
        .iter()
        .map(|(id, values)| (*id, values))
        .collect();
    let mut total = 0_u64;
    j.obj("shares", |j| {
        j.arr("shares", |j| {
            for (id, assoc) in db.assocs() {
                if !access.assoc(assoc)
                    || !matches(call, "accounts", &assoc.account)
                    || !matches(call, "users", assoc.user.as_deref().unwrap_or_default())
                {
                    continue;
                }
                let Some(share) = tree.get(&id) else { continue };
                let parent = db.assoc(assoc.parent).filter(|p| access.assoc(p));
                let user = assoc.user.as_deref();
                let usage = view.usage.assocs.get(&id);
                total += u64::from(share.raw_shares.unwrap_or_default());
                j.obj("", |j| {
                    j.raw("id", id);
                    j.str("name", user.unwrap_or(&assoc.account));
                    j.str("cluster", &view.cluster);
                    j.str("parent", parent.map_or("", |p| p.account.as_str()));
                    j.str("partition", assoc.partition.as_deref().unwrap_or_default());
                    j.strs("type", user.map(|_| "USER"));
                    j.obj("shares", |j| {
                        j.raw("parent", assoc.shares == Shares::Parent);
                        j.raw("set", share.raw_shares.is_some());
                        j.raw("infinite", false);
                        j.raw("number", share.raw_shares.unwrap_or_default());
                    });
                    ratio(j, "shares_normalized", Some(share.norm_shares));
                    j.raw("usage", used(id));
                    ratio(j, "usage_normalized", Some(share.norm_usage));
                    ratio(j, "effective_usage", Some(share.effective_usage));
                    j.obj("fairshare", |j| {
                        ratio(j, "level", share.level_fs);
                        ratio(j, "factor", share.factor);
                    });
                    j.obj("tres", |j| {
                        j.arr("usage", |j| {
                            for (name, amount) in usage.into_iter().flat_map(|u| &u.tres) {
                                j.obj("", |j| {
                                    j.str("name", name);
                                    j.raw("value", *amount as f64 / PER_SECOND as f64);
                                });
                            }
                        });
                        let group = assoc.limits.tres.get(&Amount::GrpTresMins);
                        for (label, values, scale) in [
                            ("group_minutes", group, 1),
                            ("run_seconds", remaining.get(&id).copied(), 60),
                        ] {
                            j.arr(label, |j| {
                                for (name, value) in values.into_iter().flatten() {
                                    j.obj("", |j| {
                                        j.str("name", name);
                                        limits::number(
                                            j,
                                            "value",
                                            Some(value.saturating_mul(scale)),
                                        );
                                    });
                                }
                            });
                        }
                    });
                });
            }
        });
        j.raw("total_shares", total);
    });
    Ok(())
}
