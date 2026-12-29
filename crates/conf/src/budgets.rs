//! Site budgets share capacity among partitions. Each dimension that has a limit
//! takes one scheduler pool, in addition to the licences configured by the site.

use std::collections::HashSet;

use purr_core::budget::{Demand, Domain};
use purr_core::cluster::{ClusterConfig, PartitionConfig};
use purr_core::hostlist;

use crate::ConfError;
use crate::load::Field;
use crate::syntax::{Line, Place};

pub(crate) fn check_pools(place: &Place, count: usize) -> Result<(), ConfError> {
    if count > usize::from(u16::MAX) {
        return Err(place.error("licences and budget limits together may use at most 65535 pools"));
    }
    Ok(())
}

fn amount(f: Field<'_>, minimum: u32) -> Result<u32, ConfError> {
    let key = f.key.to_ascii_lowercase();
    let name = match key.strip_prefix("default").unwrap_or(&key) {
        "watts" => "power-watts",
        "iomibps" => "io-mibps",
        "networkmbps" => "network-mbps",
        "metadataops" => "metadata-ops",
        "nvmemib" => "nvme-mib",
        _ => return Err(f.wrong()),
    };
    let n = crate::grammar::capacity(name, f.text, minimum != 0).ok_or_else(|| f.wrong())?;
    if !(minimum..=1_000_000_000).contains(&n) {
        return Err(f.place.error(format!(
            "{} must be between {minimum} and 1000000000",
            f.key
        )));
    }
    Ok(n)
}

fn partitions(f: Field<'_>, known: &[PartitionConfig]) -> Result<Vec<String>, ConfError> {
    if f.text.eq_ignore_ascii_case("all") {
        return Ok(known.iter().map(|p| p.name.clone()).collect());
    }
    let mut unique = HashSet::new();
    let mut names = Vec::new();
    let patterns = hostlist::patterns(f.text, 65_536, false)
        .ok_or_else(|| f.place.error("invalid partition list"))?;
    for name in patterns {
        if name.eq_ignore_ascii_case("all") {
            return Err(f.place.error("Partitions=ALL must be used alone"));
        }
        let mut found = false;
        for part in known
            .iter()
            .filter(|p| hostlist::matches(&name, &p.name, false))
        {
            found = true;
            if !unique.insert(&part.name) {
                return Err(f
                    .place
                    .error(format!("partition \"{}\" is listed twice", part.name)));
            }
            names.push(part.name.clone());
        }
        if !found {
            return Err(f.place.error(format!("there is no partition \"{name}\"")));
        }
    }
    Ok(names)
}

fn domain(line: &Line, known: &[PartitionConfig]) -> Result<Domain, ConfError> {
    let place = &line.place;
    let name = line.pairs.first().map_or("", |(_, name)| name.as_str());
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return Err(place.error(format!("invalid budget name \"{name}\"")));
    }
    let mut limit = Demand::default();
    let mut floor = Demand::default();
    let mut selected = Vec::new();
    for (i, (key, text)) in line.pairs.iter().enumerate().skip(1) {
        if line.pairs[..i]
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case(key))
        {
            return Err(place.error(format!("{key} appears twice in Budget={name}")));
        }
        let f = Field { place, key, text };
        match key.to_ascii_lowercase().as_str() {
            "partitions" => selected = partitions(f, known)?,
            "watts" => limit.watts = amount(f, 1)?,
            "iomibps" => limit.io_mibps = amount(f, 1)?,
            "networkmbps" => limit.network_mbps = amount(f, 1)?,
            "metadataops" => limit.metadata_ops = amount(f, 1)?,
            "nvmemib" => limit.nvme_mib = amount(f, 1)?,
            "defaultwatts" => floor.watts = amount(f, 0)?,
            "defaultiomibps" => floor.io_mibps = amount(f, 0)?,
            "defaultnetworkmbps" => floor.network_mbps = amount(f, 0)?,
            "defaultmetadataops" => floor.metadata_ops = amount(f, 0)?,
            "defaultnvmemib" => floor.nvme_mib = amount(f, 0)?,
            _ => return Err(place.error(format!("unknown setting {key} in Budget={name}"))),
        }
    }
    if selected.is_empty() {
        return Err(place.error(format!(
            "Budget={name} needs Partitions with at least one partition"
        )));
    }
    if limit == Demand::default() {
        return Err(place.error(format!(
            "Budget={name} needs a capacity in Watts, IoMiBps, NetworkMbps, MetadataOps or NvmeMiB"
        )));
    }
    for (key, minimum, total) in [
        ("Watts", floor.watts, limit.watts),
        ("IoMiBps", floor.io_mibps, limit.io_mibps),
        ("NetworkMbps", floor.network_mbps, limit.network_mbps),
        ("MetadataOps", floor.metadata_ops, limit.metadata_ops),
        ("NvmeMiB", floor.nvme_mib, limit.nvme_mib),
    ] {
        if minimum > total {
            return Err(place.error(format!("Default{key} exceeds {key} in Budget={name}")));
        }
    }
    Ok(Domain {
        name: name.to_owned(),
        partitions: selected,
        limit,
        floor,
    })
}

/// Read after the partitions of the cluster are known.
pub(crate) fn apply(cluster: &mut ClusterConfig, lines: &[Line]) -> Result<(), ConfError> {
    let mut pools = cluster.params.licenses.len();
    let mut names = HashSet::new();
    for line in lines {
        let domain = domain(line, &cluster.partitions)?;
        if !names.insert(domain.name.clone()) {
            return Err(line
                .place
                .error(format!("Budget={} is configured twice", domain.name)));
        }
        let limit = &domain.limit;
        pools += [
            limit.watts,
            limit.io_mibps,
            limit.network_mbps,
            limit.metadata_ops,
            limit.nvme_mib,
        ]
        .into_iter()
        .filter(|&n| n > 0)
        .count();
        check_pools(&line.place, pools)?;
        cluster.params.budgets.push(domain);
    }
    Ok(())
}
