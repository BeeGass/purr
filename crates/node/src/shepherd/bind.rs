//! Which CPUs of its job each task of a step is bound to, as `srun --cpu-bind` says, which
//! reaches the node as `SLURM_CPU_BIND` in the step's environment (see `srun(1)`).

use std::collections::BTreeSet;

use crate::hardware::{Domains, Topology};
use purr_core::binding::List;

mod sockets;
pub(super) use sockets::socket_masks;

/// How the tasks of a step are bound.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    /// As Slurm does by itself: each to its cores or threads, where the tasks fit them
    /// exactly, and not at all otherwise.
    Auto,
    None,
    Cores,
    Threads,
    Sockets,
    Domains,
    /// CPU maps and masks.
    Listed(List),
    /// NUMA domain maps and masks.
    DomainList(List),
}

/// What `SLURM_CPU_BIND` asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Binding {
    pub(super) kind: Kind,
    pub(super) verbose: bool,
}

/// Reads a value of `SLURM_CPU_BIND`, such as `verbose,cores` or `mask_cpu:0x3,0xc`. What is
/// not known is left to happen as by itself.
pub(super) fn parse(value: &str) -> Binding {
    let mut binding = Binding {
        kind: Kind::Auto,
        verbose: false,
    };
    let value = value.to_ascii_lowercase();
    let mut rest = value.as_str();
    while !rest.is_empty() {
        // A list takes all that follows it, and starts over on every node.
        if let Some((kind, list)) = rest.split_once(':')
            && matches!(kind, "map_cpu" | "mask_cpu" | "map_ldom" | "mask_ldom")
        {
            let requested = List::parse(list, kind.starts_with("mask"));
            let form = if kind.ends_with("ldom") {
                Kind::DomainList
            } else {
                Kind::Listed
            };
            binding.kind = requested.map_or(Kind::Auto, form);
            break;
        }
        let (word, after) = rest.split_once(',').unwrap_or((rest, ""));
        rest = after;
        match word {
            "v" | "verbose" => binding.verbose = true,
            "q" | "quiet" => binding.verbose = false,
            "no" | "none" => binding.kind = Kind::None,
            "core" | "cores" => binding.kind = Kind::Cores,
            "thread" | "threads" => binding.kind = Kind::Threads,
            "sockets" => binding.kind = Kind::Sockets,
            "ldoms" | "rank_ldom" => binding.kind = Kind::Domains,
            _ => {}
        }
    }
    binding
}

/// What a step has to bind its tasks of one node with.
pub(super) struct Room<'a> {
    /// The tasks, and the CPUs each is to have.
    pub(super) tasks: u32,
    pub(super) per_task: u32,
    /// The CPUs the step holds here.
    pub(super) cpus: u32,
    /// The CPU topology as the node sees it, including sparse socket and domain IDs.
    pub(super) topology: &'a Topology,
    /// The cores of the job that no other step is bound to, each with its CPUs.
    pub(super) free: &'a [Vec<usize>],
}

/// Keep only free CPUs of this allocation, with the step's own CPU count as a ceiling.
/// Missing domains and occupied CPUs must never widen a binding to the whole machine.
fn domain_sets(
    domains: &Domains,
    room: &Room<'_>,
    list: Option<&List>,
) -> Result<Vec<Vec<usize>>, String> {
    let free: BTreeSet<_> = room.free.iter().flatten().copied().collect();
    let mut available = Domains::new();
    for (id, cpus) in domains {
        let selected: Vec<_> = cpus.iter().copied().filter(|c| free.contains(c)).collect();
        if !selected.is_empty() {
            available.insert(*id, selected);
        }
    }
    let limit = room.cpus as usize;
    let ids: Vec<_> = available.keys().copied().take(limit).collect();
    if ids.is_empty() {
        return Err("no CPUs of the requested domain are free".to_owned());
    }
    let selected = |rank: u32| match list {
        Some(list) => list.at(rank),
        None => std::slice::from_ref(&ids[rank as usize % ids.len()]),
    };
    let needed: BTreeSet<_> = (0..room.tasks).flat_map(selected).copied().collect();
    if needed.len() > limit {
        return Err("CPU domain binding exceeds the step's CPU count".to_owned());
    }
    // Divide a smaller step fairly over all requested domains. Take the
    // smallest domains first so that the rest can absorb the excess.
    let mut sizes = Vec::new();
    for id in needed {
        let Some(domain) = available.get(&id) else {
            return Err(format!(
                "CPU domain {id} is outside of the step's allocation"
            ));
        };
        sizes.push((domain.len(), id));
    }
    sizes.sort_unstable();
    let mut remaining = limit;
    for (index, &(size, id)) in sizes.iter().enumerate() {
        let count = size.min(remaining.div_ceil(sizes.len() - index));
        if let Some(cpus) = available.get_mut(&id) {
            cpus.truncate(count);
        }
        remaining -= count;
    }
    let cpus = |rank| {
        selected(rank)
            .iter()
            .flat_map(|id| available[id].iter().copied())
            .collect()
    };
    Ok((0..room.tasks).map(cpus).collect())
}

