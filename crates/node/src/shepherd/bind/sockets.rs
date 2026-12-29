//! Strict placement never widens a failed CPU mask. Resolve the measured
//! packages after the job, active steps and the effective cpuset intersect.
use super::{Kind, Room};
use purr_core::sockets::{Slots, deal};
use std::collections::{BTreeMap, BTreeSet};

/// Masks in local rank order. A socket mask covers its part of this step,
/// whereas a core or thread mask is private to one rank.
pub(in crate::shepherd) fn socket_masks(
    kind: &Kind,
    room: &Room<'_>,
    cap: u32,
    one: bool,
) -> Result<Vec<Vec<usize>>, String> {
    if !matches!(
        kind,
        Kind::Auto | Kind::Sockets | Kind::Cores | Kind::Threads
    ) {
        return Err("socket placement needs socket, core or thread binding".into());
    }
    if !room.topology.verified_packages
        || room.tasks == 0
        || room.per_task == 0
        || room
            .tasks
            .checked_mul(room.per_task)
            .is_none_or(|n| n > room.cpus)
    {
        return Err("unverified socket topology or insufficient step CPUs".into());
    }
    let mut packages = BTreeMap::<usize, Vec<usize>>::new();
    let separate = one || *kind == Kind::Cores;
    for core in room.free {
        let id = room
            .topology
            .package(core)
            .ok_or("unverified CPU package")?;
        let n = if separate { 1 } else { core.len() };
        packages
            .entry(id)
            .or_default()
            .extend(core.iter().take(n).copied());
    }
    let slots = Slots {
        threads: 1,
        per_rank: room.per_task,
        cap,
    };
    let sizes = packages
        .values()
        .map(|p| slots.capacity(p.len() as u32))
        .collect::<Vec<_>>();
    let ranks = deal(&sizes, room.tasks).ok_or("not enough free CPUs on the required sockets")?;
    let groups = packages
        .into_values()
        .zip(ranks)
        .filter(|(_, n)| *n > 0)
        .collect::<Vec<_>>();
    let mut masks = Vec::new();
    let mut spare = (room.cpus - room.tasks * room.per_task) as usize;
    let each = room.per_task as usize;
    for (cpus, n) in groups {
        let need = n as usize * each;
        match kind {
            Kind::Auto | Kind::Sockets => {
                let take = need + spare.min(cpus.len() - need);
                spare -= take - need;
                masks.extend(std::iter::repeat_n(cpus[..take].to_vec(), n as usize));
            }
            Kind::Cores
            | Kind::Threads
            | Kind::None
            | Kind::Domains
            | Kind::Listed(_)
            | Kind::DomainList(_) => {
                for chunk in cpus[..need].chunks_exact(each) {
                    let mut selected = chunk.to_vec();
                    if *kind == Kind::Cores && !one && spare != 0 {
                        for core in room
                            .free
                            .iter()
                            .filter(|c| c.first().is_some_and(|i| chunk.contains(i)))
                        {
                            let add = spare.min(core.len() - 1);
                            selected.extend_from_slice(&core[1..=add]);
                            spare -= add;
                        }
                    }
                    masks.push(selected);
                }
            }
        }
    }
    let used = masks.iter().flatten().collect::<BTreeSet<_>>();
    if used.len() > room.cpus as usize || masks.len() != room.tasks as usize {
        return Err("socket assignment exceeds the step grant".into());
    }
    Ok(masks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hardware::Topology;

    fn topology() -> Topology {
        Topology {
            verified_packages: true,
            sockets: 2,
            threads: 2,
            cores_per_socket: 2,
            cores: vec![vec![1, 8], vec![4, 11], vec![5, 13], vec![7, 17]],
            packages: [(2, vec![1, 8, 4, 11]), (9, vec![5, 13, 7, 17])].into(),
            ..Topology::default()
        }
    }

    #[test]
    fn socket_masks_use_sparse_packages_and_only_cpus_left_by_earlier_steps() {
        let t = topology();
        let free = vec![vec![4], vec![5, 13], vec![7]];
        let room = Room {
            tasks: 3,
            per_task: 1,
            cpus: 3,
            topology: &t,
            free: &free,
        };
        let masks = socket_masks(&Kind::Sockets, &room, 2, false).unwrap();
        assert_eq!(masks, [vec![4], vec![5, 13], vec![5, 13]]);
        assert_eq!(
            socket_masks(&Kind::Threads, &room, 2, true).unwrap(),
            [vec![4], vec![5], vec![7]]
        );
        assert!(socket_masks(&Kind::Auto, &room, 1, false).is_err());
        for k in [Kind::None, Kind::Domains] {
            assert!(socket_masks(&k, &room, 2, false).is_err());
        }
        let incomplete = Room {
            free: &[vec![4, 5]],
            ..room
        };
        assert!(socket_masks(&Kind::Sockets, &incomplete, 2, false).is_err());
    }

    #[test]
    fn socket_launch_matches_the_independent_capacity_of_every_restricted_cpu_set() {
        let t = topology();
        for bits in 0..256 {
            let mut at = 0u32;
            let free = t
                .cores
                .iter()
                .map(|core| {
                    core.iter()
                        .copied()
                        .filter(|_| {
                            at += 1;
                            bits & (1 << (at - 1)) != 0
                        })
                        .collect::<Vec<_>>()
                })
                .filter(|c| !c.is_empty())
                .collect::<Vec<_>>();
            let granted = free.iter().flatten().copied().collect::<BTreeSet<_>>();
            for per_task in 1..=3 {
                for cap in 1..=3 {
                    for tasks in 1..=7 {
                        let room = Room {
                            tasks,
                            per_task,
                            cpus: granted.len() as u32,
                            topology: &t,
                            free: &free,
                        };
                        let maximum = t
                            .packages
                            .values()
                            .map(|p| {
                                let n = p.iter().filter(|i| granted.contains(i)).count() as u32;
                                (n / per_task).min(cap)
                            })
                            .sum::<u32>();
                        let got = socket_masks(&Kind::Threads, &room, cap, false);
                        assert_eq!(got.is_ok(), tasks <= maximum);
                        if let Ok(masks) = got {
                            let selected = masks.iter().flatten().copied().collect::<BTreeSet<_>>();
                            assert_eq!(selected.len(), (tasks * per_task) as usize);
                            assert!(selected.is_subset(&granted));
                            assert!(masks.iter().all(|m| t.package(m).is_some()));
                            for id in t.packages.keys() {
                                assert!(
                                    masks.iter().filter(|m| t.package(m) == Some(*id)).count()
                                        <= cap as usize
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}
