//! A device in a cleanup partition cannot also be scheduled on an
//! unguarded partition, node alias, shared GPU or alternate layout.
use purr_core::cluster::ClusterConfig;
use purr_core::gpu_scrub::Policy;

use crate::ConfError;
use crate::load::Field;
use crate::syntax::Line;

// The general GRES reader can synthesize ordinal filenames for ordinary
// nodes. An erase target must be explicitly enrolled by the administrator.
fn explicit(gres: &[Line], node: &str) -> Option<std::collections::BTreeSet<String>> {
    let mut files = std::collections::BTreeSet::new();
    for line in gres {
        let get = |k: &str| {
            line.pairs
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(k))
                .map(|(_, v)| v.as_str())
        };
        if let Some(nodes) = get("NodeName")
            && !purr_core::hostlist::expand(nodes)?
                .iter()
                .any(|n| n == node)
        {
            continue;
        }
        if get("Name") != Some("gpu") {
            continue;
        }
        if get("MultipleFiles").is_some() {
            return None;
        }
        for file in purr_core::hostlist::expand(get("File")?)? {
            if !files.insert(file) {
                return None;
            }
        }
    }
    Some(files)
}

pub(crate) fn apply(
    cfg: &mut ClusterConfig,
    lines: &[Line],
    gres: &[Line],
) -> Result<(), ConfError> {
    for line in lines {
        let place = &line.place;
        let partition = &line.pairs[0].1;
        let (mut program, mut verify, mut seconds) = (None, None, None);
        for (key, text) in line.pairs.iter().skip(1) {
            let f = Field { place, key, text };
            match key.to_ascii_lowercase().as_str() {
                "program" if program.is_none() => program = Some(text.clone()),
                "verify" if verify.is_none() => verify = Some(text.clone()),
                "timeoutseconds" if seconds.is_none() => {
                    seconds = Some(u16::try_from(f.seconds()?.secs()).map_err(|_| f.wrong())?);
                }
                _ => {
                    return Err(place.error(format!("unknown or duplicate GpuScrub setting {key}")));
                }
            }
        }
        let part = cfg
            .partitions
            .iter()
            .find(|p| p.name == *partition)
            .ok_or_else(|| place.error("GpuScrub requires a known partition"))?;
        let site = &mut cfg.params.node;
        if !part.exclusive
            || part.nodes.is_empty()
            || part.sharing.lend
            || part.sharing.spare
            || !site.constrain_devices
            || site.gpu_pools.contains_key(partition)
            || site.tenants.iter().any(|t| t.partition == *partition)
            || site.hardware.iter().any(|p| p.partition == *partition)
        {
            return Err(place.error("GpuScrub needs an exclusive non-lending partition, ConstrainDevices=yes, no tenants, GPU packing or hardware transitions"));
        }
        for name in &part.nodes {
            let n = cfg
                .nodes
                .iter()
                .find(|n| n.name == *name)
                .ok_or_else(|| place.error("unknown GpuScrub node"))?;
            if !purr_core::equipment::name(name)
                || site.gpu_scrub.contains_key(name)
                || cfg
                    .partitions
                    .iter()
                    .any(|p| p.name != *partition && p.nodes.contains(name))
                || cfg.nodes.iter().any(|o| {
                    o.name != *name
                        && (n.hostname.eq_ignore_ascii_case(&o.hostname)
                            || n.addr.eq_ignore_ascii_case(&o.addr)
                            || n.addr.eq_ignore_ascii_case(&o.hostname)
                            || n.hostname.eq_ignore_ascii_case(&o.addr))
                })
            {
                return Err(place
                    .error("GpuScrub requires a dedicated node and unique hostname and address"));
            }
            if n.devices.iter().any(|d| {
                d.kind != "gpu" || d.file.is_none() || d.units != 1 || d.shared_as.is_some()
            }) || n
                .counts
                .iter()
                .any(|c| matches!(c.kind.as_str(), "gpu" | "mps" | "shard"))
            {
                return Err(place.error("GpuScrub needs explicit whole-GPU devices only"));
            }
            let policy = Policy {
                partition: partition.clone(),
                host: n.hostname.clone(),
                files: n.devices.iter().filter_map(|d| d.file.clone()).collect(),
                program: program.clone().unwrap_or_default(),
                verify: verify.clone().unwrap_or_default(),
                seconds: seconds.unwrap_or(5),
            };
            if explicit(gres, name) != Some(policy.files.iter().cloned().collect()) {
                return Err(place
                    .error("GpuScrub needs a complete, unique set of explicit GPU File entries"));
            }
            if !policy.valid() {
                return Err(place.error("GpuScrub requires separate absolute Program and Verify paths, 1 to 16 distinct GPU files and TimeoutSeconds between 1 and 30"));
            }
            site.gpu_scrub.insert(name.clone(), policy);
        }
    }
    Ok(())
}