/// The CPUs of each task, none where they are not bound. An error says that the job cannot
/// have what was asked for.
pub(super) fn assign(kind: &Kind, room: &Room<'_>) -> Result<Option<Vec<Vec<usize>>>, String> {
    let tasks = room.tasks as usize;
    let each = room.per_task.max(1) as usize;
    let wanted = tasks * each;
    let cores = || room.free.to_vec();
    let threads = || room.free.iter().flatten().map(|&c| vec![c]).collect();
    // Task by task the next `each` units, around the list if there are too few.
    let dealt = |mut units: Vec<Vec<usize>>| {
        // A core can have multiple SMT siblings. Reserve one CPU in every
        // selected unit before filling any unit with additional siblings.
        let limit = room.cpus as usize;
        units.truncate(wanted.min(limit));
        let mut spare = limit - units.len();
        for unit in &mut units {
            unit.truncate(1 + spare);
            spare -= unit.len().saturating_sub(1);
        }
        (!units.is_empty()).then(|| {
            let task = |i: usize| {
                let mine = (0..each.min(units.len()))
                    .flat_map(|k| units[(i * each + k) % units.len()].clone());
                mine.collect::<BTreeSet<usize>>().into_iter().collect()
            };
            (0..tasks).map(task).collect()
        })
    };
    let free = || room.free.iter().flatten().copied().collect::<BTreeSet<_>>();
    let in_job = |cpus: &[usize], allowed: &BTreeSet<usize>| {
        let found: Vec<usize> = cpus
            .iter()
            .copied()
            .filter(|c| allowed.contains(c))
            .collect();
        if found.is_empty() {
            Err("CPU binding outside of the job's allocation".to_owned())
        } else {
            Ok(found)
        }
    };
    match kind {
        Kind::None => Ok(None),
        Kind::Cores => Ok(dealt(cores())),
        Kind::Threads => Ok(dealt(threads())),
        Kind::Listed(sets) => {
            let allowed = free();
            let each_task = (0..room.tasks).map(|i| in_job(sets.at(i), &allowed));
            let mut masks = each_task.collect::<Result<Vec<_>, _>>()?;
            let limit = room.cpus as usize;
            // Preserve named CPUs first. Limit extra bits in a wide mask
            // without letting the first rank consume the others' entire share.
            let mut selected = BTreeSet::new();
            let mut narrowest: Vec<_> = masks.iter().collect();
            narrowest.sort_by_key(|m| m.len());
            for mask in narrowest {
                if !mask.iter().any(|c| selected.contains(c)) {
                    selected.insert(mask[0]);
                }
            }
            if selected.len() > limit {
                return Err("CPU binding exceeds the step's CPU count".to_owned());
            }
            for &cpu in masks.iter().flatten() {
                if selected.len() == limit {
                    break;
                }
                selected.insert(cpu);
            }
            for mask in &mut masks {
                mask.retain(|c| selected.contains(c));
            }
            Ok(Some(masks))
        }
        Kind::Sockets => domain_sets(&room.topology.packages, room, None).map(Some),
        Kind::Domains => domain_sets(&room.topology.domains, room, None).map(Some),
        Kind::DomainList(list) => domain_sets(&room.topology.domains, room, Some(list)).map(Some),
        Kind::Auto => {
            let held = room.cpus.div_ceil(u32::from(room.topology.threads.max(1))) as usize;
            let units: Vec<Vec<usize>> = if wanted == held {
                cores()
            } else if wanted == room.cpus as usize {
                threads()
            } else {
                return Ok(None);
            };
            // Never two tasks on one of them by itself.
            Ok(dealt(units).filter(|_: &Vec<Vec<usize>>| room.free.len() >= wanted.min(held)))
        }
    }
}

