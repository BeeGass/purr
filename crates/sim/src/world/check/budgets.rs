//! Reconstruct every mandatory charge from the job and the site configuration.
//! No scheduler pool indices, grant routine or rebinding logic enter this check.

use std::collections::BTreeMap;

use purr_core::budget::{Demand, Domain, PREFIX};
use purr_core::ids::{JobId, PartIdx};
use purr_core::job::{Alloc, Job};
use purr_core::machine::Core;
use purr_core::state::State;

/// Pool name to (required amount, total). A dimension with no applicable
/// domain may have been removed while the job was running.
#[derive(Default)]
struct Claims {
    amounts: BTreeMap<String, (u32, u32)>,
    uncovered: bool,
}

fn claims(domains: &[Domain], part: &str, declared: Demand) -> Claims {
    let mut result = Claims::default();
    let mut dimension = |suffix: &str, rate: fn(&Demand) -> u32| {
        let mut missing = rate(&declared) > 0;
        for site in domains {
            let total = rate(&site.limit);
            if total == 0 || !site.partitions.iter().any(|name| name == part) {
                continue;
            }
            missing = false;
            let needed = rate(&site.floor).max(rate(&declared));
            if needed > 0 {
                let key = format!("{PREFIX}{}.{suffix}", site.name);
                result.amounts.insert(key, (needed, total));
            }
        }
        result.uncovered |= missing;
    };
    dimension("watts", |d| d.watts);
    dimension("io_mibps", |d| d.io_mibps);
    dimension("network_mbps", |d| d.network_mbps);
    dimension("metadata_ops", |d| d.metadata_ops);
    dimension("nvme_mib", |d| d.nvme_mib);
    result
}

impl Claims {
    fn fits(&self, mut used: impl FnMut(&str) -> u64) -> bool {
        !self.uncovered
            && self
                .amounts
                .iter()
                .all(|(name, &(amount, limit))| used(name) + u64::from(amount) <= u64::from(limit))
    }

    fn check(&self, list: &[(String, u32)]) -> Result<(), String> {
        let mut seen = 0;
        for (name, count) in list.iter().filter(|(name, _)| name.starts_with(PREFIX)) {
            if self.amounts.get(name).map(|c| c.0) != Some(*count) {
                return Err(format!(
                    "unexpected {name}:{count}, expected {:?}",
                    self.amounts
                ));
            }
            seen += 1;
        }
        if seen != self.amounts.len()
            || self
                .amounts
                .keys()
                .any(|name| !list.iter().any(|(held, _)| held == name))
        {
            return Err(format!(
                "missing or repeated charge in {list:?}, expected {:?}",
                self.amounts
            ));
        }
        Ok(())
    }
}

fn requested<'a>(core: &'a Core, job: &'a Job) -> impl Iterator<Item = Claims> + 'a {
    let domains = &core.config().params.budgets;
    job.parts.iter().filter_map(|part| {
        let p = core.part_config(*part)?;
        Some(claims(domains, &p.name, job.spec.res.budget()))
    })
}

/// A job blocked in one partition could still get its place in another.
pub(super) fn possible(core: &Core, job: &Job, now: bool) -> bool {
    if core.config().params.budgets.is_empty() {
        return job.spec.res.budget() == Demand::default();
    }
    requested(core, job).any(|c| {
        c.fits(|name| {
            if now {
                held(core.state(), name, None)
            } else {
                0
            }
        })
    })
}

/// Whether some applicable partition asks for a pool selected by `wanted`.
pub(super) fn takes(core: &Core, job: &Job, mut wanted: impl FnMut(&str) -> bool) -> bool {
    !core.config().params.budgets.is_empty()
        && requested(core, job).any(|c| c.amounts.keys().any(|key| wanted(key)))
}

/// Count each allocation once, even during cleanup or suspension. History
/// and old attempts still have an allocation but hold no resources.
fn held(st: &State, name: &str, except: Option<JobId>) -> u64 {
    st.jobs
        .iter()
        .filter(|j| j.holds_resources() && Some(j.id) != except)
        .filter_map(|j| j.alloc.as_ref())
        .flat_map(|a| &a.licenses)
        .filter(|(key, _)| key == name)
        .map(|(_, n)| u64::from(*n))
        .sum()
}

