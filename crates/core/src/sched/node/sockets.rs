//! Hard per-package placement. Keep CPU positions and device indices
//! together through accounting and launch, including nonadjacent packages.
use super::{BitSet, CORES, Choice, Node, Shape};
use crate::sockets::{Slots, deal};

pub(super) struct Grant {
    pub(super) cores: BitSet,
    pub(super) devices: Vec<usize>,
}

struct Package {
    pool: BitSet,
    devices: Vec<usize>,
    capacity: u32,
    minimum: u32,
}

impl Node {
    fn socket_choice<'a>(&'a self, pool: &'a BitSet) -> Choice<'a> {
        let (spots, slowed) = self.extras.as_deref().map_or((&[][..], &[][..]), |e| {
            (e.spots.as_slice(), e.slowed.as_slice())
        });
        Choice {
            spots,
            slowed,
            free_cores: pool,
            cores: 1,
        }
    }

    pub(super) fn socket_grant(&self, shape: &Shape, tasks: u32, low: &[u32]) -> Option<Grant> {
        let s = shape.socket?;
        let locations = self.packages.as_ref()?;
        let count = usize::from(self.configured.sockets);
        let per = u32::from(self.configured.threads).checked_div(self.threads)?;
        let width = u32::from(self.configured.cores).checked_mul(per)?;
        let group = usize::from(s.gpu_sockets);
        let full = low[CORES] == self.capacity[CORES] && self.released_owners == 0;
        let (specialization, socket_plan, cpus_per_gpu) = match shape.extras.as_deref() {
            None => (None, false, 0),
            Some(e) => (e.specialization, e.socket_plan, e.cpus_per_gpu),
        };
        if width == 0
            || group > count
            || (group > 0 && locations.len() != self.devices.len())
            || (socket_plan || shape.exclusive) && !full
        {
            return None;
        }
        // Selecting CPU threads independently does not prove separate
        // physical cores under a one-thread request on an SMT node.
        if self.threads == 1
            && self.configured.threads > 1
            && (shape.one_thread || shape.layout.core_per_task || s.bind_cores)
        {
            return None;
        }
        let special = specialization.is_some();
        let threads = if shape.one_thread || special {
            1
        } else {
            self.threads
        };
        let per_rank = if s.bind_cores {
            shape.cpus_per_task.checked_mul(threads)?
        } else if shape.layout.core_per_task {
            shape.cpus_per_task.div_ceil(threads).checked_mul(threads)?
        } else {
            shape.cpus_per_task
        };
        let slots = Slots {
            threads,
            per_rank,
            cap: s.tasks,
        };
        let mut pools = vec![BitSet::new(); count];
        if let Some(request) = specialization {
            let (mask, _) = self.specialization.as_ref()?.grant(request)?;
            let siblings = usize::from(self.configured.threads);
            for position in mask.iter() {
                let core = position / siblings;
                pools
                    .get_mut(core / usize::from(self.configured.cores))?
                    .insert(if shape.one_thread || s.bind_cores {
                        core
                    } else {
                        position
                    });
            }
        } else if full {
            let all;
            let available = if let Some(mask) = self.ordinary() {
                mask
            } else {
                all = BitSet::first(self.capacity[CORES] as usize);
                &all
            };
            for i in available.iter() {
                pools[i / width as usize].insert(i);
            }
        } else {
            for i in self.free_cores.iter() {
                pools.get_mut(i / width as usize)?.insert(i);
            }
        }
        let mut packages = Vec::new();
        'next: for (id, pool) in pools.into_iter().enumerate() {
            if pool.is_empty() {
                continue;
            }
            let mut devices = Vec::new();
            let mut minimum = 0;
            if group > 0 {
                for g in shape.gres.iter().filter(|g| g.is_gpu) {
                    if self.is_counted(g.kind) || g.mps.is_some() {
                        return None;
                    }
                    let per = (g.count as usize).checked_div(group)?;
                    let free = self
                        .matching_devices(g.kind, g.model.as_deref(), false)
                        .filter(|&(i, dim, units)| {
                            locations.get(i) == Some(&Some(id as u16)) && low[dim] == units
                        })
                        .map(|(i, ..)| i)
                        .collect::<Vec<_>>();
                    if per == 0 || free.len() < per {
                        continue 'next;
                    }
                    devices.extend(self.socket_choice(&pool).pick(&free, per));
                }
                minimum = u32::try_from(devices.len())
                    .ok()?
                    .checked_mul(cpus_per_gpu)?
                    .div_ceil(threads)
                    .max(1);
                if minimum as usize > pool.len() {
                    continue;
                }
            }
            let capacity = slots.capacity(pool.len() as u32);
            packages.push(Package {
                pool,
                devices,
                capacity,
                minimum,
            });
        }
        if group > 0 {
            if packages.len() < group {
                return None;
            }
            packages.sort_by_cached_key(|p| {
                (
                    std::cmp::Reverse(p.pool.len()),
                    self.socket_choice(&p.pool).badness(&p.devices, &[]),
                )
            });
            packages.truncate(group);
            // An exclusive grant includes every device. Never silently
            // attach a surplus card or a CPU from an unrequested package.
            if shape.exclusive {
                let asked = packages.iter().map(|p| p.devices.len()).sum::<usize>();
                let available = self
                    .devices
                    .iter()
                    .filter(|d| shape.gres.iter().any(|g| g.is_gpu && g.kind == d.kind))
                    .count();
                if asked != available || group != count {
                    return None;
                }
            }
        }
        let capacities = packages.iter().map(|p| p.capacity).collect::<Vec<_>>();
        let ranks = deal(&capacities, tasks)?;
        if special {
            // Specialized jobs hold every ordinary position, even when
            // the per-package application capacity is smaller or larger.
            return Some(Grant {
                cores: self
                    .ordinary()
                    .cloned()
                    .unwrap_or_else(|| BitSet::first(self.capacity[CORES] as usize)),
                devices: packages.into_iter().flat_map(|p| p.devices).collect(),
            });
        }
        let mut grant = Grant {
            cores: BitSet::new(),
            devices: Vec::new(),
        };
        let spots = self
            .extras
            .as_deref()
            .map_or(&[][..], |e| e.spots.as_slice());
        for (p, ranks) in packages.iter().zip(ranks) {
            let need = slots.need(ranks)?.max(p.minimum);
            if need == 0 {
                continue;
            }
            let mut local = BitSet::new();
            let mut joint = BitSet::new();
            for &index in &p.devices {
                let spot = spots.get(index)?;
                local.union_with(&spot.cores);
                let mut both = spot.cores.clone();
                both.keep(&spot.hca_cores);
                joint.union_with(&both);
            }
            let picked = self.pick_near(&p.pool, need, &(joint, local));
            if picked.len() != need as usize {
                return None;
            }
            grant.cores.union_with(&picked);
            grant.devices.extend_from_slice(&p.devices);
        }
        let required = self.cores_for(shape, tasks) as usize;
        for p in &packages {
            if grant.cores.len() >= required {
                break;
            }
            for cpu in p.pool.iter() {
                grant.cores.insert(cpu);
                if grant.cores.len() >= required {
                    break;
                }
            }
        }
        (grant.cores.len() >= required && grant.cores.len() <= low[CORES] as usize).then_some(grant)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cluster::{DeviceConfig, NodeConfig, SelectBy};
    use crate::ids::GresIdx;
    use crate::sched::{Spot, shape::ShapeGres};
    use crate::spec::{Per, SocketPlacement};
    use crate::time::Time;

