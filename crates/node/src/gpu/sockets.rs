//! A per-socket request is stricter than best-effort GPU proximity.
//! Recheck every granted physical device and bind against actual CPU masks.
use super::{DeviceConfig, Gpus, Held, Topology, Visibility};
use purr_core::spec::{Per, Resources};
use std::collections::{BTreeMap, BTreeSet};

impl Gpus {
    /// Device ordinals by physical package, validated before any prolog.
    pub(crate) fn socket_groups(
        &self,
        topology: &Topology,
        devices: &[DeviceConfig],
        res: &Resources,
        job: &[usize],
    ) -> Result<BTreeMap<usize, Vec<u32>>, String> {
        let sockets = res
            .socket_placement()
            .map_or(0, |s| u32::from(s.gpu_sockets));
        let mut groups = BTreeMap::<usize, Vec<u32>>::new();
        if sockets == 0 {
            return Ok(groups);
        }
        if !self.fenced
            || !topology.verified_packages
            || sockets != u32::from(res.node_minimum().sockets)
            || res.gpu_consent().is_some()
        {
            return Err("per-socket GPUs need a device fence and verified CPU packages".into());
        }
        let mut models = BTreeMap::<usize, Vec<Option<&str>>>::new();
        let mut files = BTreeSet::new();
        for held in &self.held {
            let card = self.gpu(held.position).ok_or("missing socket GPU")?;
            let cfg = devices
                .get(usize::from(held.position))
                .ok_or("missing GPU configuration")?;
            let file = card
                .file
                .as_deref()
                .ok_or("socket GPU has no device file")?;
            if held.shard
                || held.units != card.units
                || !files.insert(file)
                || !file.is_absolute()
                || cfg.file.as_deref() != file.to_str()
                || self.all.iter().filter(|g| g.index == card.index).count() != 1
            {
                return Err("ambiguous or shared device in socket grant".into());
            }
            let id = topology
                .near_gpus
                .get(file)
                .and_then(|cpus| topology.package(cpus))
                .ok_or("GPU has no unambiguous package locality")?;
            groups.entry(id).or_default().push(card.index);
            models.entry(id).or_default().push(cfg.model.as_deref());
        }
        if groups.len() != sockets as usize {
            return Err("incorrect count of GPU packages".into());
        }
        let mut cpus = BTreeMap::<usize, u32>::new();
        for &cpu in job {
            let id = topology
                .package(&[cpu])
                .ok_or("unknown assigned CPU package")?;
            if !groups.contains_key(&id) {
                return Err("CPU grant extends outside the GPU packages".into());
            }
            *cpus.entry(id).or_default() += 1;
        }
        for (id, cards) in &models {
            let available = cpus.get(id).copied().unwrap_or(0);
            let minimum = res
                .cpus_per_gpu()
                .checked_mul(cards.len() as u32)
                .ok_or("GPU CPU count overflow")?
                .max(1);
            if available < minimum {
                return Err("insufficient assigned CPUs on a GPU package".into());
            }
            let mut total = 0;
            for req in res.gres.iter().filter(|g| g.kind == "gpu") {
                let n = req.count / sockets;
                let matched = cards
                    .iter()
                    .filter(|m| req.model.is_none() || req.model.as_deref() == **m)
                    .count();
                if req.per != Per::Node
                    || n == 0
                    || !req.count.is_multiple_of(sockets)
                    || matched != n as usize
                {
                    return Err("per-socket GPU type or count changed".into());
                }
                total += matched;
            }
            if total != cards.len() {
                return Err("unexpected GPU in socket grant".into());
            }
        }
        Ok(groups)
    }

    /// Each task sees only its package's granted devices in driver order.
    pub(crate) fn on_packages(
        &self,
        groups: &BTreeMap<usize, Vec<u32>>,
        topology: &Topology,
        held: &[Held],
        sets: &[Vec<usize>],
    ) -> Result<Vec<Visibility>, String> {
        let own = self.indices(held);
        if held != self.held || own.len() != self.held.len() {
            return Err(
                "a per-socket step must keep the allocation's GPU groups or request no GPUs".into(),
            );
        }
        sets.iter()
            .map(|mask| {
                let id = topology
                    .package(mask)
                    .ok_or("a socket mask crosses CPU packages")?;
                let devices = groups
                    .get(&id)
                    .ok_or("no GPUs bound to the task's CPU package")?;
                if devices.is_empty() || devices.iter().any(|i| !own.contains(i)) {
                    return Err("per-socket device outside the step allocation".into());
                }
                let mut ids = devices.clone();
                ids.sort_unstable();
                Ok(self.mask(&ids))
            })
            .collect()
    }
}