/// The mask of a set of CPUs as `--cpu-bind=verbose` shows it.
pub(super) fn mask(cpus: &[usize]) -> String {
    let top = cpus.iter().max().copied().unwrap_or(0);
    let digit = |place: usize| {
        let bits = (0..4).filter(|bit| cpus.contains(&(place * 4 + bit)));
        let value: u32 = bits.map(|bit| 1 << bit).sum();
        std::char::from_digit(value, 16).unwrap_or('0')
    };
    let digits: String = (0..=top / 4).rev().map(digit).collect();
    format!("0x{digits}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(value: &str) -> Kind {
        parse(value).kind
    }

    #[test]
    fn what_srun_accepts_is_read() {
        assert_eq!(kind(""), Kind::Auto);
        assert_eq!(
            parse("verbose,cores"),
            Binding {
                kind: Kind::Cores,
                verbose: true
            }
        );
        assert!(!parse("v,q,none").verbose);
        assert_eq!((kind("no"), kind("THREADS")), (Kind::None, Kind::Threads));
        assert_eq!(
            kind("quiet,map_cpu:0,2,0x1f"),
            Kind::Listed(List::parse("0,2,31", false).unwrap())
        );
        assert_eq!(kind("sockets"), Kind::Sockets);
        assert_eq!(kind("rank_ldom"), Kind::Domains);
        assert_eq!(
            kind("mask_ldom:3*2,c"),
            Kind::DomainList(List::parse("3*2,c", true).unwrap())
        );
        for unknown in ["unknown", "map_cpu:x", "mask_cpu:0x0", "map_cpu:1*0"] {
            assert_eq!(kind(unknown), Kind::Auto, "{unknown}");
        }
    }

    /// A job of four cores with two threads each, as the kernel numbers them on many machines.
    fn assign_with(kind: Kind, tasks: u32, per_task: u32, cpus: u32) -> Option<Vec<Vec<usize>>> {
        let free = [vec![0, 4], vec![1, 5], vec![2, 6], vec![3, 7]];
        let room = Room {
            tasks,
            per_task,
            cpus,
            topology: &Topology {
                threads: 2,
                ..Topology::default()
            },
            free: &free,
        };
        assign(&kind, &room).unwrap()
    }

    #[test]
    fn tasks_that_fit_cores_or_threads_are_bound_to_them_by_themselves() {
        // Four tasks over four cores.
        let cores = assign_with(Kind::Auto, 4, 1, 8).unwrap();
        assert_eq!(cores, [vec![0, 4], vec![1, 5], vec![2, 6], vec![3, 7]]);
        // Two tasks of two cores.
        let pairs = assign_with(Kind::Auto, 2, 2, 8).unwrap();
        assert_eq!(pairs, [vec![0, 1, 4, 5], vec![2, 3, 6, 7]]);
        // Eight tasks over eight threads.
        let threads = assign_with(Kind::Auto, 8, 1, 8).unwrap();
        assert_eq!(threads[0..3], [vec![0], vec![4], vec![1]]);
        // Three tasks fit neither.
        assert_eq!(assign_with(Kind::Auto, 3, 1, 8), None);
        // More cores than the job has free are not shared out by itself.
        assert_eq!(assign_with(Kind::Auto, 6, 1, 12), None);
    }

    #[test]
    fn asked_for_bindings_go_round_what_there_is() {
        assert_eq!(assign_with(Kind::None, 2, 1, 8), None);
        let cores = assign_with(Kind::Cores, 6, 1, 8).unwrap();
        assert_eq!(cores[3..], [vec![3, 7], vec![0, 4], vec![1, 5]]);
        let threads = assign_with(Kind::Threads, 2, 3, 8).unwrap();
        assert_eq!(threads, [vec![0, 1, 4], vec![2, 5, 6]]);
        let map = assign_with(kind("map_cpu:5,1"), 3, 1, 8).unwrap();
        assert_eq!(map, [vec![5], vec![1], vec![5]]);
        let masks = assign_with(kind("mask_cpu:202"), 1, 1, 8).unwrap();
        assert_eq!(masks, [vec![1]], "only what the job has");
    }

    #[test]
    fn single_cpu_steps_take_distinct_siblings_of_one_smt_core() {
        let topology = Topology {
            threads: 2,
            ..Topology::default()
        };
        let free = [vec![3, 11]];
        let room = Room {
            tasks: 1,
            per_task: 1,
            cpus: 1,
            topology: &topology,
            free: &free,
        };
        for mode in ["", "cores", "threads", "mask_cpu:808"] {
            let first = assign(&kind(mode), &room).unwrap().unwrap();
            assert_eq!(first, [vec![3]], "{mode}");
            let next = Room {
                free: &[vec![11]],
                ..room
            };
            let second = assign(&kind(mode), &next).unwrap().unwrap();
            assert_eq!(second, [vec![11]], "{mode}");
        }
        let both = Room {
            tasks: 2,
            cpus: 2,
            ..room
        };
        assert_eq!(
            assign(&kind("mask_cpu:808,800"), &both).unwrap().unwrap(),
            [vec![3, 11], vec![11]]
        );
        assert_eq!(
            assign_with(kind("cores"), 2, 1, 3),
            Some(vec![vec![0, 4], vec![1]])
        );
    }

    #[test]
    fn a_binding_outside_the_job_is_refused() {
        let free = [vec![0]];
        let room = Room {
            tasks: 1,
            per_task: 1,
            cpus: 1,
            topology: &Topology::default(),
            free: &free,
        };
        assert!(assign(&kind("map_cpu:3"), &room).is_err());
        let none = Room { free: &[], ..room };
        assert_eq!(assign(&Kind::Cores, &none), Ok(None));
        assert_eq!(assign(&Kind::Auto, &none), Ok(None));
    }

    #[test]
    fn sockets_and_domains_keep_sparse_ids_and_share_only_the_step_cpus() {
        let topology = Topology {
            packages: [(1, vec![0, 1, 8, 9]), (5, vec![3, 7, 11, 15])].into(),
            domains: [(2, vec![0, 8]), (4, vec![1, 9]), (8, vec![3, 7, 11, 15])].into(),
            ..Topology::default()
        };
        let free = [vec![1, 9], vec![3, 11], vec![7]];
        let room = Room {
            tasks: 3,
            per_task: 1,
            cpus: 5,
            topology: &topology,
            free: &free,
        };
        let resolve = |name| assign(&kind(name), &room).unwrap().unwrap();
        for name in ["sockets", "ldoms", "rank_ldom"] {
            assert_eq!(resolve(name), [vec![1, 9], vec![3, 7, 11], vec![1, 9]]);
        }
        assert_eq!(
            resolve("map_ldom:8*2,4"),
            [vec![3, 7, 11], vec![3, 7, 11], vec![1, 9]]
        );
        assert_eq!(resolve("mask_ldom:110")[0], [1, 9, 3, 7, 11]);
        assert!(assign(&kind("map_ldom:2"), &room).is_err());
        let smaller = Room {
            cpus: 2,
            tasks: 2,
            ..room
        };
        assert_eq!(
            assign(&Kind::Sockets, &smaller).unwrap().unwrap(),
            [vec![1], vec![3]]
        );
    }

    #[test]
    fn masks_are_shown_in_hexadecimal() {
        assert_eq!(mask(&[0]), "0x1");
        assert_eq!(mask(&[0, 1, 4]), "0x13");
        assert_eq!(mask(&[68]), "0x100000000000000000");
        assert_eq!(mask(&[]), "0x0");
    }
}
