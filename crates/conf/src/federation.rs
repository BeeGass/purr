//! An explicit roster on top of existing authenticated peers.

use crate::ConfError;
use crate::load::Builder;
use crate::syntax::Line;
use purr_core::federation::{Policy, valid};
use std::collections::BTreeSet;
use std::path::Path;

pub(crate) fn load(b: &mut Builder, lines: &[Line], dir: &Path) -> Result<(), ConfError> {
    let Some(line) = lines.first() else {
        return Ok(());
    };
    if let Some(extra) = lines.get(1) {
        return Err(extra.place.error("Federation is configured twice"));
    }
    let bad = |why: &str| line.place.error(format!("Federation: {why}"));
    let mut policy = Policy {
        name: String::new(),
        home: String::new(),
        sites: Vec::new(),
    };
    let mut seen = BTreeSet::new();
    let mut key = None;
    for (name, value) in &line.pairs {
        if !seen.insert(name.to_ascii_lowercase()) || value.is_empty() {
            return Err(bad("empty or repeated setting"));
        }
        match name.to_ascii_lowercase().as_str() {
            "federation" => policy.name = value.to_ascii_lowercase(),
            "home" => policy.home = value.to_ascii_lowercase(),
            "sites" => {
                policy.sites = value
                    .split(',')
                    .map(|s| s.trim().to_ascii_lowercase())
                    .collect();
            }
            "keyfile" => key = Some(dir.join(value)),
            _ => return Err(bad("unknown setting")),
        }
    }
    let key = key.ok_or_else(|| bad("a dedicated KeyFile is required"))?;
    if b.daemon.key_file.as_ref() == Some(&key) || b.daemon.peers.iter().any(|p| p.key_file == key)
    {
        return Err(bad("use a separate key from cluster and peer tunnels"));
    }
    policy.sites.sort();
    let own = &b.cluster.name;
    if !valid(&policy.name)
        || !policy.sites.contains(own)
        || !policy.sites.contains(&policy.home)
        || !(2..=16).contains(&policy.sites.len())
        || policy.sites.windows(2).any(|a| a[0] == a[1])
        || policy.sites.iter().any(|s| !valid(s))
    {
        return Err(bad(
            "Sites needs 2 to 16 distinct names including this cluster and Home",
        ));
    }
    for site in policy.sites.iter().filter(|s| *s != own) {
        if !b
            .daemon
            .peers
            .iter()
            .any(|p| p.name == *site && p.controller.is_some())
        {
            return Err(bad(&format!("site {site} needs a PeerCluster controller")));
        }
    }
    b.daemon.federation_key = Some(key);
    b.cluster.params.federation = Some(policy);
    Ok(())
}
