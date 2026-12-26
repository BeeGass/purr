//! Which CPUs of its job each task of a step is bound to, as `srun --cpu-bind` says, which
//! reaches the node as `SLURM_CPU_BIND` in the step's environment (see `srun(1)`).

use std::collections::BTreeSet;

/// Most tasks a repetition such as `0x3*4` can stand for.
const REPEATED: usize = 1 << 16;

/// How the tasks of a step are bound.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    /// As Slurm does by itself: each to its cores or threads, where the tasks fit them
    /// exactly, and not at all otherwise.
    Auto,
    None,
    Cores,
    Threads,
    /// To a CPU each, listed for the tasks of the node in turn.
    Map(Vec<usize>),
    /// The same with sets of CPUs.
    Mask(Vec<Vec<usize>>),
}

/// What `SLURM_CPU_BIND` asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Binding {
    pub(super) kind: Kind,
    pub(super) verbose: bool,
}

/// Each element of a list with its repetitions, such as `3*2`.
fn repeated(list: &str) -> impl Iterator<Item = &str> {
    let items = list.split(',').flat_map(|item| {
        let (value, times) = match item.split_once('*') {
            Some((value, times)) => (value, times.parse().unwrap_or(1)),
            None => (item, 1),
        };
        std::iter::repeat_n(value, times.min(REPEATED))
    });
    items.take(REPEATED)
}

/// A CPU number, decimal or with `0x`.
fn number(text: &str) -> Option<usize> {
    match text.strip_prefix("0x") {
        Some(hex) => usize::from_str_radix(hex, 16).ok(),
        None => text.parse().ok(),
    }
}

/// The CPUs of a hexadecimal mask, with or without `0x`.
fn cpus_of(mask: &str) -> Option<Vec<usize>> {
    let digits = mask.strip_prefix("0x").unwrap_or(mask);
    let mut cpus = Vec::new();
    for (place, digit) in digits.chars().rev().enumerate().take(REPEATED / 4) {
        let value = digit.to_digit(16)?;
        cpus.extend(
            (0..4)
                .filter(|bit| value >> bit & 1 != 0)
                .map(|bit| place * 4 + bit),
        );
    }
    (!cpus.is_empty()).then_some(cpus)
}

/// Reads a value of `SLURM_CPU_BIND`, such as `verbose,cores` or `mask_cpu:0x3,0xc`. What is
/// not known is left to happen as by itself.
pub(super) fn parse(value: &str) -> Binding {
    let mut binding = Binding {
        kind: Kind::Auto,
        verbose: false,
    };
    let mut rest = value;
    while !rest.is_empty() {
        // A list takes all that follows it.
        if let Some(list) = rest.strip_prefix("map_cpu:") {
            let cpus: Option<Vec<usize>> = repeated(list).map(number).collect();
            binding.kind = cpus.map_or(Kind::Auto, Kind::Map);
            break;
        }
        if let Some(list) = rest.strip_prefix("mask_cpu:") {
            let masks: Option<Vec<Vec<usize>>> = repeated(list).map(cpus_of).collect();
            binding.kind = masks.map_or(Kind::Auto, Kind::Mask);
            break;
        }
        let (word, after) = rest.split_once(',').unwrap_or((rest, ""));
        rest = after;
        match word.to_ascii_lowercase().as_str() {
            "v" | "verbose" => binding.verbose = true,
            "q" | "quiet" => binding.verbose = false,
            "no" | "none" => binding.kind = Kind::None,
            "core" | "cores" => binding.kind = Kind::Cores,
            "thread" | "threads" => binding.kind = Kind::Threads,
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
    /// Threads per core of the node.
    pub(super) threads: u32,
    /// The cores of the job that no other step is bound to, each with its CPUs.
    pub(super) free: &'a [Vec<usize>],
    /// Every CPU of the job.
    pub(super) job: &'a [usize],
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
    let dealt = |units: Vec<Vec<usize>>| {
        (!units.is_empty()).then(|| {
            let task = |i: usize| {
                let mine = (0..each).flat_map(|k| units[(i * each + k) % units.len()].clone());
                mine.collect::<BTreeSet<usize>>().into_iter().collect()
            };
            (0..tasks).map(task).collect()
        })
    };
    let in_job = |cpus: &[usize]| {
        let found: Vec<usize> = cpus
            .iter()
            .copied()
            .filter(|c| room.job.contains(c))
            .collect();
        if found.is_empty() {
            Err("CPU binding outside of the job's allocation".to_owned())
        } else {
            Ok(found)
        }
    };
    let listed = |sets: &[Vec<usize>]| {
        let each_task = (0..tasks).map(|i| in_job(&sets[i % sets.len()]));
        each_task.collect::<Result<Vec<_>, _>>().map(Some)
    };
    match kind {
        Kind::None => Ok(None),
        Kind::Cores => Ok(dealt(cores())),
        Kind::Threads => Ok(dealt(threads())),
        Kind::Map(cpus) => listed(&cpus.iter().map(|&c| vec![c]).collect::<Vec<_>>()),
        Kind::Mask(masks) => listed(masks),
        Kind::Auto => {
            let held = room.cpus.div_ceil(room.threads.max(1)) as usize;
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
        assert_eq!(kind("quiet,map_cpu:0,2,0x1f"), Kind::Map(vec![0, 2, 31]));
        assert_eq!(
            kind("mask_cpu:0x3*2,c,100000000000000000"),
            Kind::Mask(vec![vec![0, 1], vec![0, 1], vec![2, 3], vec![68]])
        );
        for unknown in ["sockets", "rank_ldom", "map_cpu:x", "mask_cpu:0x0"] {
            assert_eq!(kind(unknown), Kind::Auto, "{unknown}");
        }
    }

    /// A job of four cores with two threads each, as the kernel numbers them on many machines.
    fn assign_with(kind: Kind, tasks: u32, per_task: u32, cpus: u32) -> Option<Vec<Vec<usize>>> {
        let free = [vec![0, 4], vec![1, 5], vec![2, 6], vec![3, 7]];
        let job: Vec<usize> = (0..8).collect();
        let room = Room {
            tasks,
            per_task,
            cpus,
            threads: 2,
            free: &free,
            job: &job,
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
        let map = assign_with(Kind::Map(vec![5, 1]), 3, 1, 8).unwrap();
        assert_eq!(map, [vec![5], vec![1], vec![5]]);
        let masks = assign_with(Kind::Mask(vec![vec![1, 9]]), 1, 1, 8).unwrap();
        assert_eq!(masks, [vec![1]], "only what the job has");
    }

    #[test]
    fn a_binding_outside_the_job_is_refused() {
        let free = [vec![0]];
        let room = Room {
            tasks: 1,
            per_task: 1,
            cpus: 1,
            threads: 1,
            free: &free,
            job: &[0],
        };
        assert!(assign(&Kind::Map(vec![3]), &room).is_err());
        let none = Room { free: &[], ..room };
        assert_eq!(assign(&Kind::Cores, &none), Ok(None));
        assert_eq!(assign(&Kind::Auto, &none), Ok(None));
    }

    #[test]
    fn masks_are_shown_in_hexadecimal() {
        assert_eq!(mask(&[0]), "0x1");
        assert_eq!(mask(&[0, 1, 4]), "0x13");
        assert_eq!(mask(&[68]), "0x100000000000000000");
        assert_eq!(mask(&[]), "0x0");
    }
}
