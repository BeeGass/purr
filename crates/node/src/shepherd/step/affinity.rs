//! Resolve all task bindings on this node before starting the first task.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io;

use purr_core::binding::{Gpu, Memory, MemoryKind};
use purr_core::job::StepId;
use purr_core::step::StepNode;
use purr_sys::spawn::MemoryPolicy;

use super::{Placed, Step};
use crate::cgroup::Group;
use crate::env::Env;
use crate::hardware::{cpu_list, text};
use crate::shepherd::{Shepherd, bind};

/// The step can have a narrower cpuset than the shepherd that launches it.
fn effective(group: Option<&Group>, which: &str) -> Option<Vec<usize>> {
    let setting = group?.0.join(format!("cpuset.{which}.effective"));
    text(&setting).map(|s| cpu_list(&s))
}

fn memory_nodes(group: Option<&Group>) -> io::Result<Vec<usize>> {
    if let Some(nodes) = effective(group, "mems") {
        return Ok(nodes);
    }
    let status = std::fs::read_to_string("/proc/self/status")?;
    status
        .lines()
        .find_map(|l| l.strip_prefix("Mems_allowed_list:"))
        .map(cpu_list)
        .ok_or_else(|| io::Error::other("cannot determine permitted NUMA memory nodes"))
}

/// Explicit memory maps use physical node IDs. Neither a mixed mask nor a
/// preferred node may silently turn into a different policy under a cpuset.
fn policy(memory: &Memory, allowed: &[usize], local: u32) -> io::Result<Option<MemoryPolicy>> {
    let targets = match &memory.kind {
        MemoryKind::None => return Ok(None),
        MemoryKind::Local => return Ok(Some(MemoryPolicy::Local)),
        MemoryKind::Rank if allowed.is_empty() => {
            return Err(io::Error::other("no NUMA nodes available"));
        }
        MemoryKind::Rank => std::slice::from_ref(&allowed[local as usize % allowed.len()]),
        MemoryKind::Listed(list) => list.at(local),
    };
    if let Some(id) = targets.iter().find(|id| !allowed.contains(id)) {
        return Err(io::Error::other(format!(
            "NUMA memory node {id} is outside of the step's cpuset"
        )));
    }
    Ok(Some(if memory.prefer {
        MemoryPolicy::Prefer(targets[0])
    } else {
        MemoryPolicy::Bind(targets.to_vec())
    }))
}

fn verbosity(verbose: bool) -> &'static str {
    if verbose { "verbose" } else { "quiet" }
}

/// A batch script sees SBATCH_MEM_BIND and also passes the default to srun.
fn memory_env(env: &mut Env, prefix: &str, memory: &Memory, value: &str) {
    let (kind, list) = match memory.kind {
        MemoryKind::None => ("none", ""),
        MemoryKind::Rank => ("rank", ""),
        MemoryKind::Local => ("local", ""),
        MemoryKind::Listed(_) => {
            let (kind, list) = value.split_once(':').unwrap_or_default();
            let kind = if kind.ends_with("map_mem") {
                "map_mem:"
            } else {
                "mask_mem:"
            };
            (kind, list)
        }
    };
    env.set(prefix, value);
    env.set(&format!("{prefix}_TYPE"), kind);
    env.set(&format!("{prefix}_LIST"), list);
    env.set(&format!("{prefix}_VERBOSE"), verbosity(memory.verbose));
    env.set(
        &format!("{prefix}_PREFER"),
        if memory.prefer { "prefer" } else { "" },
    );
}

fn gpu_request(env: &Env) -> io::Result<Option<(Gpu, bool)>> {
    let tres = env.get("SLURM_TRES_BIND").unwrap_or_default();
    let tres = String::from_utf8_lossy(tres).to_ascii_lowercase();
    let mut gpu = tres.split('+').filter_map(|v| v.strip_prefix("gres/gpu:"));
    let first = gpu.next();
    if gpu.next().is_some() {
        return Err(io::Error::other("duplicate GPU bindings"));
    }
    let inherited = env
        .get("SLURM_GPU_BIND")
        .map(|v| String::from_utf8_lossy(v).to_ascii_lowercase());
    first
        .or(inherited.as_deref())
        .map(|v| Gpu::parse(v).ok_or_else(|| io::Error::other("invalid GPU binding")))
        .transpose()
}

