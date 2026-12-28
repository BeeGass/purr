//! Tenant configuration is deliberately strict and opt-in.

use crate::ConfError;
use crate::load::Field;
use crate::syntax::Line;
use purr_core::cluster::ClusterConfig;
use purr_core::tenant::Policy;
use std::collections::BTreeSet;

pub(crate) fn apply(cfg: &mut ClusterConfig, lines: &[Line]) -> Result<(), ConfError> {
    for line in lines {
        let place = &line.place;
        let mut p = Policy {
            name: String::new(),
            partition: String::new(),
            domain: String::new(),
            root: String::new(),
            runtime: String::new(),
            ca_cert: String::new(),
            ca_key: String::new(),
            openssl: "/usr/bin/openssl".into(),
            program: String::new(),
            fabric: None,
            first: 0,
            count: 0,
            seconds: 86_400,
        };
        let mut seen = BTreeSet::new();
        for (key, text) in &line.pairs {
            let lower = key.to_ascii_lowercase();
            let f = Field { place, key, text };
            if text.is_empty() || !seen.insert(lower.clone()) {
                return Err(place.error(format!("empty or duplicate {key} in Tenant")));
            }
            match lower.as_str() {
                "tenant" => p.name.clone_from(text),
                "partition" => p.partition.clone_from(text),
                "trustdomain" => p.domain.clone_from(text),
                "root" => p.root.clone_from(text),
                "runtime" => p.runtime.clone_from(text),
                "cacert" => p.ca_cert.clone_from(text),
                "cakey" => p.ca_key.clone_from(text),
                "openssl" => p.openssl.clone_from(text),
                "program" => p.program.clone_from(text),
                "fabric" | "pkey" if p.fabric.is_none() => p.fabric = Some(text.clone()),
                "uidbase" => p.first = f.number()?,
                "uidcount" => p.count = f.number()?,
                "leaseseconds" => {
                    p.seconds = u32::try_from(f.seconds()?.secs()).map_err(|_| f.wrong())?;
                }
                _ => return Err(place.error(format!("unknown Tenant setting {key}"))),
            }
        }
        if !p.valid() {
            return Err(place.error("invalid or incomplete Tenant policy"));
        }
        let part = cfg
            .partitions
            .iter()
            .find(|part| part.name == p.partition)
            .ok_or_else(|| place.error("Tenant requires a configured partition"))?;
        if !part.exclusive || part.sharing.lend || part.sharing.spare {
            return Err(
                place.error("Tenant requires OverSubscribe=EXCLUSIVE without lending or guests")
            );
        }
        if cfg
            .params
            .node
            .hardware
            .iter()
            .any(|h| h.partition == part.name)
        {
            return Err(place.error("tenant partitions cannot contain managed hardware profiles"));
        }
        for old in &cfg.params.node.tenants {
            if old.name == p.name
                || old.partition == p.partition
                || old.first < p.first + p.count && p.first < old.first + old.count
            {
                return Err(place.error("Tenant names, partitions and uid ranges must be disjoint"));
            }
        }
        cfg.params.node.tenants.push(p);
    }
    Ok(())
}