fn check(
    core: &Core,
    st: &State,
    job: &Job,
    part: PartIdx,
    alloc: &Alloc,
) -> Result<Claims, String> {
    let name = st
        .part_names
        .get(part.idx())
        .ok_or_else(|| format!("unknown partition {part}"))?;
    let mut expected = claims(&core.config().params.budgets, name, job.spec.res.budget());
    let policy = &core.config().params.node;
    let hardware = policy.hardware.iter().find(|p| {
        &p.partition == name
            && job
                .spec
                .res
                .hardware_profile()
                .map_or(p.default, |n| n == p.name)
    });
    if let Some(profile) = hardware {
        for pool in &policy.memory_pools {
            if pool
                .profiles
                .iter()
                .any(|(p, n)| p == name && n == &profile.name)
            {
                let each = profile.attach_mib.ok_or("unpriced memory attachment")?;
                let total = u64::from(each) * alloc.nodes.len() as u64;
                let charge = u32::try_from(total).map_err(|_| "memory charge overflows")?;
                let key = format!("purr.budget.cxl.{}.attached_mib", pool.name);
                expected.amounts.insert(key, (charge, pool.capacity_mib));
            }
        }
    }
    expected
        .check(&alloc.licenses)
        .map_err(|why| format!("job {} in {name}: {why}", job.id))?;
    Ok(expected)
}

/// Called on replay immediately after a start or a replacement of licences.
/// A lower capacity can leave debt on existing jobs, never on a new grant.
pub(super) fn granted(core: &Core, st: &State, job: &Job, started: bool) -> Result<(), String> {
    let ([part], Some(alloc)) = (&job.parts[..], &job.alloc) else {
        return Err(format!("job {} has no allocated partition", job.id));
    };
    if !job.holds_resources() {
        return Err(format!("job {} received a charge after release", job.id));
    }
    let expected = check(core, st, job, *part, alloc)?;
    if started && !expected.fits(|name| held(st, name, Some(job.id))) {
        return Err(format!(
            "job {} exceeds its available budgets: {:?}",
            job.id, expected.amounts
        ));
    }
    Ok(())
}

/// Catch a missing change event even if no further job starts after a reload.
pub(in crate::world) fn rebound(core: &Core, replay: &State) -> Result<(), String> {
    for job in replay.jobs.iter().filter(|j| j.holds_resources()) {
        granted(core, replay, job, false)?;
    }
    Ok(())
}

/// An owner waiting for guests already has a place in the scheduler. Its
/// charge is additional to every running job and every other such owner.
pub(in crate::world) fn arriving(core: &Core) -> Result<(), String> {
    if core.config().params.budgets.is_empty() {
        return Ok(());
    }
    let mut reserved = BTreeMap::<String, u64>::new();
    let state = core.state();
    for job in state.jobs.iter() {
        let Some(start) = core.scheduler().arrival(job.id) else {
            continue;
        };
        let expected = check(core, state, job, start.part, &start.alloc)?;
        if !expected
            .fits(|name| held(state, name, None) + reserved.get(name).copied().unwrap_or_default())
        {
            return Err(format!(
                "job {} was promised unavailable capacity: {:?}",
                job.id, expected.amounts
            ));
        }
        for (name, (n, _)) in expected.amounts {
            *reserved.entry(name).or_default() += u64::from(n);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn domain(name: &str, limit: u32, floor: u32) -> Domain {
        Domain {
            name: name.into(),
            partitions: vec!["main".into()],
            limit: Demand {
                watts: limit,
                ..Demand::default()
            },
            floor: Demand {
                watts: floor,
                ..Demand::default()
            },
        }
    }

    #[test]
    fn a_software_alternative_cannot_replace_a_second_charge() {
        let site = [domain("rack", 80, 30), domain("room", 100, 5)];
        let asks = Demand {
            watts: 15,
            ..Demand::default()
        };
        let expected = claims(&site, "main", asks);
        let rack = ("purr.budget.rack.watts".to_owned(), 30);
        let room = ("purr.budget.room.watts".to_owned(), 15);
        let software = ("tool".to_owned(), 1);
        expected
            .check(&[software.clone(), rack.clone(), room.clone()])
            .unwrap();
        assert!(expected.check(&[software, room.clone()]).is_err());
        assert!(expected.check(&[room.clone(), room.clone()]).is_err());
        assert!(expected.check(&[room, (rack.0, 15)]).is_err());
        assert!(expected.fits(|_| 50));
        assert!(!expected.fits(|_| 51));
        assert!(!claims(&site, "other", asks).fits(|_| 0));
    }

    #[test]
    fn a_lower_limit_preserves_existing_debt_and_refuses_new_charges() {
        let asks = Demand {
            watts: 90,
            ..Demand::default()
        };
        let lower = [domain("new", 60, 25)];
        let surviving = claims(&lower, "main", asks);
        let stale = [("purr.budget.old.watts".to_owned(), 90)];
        assert!(surviving.check(&stale).is_err());
        surviving
            .check(&[("purr.budget.new.watts".into(), 90)])
            .unwrap();
        assert!(!surviving.fits(|_| 0));
        let bare = claims(&lower, "main", Demand::default());
        assert!(!bare.fits(|_| 90));
        assert!(!bare.fits(|_| 5_000_000_000));
        assert!(bare.fits(|_| 0));
    }
}