impl Shepherd {
    /// Where each task runs. A batch script keeps the job's CPUs and GPUs.
    pub(super) fn place(
        &mut self,
        step: &mut Step,
        here: StepNode,
        env: &mut Env,
    ) -> io::Result<Vec<Placed>> {
        let batch = step.plan.id == StepId::Batch;
        let request = Env::from_block(&step.plan.env);
        let value = request.get("SLURM_CPU_BIND").filter(|_| !batch);
        let mut binding = bind::parse(&String::from_utf8_lossy(value.unwrap_or_default()));
        if batch {
            binding.kind = bind::Kind::None;
        }
        let alloc = &self.info.alloc.nodes[self.rank];
        let topology = &self.order.topology;
        let specialized = self.specialized();
        let mut job = topology.application_cpus(
            alloc,
            self.info.select,
            self.info.spec.res.specialization(),
            self.order.params.specialization.as_ref(),
        )?;
        let socket = self.info.spec.res.socket_placement();
        let allowed = effective(step.group.as_ref(), "cpus").or_else(|| {
            (socket.is_some() || specialized)
                .then(|| effective(self.group.as_ref(), "cpus"))
                .flatten()
        });
        if specialized && (allowed.as_ref() != Some(&job) || here.cpus > alloc.usable_cpus()) {
            return Err(io::Error::other(
                "specialized cpuset is missing, changed or too small",
            ));
        }
        if socket.is_some()
            && allowed.is_none()
            && self.order.cgroups.as_ref().is_some_and(|tree| tree.cpuset)
            && self.order.params.constrain_cores
        {
            return Err(io::Error::other(
                "cannot verify the socket grant's permitted CPU set",
            ));
        }
        if let Some(allowed) = allowed {
            job.retain(|c| allowed.contains(c));
            if job.is_empty() && alloc.cpus > 0 {
                return Err(io::Error::other(
                    "no allocated CPU is available in the step's cpuset",
                ));
            }
        }
        if socket.is_some() && job.len() != alloc.usable_cpus() as usize {
            return Err(io::Error::other(
                "socket grant is no longer inside the permitted CPU set",
            ));
        }
        // The daemon's topology already excludes CPUs outside its own allowed set.
        let taken: BTreeSet<usize> = self
            .steps
            .values()
            .filter(|s| !s.recorded && !s.claim.is_empty() && !s.plan.overlap && !step.plan.overlap)
            .flat_map(|s| s.bound.iter().copied())
            .collect();
        let free: Vec<Vec<usize>> = topology
            .cores
            .iter()
            .map(|core| {
                let usable = |c: &usize| job.contains(c) && !taken.contains(c);
                core.iter().copied().filter(usable).collect::<Vec<_>>()
            })
            .filter(|core| !core.is_empty())
            .collect();
        let room = bind::Room {
            tasks: here.tasks,
            per_task: step.plan.cpus_per_task.unwrap_or(1),
            cpus: here.cpus,
            topology,
            free: &free,
        };
        if specialized
            && let bind::Kind::Listed(list) = &binding.kind
            && (0..here.tasks).any(|task| list.at(task).iter().any(|cpu| !job.contains(cpu)))
        {
            return Err(io::Error::other("CPU map includes a reserved CPU"));
        }
        let resolved = if let Some(socket) = socket.filter(|_| !batch) {
            if step.plan.tasks.overcommit {
                return Err(io::Error::other(
                    "overcommit conflicts with socket placement",
                ));
            }
            bind::socket_masks(
                &binding.kind,
                &room,
                socket.tasks,
                self.info.spec.res.one_thread_per_core,
            )
            .map(Some)
        } else {
            bind::assign(&binding.kind, &room)
        };
        let sets = match resolved {
            Ok(sets) => sets,
            // Preserve the established warning for a CPU map inherited from
            // another job. A requested domain must exist in the allocation.
            Err(why)
                if !specialized
                    && socket.is_none()
                    && matches!(binding.kind, bind::Kind::Listed(_)) =>
            {
                let line = format!("slurmstepd: warning: {why}: the tasks are not bound\n");
                step.tell(&mut self.watcher, self.rank, &line);
                None
            }
            Err(why) => return Err(io::Error::other(why)),
        };
        let mut assigned: BTreeSet<usize> = sets.iter().flatten().flatten().copied().collect();
        // A partial step still owns a CPU set when its tasks are not bound
        // individually. Keep the unbound fallback inside this same set.
        let partial = !batch && here.cpus < alloc.usable_cpus();
        if partial {
            for &cpu in free.iter().flatten() {
                if assigned.len() == here.cpus as usize {
                    break;
                }
                assigned.insert(cpu);
            }
            if assigned.len() != here.cpus as usize || assigned.is_empty() {
                return Err(io::Error::other("cannot assign the step's CPU count"));
            }
        }
        step.bound = assigned.into_iter().collect();
        if partial
            && self.order.params.constrain_cores
            && self.order.cgroups.as_ref().is_some_and(|tree| tree.cpuset)
            && let Some(group) = step.group.as_ref()
            && group.0.join("cpuset.cpus").exists()
        {
            let ids = step
                .bound
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>();
            group.set("cpuset.cpus", &ids.join(","))?;
        }
        if partial
            && specialized
            && effective(step.group.as_ref(), "cpus").as_ref() != Some(&step.bound)
        {
            return Err(io::Error::other(
                "cannot enforce the specialized step CPU set",
            ));
        }
        let fallback = if partial {
            step.bound.as_slice()
        } else {
            self.affinity.as_slice()
        };
        if value.is_some() || socket.is_some() && !batch {
            let verbose = verbosity(binding.verbose);
            let (kind, list) = sets.as_ref().map_or_else(
                || ("none", String::new()),
                |sets| {
                    let masks = sets
                        .iter()
                        .map(|cpus| bind::mask(cpus))
                        .collect::<Vec<_>>()
                        .join(",");
                    ("mask_cpu:", masks)
                },
            );
            env.set("SLURM_CPU_BIND", format!("{verbose},{kind}{list}"));
            env.set("SLURM_CPU_BIND_VERBOSE", verbose);
            env.set("SLURM_CPU_BIND_TYPE", kind);
            env.set("SLURM_CPU_BIND_LIST", list);
        }

        let memory = if let Some(raw) = request.get("SLURM_MEM_BIND") {
            let value = String::from_utf8_lossy(raw).to_ascii_lowercase();
            let memory =
                Memory::parse(&value).ok_or_else(|| io::Error::other("invalid memory binding"))?;
            if batch {
                memory_env(env, "SBATCH_MEM_BIND", &memory, &value);
            }
            memory_env(env, "SLURM_MEM_BIND", &memory, &value);
            memory
        } else {
            Memory::default()
        };
        let allowed = if matches!(memory.kind, MemoryKind::Rank | MemoryKind::Listed(_)) {
            memory_nodes(step.group.as_ref())?
        } else {
            Vec::new()
        };
        let task_cpus = |i: u32| {
            sets.as_ref()
                .map_or(if partial { fallback } else { job.as_slice() }, |s| {
                    s[i as usize].as_slice()
                })
        };
        let mut gpu_verbose = false;
        let mut visible = Vec::new();
        if !batch && socket.is_some_and(|s| s.gpu_sockets != 0) && !step.held.is_empty() {
            if let Some((how, verbose)) = gpu_request(&request)? {
                if how != Gpu::Closest {
                    return Err(io::Error::other(
                        "socket GPU placement permits only closest GPU binding",
                    ));
                }
                gpu_verbose = verbose;
            }
            let groups = self
                .gpus
                .socket_groups(
                    topology,
                    &self.info.peers[self.rank].devices,
                    &self.info.spec.res,
                    &job,
                )
                .map_err(io::Error::other)?;
            let masks = sets
                .as_deref()
                .ok_or_else(|| io::Error::other("missing socket CPU assignment"))?;
            visible = self
                .gpus
                .on_packages(&groups, topology, &step.held, masks)
                .map_err(io::Error::other)?;
        } else if !batch && let Some((how, verbose)) = gpu_request(&request)? {
            gpu_verbose = verbose;
            if how != Gpu::None || (verbose && !step.held.is_empty()) {
                let masks = (0..here.tasks).map(task_cpus).collect::<Vec<_>>();
                visible = self
                    .gpus
                    .bindings(&step.held, &how, topology, &masks)
                    .map_err(io::Error::other)?;
            }
        }
        let hca = super::hca::Policy::new(env, topology, &self.gpus, std::path::Path::new("/sys"))?;
        let node = &self.info.peers[self.rank].name;
        let placed = (0..here.tasks).map(|index| {
            let rank = here.first_task + index;
            let cpus = sets
                .as_ref()
                .map_or_else(|| fallback.to_vec(), |s| s[index as usize].clone());
            let policy = policy(&memory, &allowed, index)?;
            let visible = visible.get(index as usize).cloned();
            let mut extra = String::new();
            let port = hca
                .as_ref()
                .map(|policy| {
                    let files = self.gpus.bound_files(&step.held, visible.as_ref());
                    let binding = policy.bind(topology, &files, task_cpus(index))?;
                    if policy.verbose {
                        let _ = writeln!(
                            extra,
                            "hca-bind - {node}, task {rank:2} {index:2}: {} ({})",
                            binding.port, binding.source
                        );
                    }
                    Ok::<_, io::Error>(binding)
                })
                .transpose()?;
            if memory.verbose {
                let desc = match &policy {
                    None => "none".to_owned(),
                    Some(MemoryPolicy::Local) => "local".to_owned(),
                    Some(MemoryPolicy::Prefer(id)) => format!("prefer {id}"),
                    Some(MemoryPolicy::Bind(nodes)) => format!("mask {}", bind::mask(nodes)),
                };
                let _ = writeln!(extra, "mem-bind - {node}, task {rank:2} {index:2}: {desc}");
            }
            if gpu_verbose {
                let desc = visible
                    .as_ref()
                    .map_or_else(|| "none".to_owned(), crate::gpu::Visibility::describe);
                let _ = writeln!(extra, "gpu-bind - {node}, task {rank:2} {index:2}: {desc}");
            }
            let announce = if binding.verbose {
                Some([
                    format!("cpu-bind=MASK - {node}, task {rank:2} {index:2} [").into_bytes(),
                    format!("]: mask {} set\n{extra}", bind::mask(task_cpus(index))).into_bytes(),
                ])
            } else if !extra.is_empty() {
                Some([
                    format!("task {rank} [").into_bytes(),
                    format!("]\n{extra}").into_bytes(),
                ])
            } else {
                None
            };
            Ok(Placed {
                cpus,
                memory: policy,
                visible,
                hca: port,
                announce,
            })
        });
        placed.collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_policy_resolves_sparse_node_ids_and_honours_the_step_cpuset() {
        let dir = tempfile::tempdir().unwrap();
        let group = Group(dir.path().to_owned());
        std::fs::write(dir.path().join("cpuset.mems.effective"), "2,5-6\n").unwrap();
        std::fs::write(dir.path().join("cpuset.cpus.effective"), "3,11,23-24\n").unwrap();
        let available = memory_nodes(Some(&group)).unwrap();
        assert_eq!(available, [2, 5, 6]);
        assert_eq!(effective(Some(&group), "cpus").unwrap(), [3, 11, 23, 24]);
        let pick = |value, local| policy(&Memory::parse(value).unwrap(), &available, local);
        assert_eq!(pick("rank", 4).unwrap(), Some(MemoryPolicy::Bind(vec![5])));
        assert_eq!(
            pick("prefer,mask_mem:0x24", 0).unwrap(),
            Some(MemoryPolicy::Prefer(2))
        );
        assert_eq!(
            pick("mask_mem:0x24", 0).unwrap(),
            Some(MemoryPolicy::Bind(vec![2, 5]))
        );
        assert!(pick("mask_mem:0x25", 0).is_err());
        assert!(pick("map_mem:6*2,7", 2).is_err());
        assert!(pick("prefer,map_mem:0", 0).is_err());
        assert_eq!(pick("none", 0).unwrap(), None);
        assert_eq!(pick("local", 1).unwrap(), Some(MemoryPolicy::Local));
    }
}