    #[test]
    fn socket_grants_match_all_small_free_cpu_and_gpu_subsets() {
        let mut cfg = NodeConfig::simple("n", 2, 2, 10000);
        cfg.sockets = 2;
        cfg.devices = (0..4)
            .map(|id| DeviceConfig {
                kind: "gpu".into(),
                model: None,
                file: Some(format!("/fixture/g{id}")),
                units: 1,
                shared_as: None,
            })
            .collect();
        let mut node = Node::new(
            &cfg,
            SelectBy::Core,
            &[],
            &|s| (s == "gpu").then_some(GresIdx(0)),
            Time(0),
        );
        node.packages = Some(vec![Some(0), Some(0), Some(1), Some(1)]);
        node.set_spots(
            (0..4)
                .map(|i| Spot {
                    cores: [i].into_iter().collect(),
                    ..Spot::default()
                })
                .collect(),
        );
        let mut shape = Shape::vacant();
        shape.gres.push(ShapeGres {
            kind: GresIdx(0),
            model: None,
            count: 2,
            per: Per::Node,
            is_gpu: true,
            mps: None,
        });
        for cores in 0..16_u32 {
            node.free_cores = (0..4).filter(|&i| cores & (1 << i) != 0).collect();
            for cards in 0..16_u32 {
                let mut low = node.capacity.clone();
                low[0] = cores.count_ones();
                for i in 0..4 {
                    low[2 + i] = (cards >> i) & 1;
                }
                for cap in [1, 2, 3] {
                    shape.socket = Some(SocketPlacement {
                        tasks: cap,
                        gpu_sockets: 2,
                        bind_cores: false,
                    });
                    for min in [0, 3, 7] {
                        shape.set_extras(|e| e.min_cpus = min);
                        for ranks in 1..=7 {
                            let possible = |mask: u32, n: u32| {
                                cards & mask != 0
                                    && (cores & mask) != 0
                                    && n <= cap
                                    && n <= (cores & mask).count_ones() * 2
                            };
                            let ok = cores.count_ones() * 2 >= min
                                && (0..=ranks).any(|n| possible(3, n) && possible(12, ranks - n));
                            assert_eq!(
                                node.fits(&shape, ranks, &low),
                                ok,
                                "{cores} {cards} {ranks} {cap} {min}"
                            );
                            if ok {
                                let d = node.demand(&shape, ranks, &low, low[0]);
                                let selected = d.placed.unwrap();
                                assert_eq!(selected.common(&node.free_cores), selected.len());
                                assert_eq!(d.devices.len(), 2);
                                assert!(d.devices.iter().all(|g| cards & (1 << g.device) != 0));
                                assert_ne!(d.devices[0].device / 2, d.devices[1].device / 2);
                                assert_eq!(selected.len(), d.amount[0] as usize);
                                for package in 0..2 {
                                    assert!(selected.iter().any(|i| i / 2 == package));
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
