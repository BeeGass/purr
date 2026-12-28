//! Managed GPU partitions. All fields for a rule belong on one line.

use std::collections::{BTreeMap, HashSet};

use purr_core::cluster::ClusterConfig;
use purr_core::gpu_mode::{Backend, Mps, Pool, Rule, Workload};

use crate::ConfError;
use crate::syntax::{Line, Place};

pub(crate) fn field(key: &str) -> bool {
    matches!(
        key,
        "gpupacking"
            | "gpuworkload"
            | "mpsuid"
            | "mpspercent"
            | "mpsmemory"
            | "mpsbroker"
            | "mpspipes"
            | "mpsmaxbusy"
    )
}

pub(crate) fn pool(line: &Line) -> Result<Option<Pool>, ConfError> {
    let mut fields = BTreeMap::new();
    for (key, value) in &line.pairs {
        let k = key.to_ascii_lowercase();
        if field(&k) && fields.insert(k, value.as_str()).is_some() {
            return Err(line
                .place
                .error(format!("duplicate GPU policy field {key}")));
        }
    }
    if fields.is_empty() {
        return Ok(None);
    }
    let get = |key: &str| {
        fields
            .get(key)
            .copied()
            .ok_or_else(|| line.place.error(format!("GPU policy requires {key}")))
    };
    let number = |key: &str| {
        get(key)?
            .parse::<u32>()
            .map_err(|_| line.place.error(format!("invalid {key}")))
    };
    let class = Workload::parse(get("gpuworkload")?).ok_or_else(|| {
        line.place
            .error("GpuWorkload requires inference, dev, eval or backfill")
    })?;
    let backend = match get("gpupacking")? {
        "mig" if fields.len() == 2 => Backend::Mig,
        "mps" => {
            let m = Mps {
                uid: number("mpsuid")?,
                percent: u8::try_from(number("mpspercent")?)
                    .map_err(|_| line.place.error("invalid MpsPercent"))?,
                max_busy: u8::try_from(number("mpsmaxbusy")?)
                    .map_err(|_| line.place.error("invalid MpsMaxBusy"))?,
                memory_mb: crate::grammar::memory_mb(get("mpsmemory")?)
                    .map_err(|_| line.place.error("invalid MpsMemory"))?,
                broker: get("mpsbroker")?.into(),
                pipes: get("mpspipes")?.into(),
            };
            if !m.valid() {
                return Err(line.place.error("MPS needs a nonroot UID, 1..99 percent, positive memory, 0..99 maximum busy percentage and absolute broker and pipe paths"));
            }
            Backend::Mps(m)
        }
        _ => {
            return Err(line
                .place
                .error("GpuPacking requires mig or mps with its own settings"));
        }
    };
    Ok(Some(Pool {
        class,
        backend,
        nodes: std::collections::BTreeSet::new(),
    }))
}

pub(crate) fn finish(cfg: &mut ClusterConfig, place: &Place) -> Result<(), ConfError> {
    if !cfg
        .partitions
        .iter()
        .any(|p| matches!(p.gpu_mode, Rule::Packed(_)))
    {
        return Ok(());
    }
    if !cfg.params.node.constrain_devices {
        return Err(place.error("GpuPacking requires ConstrainDevices=yes in cgroup.conf"));
    }
    let mut managed = HashSet::new();
    let mut others = HashSet::new();
    for part in &mut cfg.partitions {
        let Rule::Packed(pool) = &mut part.gpu_mode else {
            part.gpu_mode = Rule::Whole;
            others.extend(part.nodes.iter().cloned());
            continue;
        };
        if part.exclusive || part.sharing.lend || part.sharing.spare || part.nodes.is_empty() {
            return Err(place.error(format!(
                "managed partition {} must be nonempty, nonexclusive and not lend or borrow",
                part.name
            )));
        }
        pool.nodes = part.nodes.iter().cloned().collect();
        cfg.params
            .node
            .gpu_pools
            .insert(part.name.clone(), *pool.clone());
        for name in &part.nodes {
            if !managed.insert(name.clone()) {
                return Err(place.error(format!(
                    "managed GPU node {name} belongs to several partitions"
                )));
            }
            let Some(node) = cfg.nodes.iter().find(|n| n.name == *name) else {
                return Err(place.error("unknown managed GPU node"));
            };
            let devices: Vec<_> = node.devices.iter().filter(|d| d.kind == "gpu").collect();
            let valid = |d: &&purr_core::cluster::DeviceConfig| {
                d.file.as_ref().is_some_and(|path| path.starts_with('/'))
                    && match pool.backend {
                        Backend::Mig => d.units == 1 && d.shared_as.is_none(),
                        Backend::Mps(_) => d.units == 100 && d.shared_as.as_deref() == Some("mps"),
                    }
            };
            if devices.is_empty()
                || !devices.iter().all(valid)
                || node
                    .counts
                    .iter()
                    .any(|c| matches!(c.kind.as_str(), "gpu" | "mps" | "shard"))
            {
                return Err(place.error(format!("{name} needs explicit device files and either individual MIG instances or 100 MPS units per GPU")));
            }
        }
    }
    if let Some(name) = managed.intersection(&others).next() {
        return Err(place.error(format!(
            "managed GPU node {name} overlaps an unmanaged partition"
        )));
    }
    Ok(())
}
