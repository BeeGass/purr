//! `gres.conf`: which device files stand behind `Gres=`, and where the shards are.
//!
//! `slurm.conf` says how much of each resource a node has. This file only says which device
//! files they are and how shards are spread over the GPUs. Anything handed out one by one
//! becomes a [`DeviceConfig`]; the rest is only counted.
//!
//! A slice of a GPU that is divided with MIG has several files: `MultipleFiles` names the GPU,
//! which all of its slices share, then those of the slice. The last one is only its own and
//! stands for the slice here; the node finds the others.

use std::collections::HashSet;

use purr_core::cluster::{CountConfig, DeviceConfig};
use purr_core::hostlist;
use purr_core::spec::GresReq;

use crate::load::{Builder, Field};
use crate::nodes::Node;
use crate::syntax::{Line, Place};
use crate::{ConfError, grammar};

/// Resources that are shares of a GPU rather than things of their own.
const SHARING: [&str; 2] = ["shard", "mps"];

/// Most device files on a node, as in Slurm.
const MAX_DEVICES: u32 = 1024;

/// One line of the file.
struct Entry {
    place: Place,
    nodes: Option<HashSet<String>>,
    name: String,
    model: Option<String>,
    files: Vec<String>,
    count: Option<u32>,
}

fn entry(b: &mut Builder, line: &Line) -> Result<Entry, ConfError> {
    let mut e = Entry {
        place: line.place.clone(),
        nodes: None,
        name: String::new(),
        model: None,
        files: Vec::new(),
        count: None,
    };
    let mut count_only = false;
    for (key, text) in &line.pairs {
        let place = &line.place;
        let f = Field { place, key, text };
        let expand = || hostlist::expand(text).ok_or_else(|| f.wrong());
        match key.to_ascii_lowercase().as_str() {
            "nodename" => e.nodes = Some(expand()?.into_iter().collect()),
            "name" => e.name.clone_from(text),
            "type" => e.model = Some(text.clone()),
            "file" => e.files = expand()?,
            "multiplefiles" => e.files = expand()?.pop().into_iter().collect(),
            "count" => {
                let n = grammar::scaled(text).ok_or_else(|| f.wrong())?;
                if b.strict && (n == 0 || u32::try_from(n).is_err()) {
                    return Err(f.wrong());
                }
                e.count = Some(u32::try_from(n).unwrap_or(u32::MAX));
            }
            "autodetect" => {
                if !["nvml", "nvidia", "off"].contains(&text.to_ascii_lowercase().as_str()) {
                    b.notice(
                        place,
                        key,
                        true,
                        "only NVIDIA GPUs are found without File lines",
                    );
                }
            }
            "flags" if text.split(',').any(|f| f.eq_ignore_ascii_case("CountOnly")) => {
                count_only = true;
            }
            "flags" | "cores" | "cpus" | "links" => {
                b.notice(place, key, false, "has no effect in purr");
            }
            _ => b.notice(
                place,
                key,
                true,
                "not a setting of gres.conf; is it a typo?",
            ),
        }
    }
    if count_only {
        if b.strict && (!e.files.is_empty() || e.name == "gpu") {
            return Err(e.place.error("CountOnly conflicts with GPU or File"));
        }
        e.files.clear();
    }
    Ok(e)
}

/// The first `want.count` files that the entries list for this resource and nothing else
/// uses, each with its model.
fn files_for<'a>(
    want: &'a GresReq,
    entries: &[&'a Entry],
    used: &mut HashSet<&'a str>,
) -> Vec<(&'a str, Option<&'a String>)> {
    let fits = |e: &&&Entry| {
        e.name == want.kind && (want.model.is_none() || e.model.is_none() || e.model == want.model)
    };
    let mut out = Vec::new();
    for e in entries.iter().filter(fits) {
        for file in &e.files {
            if out.len() < want.count as usize && used.insert(file) {
                out.push((file.as_str(), e.model.as_ref().or(want.model.as_ref())));
            }
        }
    }
    out
}

/// The devices and counts of one node, shares aside.
fn hand_out(b: &mut Builder, node: &mut Node, entries: &[&Entry]) {
    let Node {
        config,
        gres,
        place,
    } = node;
    let mut used = HashSet::new();
    let mut gpus = 0;
    for want in gres.iter().filter(|g| !SHARING.contains(&g.kind.as_str())) {
        let device = |file: String, model: Option<&String>| DeviceConfig {
            kind: want.kind.clone(),
            model: model.cloned(),
            file: Some(file),
            units: 1,
            shared_as: None,
        };
        let files = files_for(want, entries, &mut used);
        if !files.is_empty() {
            if files.len() < want.count as usize {
                b.notice(
                    place,
                    &want.kind,
                    true,
                    "gres.conf lists fewer files than Gres=",
                );
            }
            gpus += if want.kind == "gpu" { files.len() } else { 0 };
            let found = files.iter().map(|(f, m)| device((*f).to_owned(), *m));
            config.devices.extend(found);
        } else if want.kind == "gpu" && want.count <= MAX_DEVICES {
            // NVIDIA numbers its device files from zero.
            for _ in 0..want.count {
                let file = format!("/dev/nvidia{gpus}");
                config.devices.push(device(file, want.model.as_ref()));
                gpus += 1;
            }
        } else {
            config.counts.push(CountConfig {
                kind: want.kind.clone(),
                model: want.model.clone(),
                count: want.count,
            });
        }
    }
    // A device that is listed but not counted is one that no job is kept away from.
    let counted = |e: &&&Entry| gres.iter().any(|g| g.kind == e.name);
    for e in entries.iter().filter(counted) {
        if !SHARING.contains(&e.name.as_str()) && e.files.iter().any(|f| !used.contains(&**f)) {
            let why = "gres.conf lists more files than Gres=; the rest are not managed";
            b.notice(&e.place, &e.name, true, why);
        }
    }
}

/// Splits `total` into `n` parts that differ by at most one.
fn spread(total: u32, n: usize) -> impl Iterator<Item = u32> {
    let n = u32::try_from(n).unwrap_or(u32::MAX).max(1);
    (0..n).map(move |i| total / n + u32::from(i < total % n))
}

/// Puts the shards of a node onto its GPUs.
fn share(b: &mut Builder, node: &mut Node, entries: &[&Entry]) {
    let Node {
        config,
        gres,
        place,
    } = node;
    for want in gres.iter().filter(|g| SHARING.contains(&g.kind.as_str())) {
        let gpus: Vec<&mut DeviceConfig> = config
            .devices
            .iter_mut()
            .filter(|d| d.kind == "gpu" && d.shared_as.is_none())
            .filter(|d| want.model.is_none() || d.model == want.model)
            .collect();
        if gpus.is_empty() {
            b.notice(place, &want.kind, true, "there is no GPU to share");
            continue;
        }
        let mut units = vec![0_u32; gpus.len()];
        for e in entries
            .iter()
            .filter(|e| e.name == want.kind && !e.files.is_empty())
        {
            let count = e.count.unwrap_or(e.files.len() as u32);
            for (file, part) in e.files.iter().zip(spread(count, e.files.len())) {
                match gpus.iter().position(|d| d.file.as_deref() == Some(file)) {
                    Some(i) => units[i] = units[i].saturating_add(part),
                    None => b.notice(&e.place, file, true, "no GPU has this device file"),
                }
            }
        }
        if units.iter().all(|u| *u == 0) {
            units = spread(want.count, gpus.len()).collect();
        } else if units.iter().map(|u| u64::from(*u)).sum::<u64>() != u64::from(want.count) {
            let why = "gres.conf counts them differently from Gres=; gres.conf is followed";
            b.notice(place, &want.kind, true, why);
        }
        for (gpu, units) in gpus.into_iter().zip(units).filter(|(_, u)| *u > 0) {
            gpu.units = units;
            gpu.shared_as = Some(want.kind.clone());
        }
    }
}

/// Every binding in a unified document must apply to the node and resource
/// it names. Do this before implicit NVIDIA numbers can mask a bad binding.
fn bindings(node: &Node, entries: &[&Entry]) -> Result<(), ConfError> {
    let gres = &node.gres;
    for (i, g) in gres.iter().enumerate() {
        if g.count == 0
            || (g.kind == "gpu" && g.count > MAX_DEVICES)
            || gres[..i].iter().any(|prev| {
                prev.kind == g.kind
                    && (g.model.is_none() || prev.model.is_none() || prev.model == g.model)
            })
        {
            return Err(node
                .place
                .error(format!("invalid or ambiguous Gres={}", g.kind)));
        }
    }
    let mut owned = HashSet::new();
    let mut shared = HashSet::new();
    let mut counted = HashSet::new();
    for e in entries.iter().filter(|e| !e.name.is_empty()) {
        let mut matches = gres.iter().filter(|g| {
            g.kind == e.name && (e.model.is_none() || g.model.is_none() || e.model == g.model)
        });
        let Some(resource) = matches.next() else {
            return Err(e.place.error(format!(
                "{} has no matching Gres={}",
                node.config.name, e.name
            )));
        };
        if matches.next().is_some() {
            return Err(e.place.error("specify Type to select a single Gres model"));
        }
        let sharing = SHARING.contains(&e.name.as_str());
        let files = if sharing { &mut shared } else { &mut owned };
        for file in &e.files {
            let path = std::path::Path::new(file);
            if !path.is_absolute()
                || path
                    .components()
                    .any(|c| c == std::path::Component::ParentDir)
                || !files.insert(path)
            {
                return Err(e
                    .place
                    .error(format!("invalid or duplicate device path {file}")));
            }
        }
        if e.files.is_empty() {
            if !counted.insert((&resource.kind, &resource.model)) || e.count != Some(resource.count)
            {
                return Err(e
                    .place
                    .error("a count-only Gres entry must match the node's Count"));
            }
        } else if !sharing && e.count.is_some_and(|n| n as usize != e.files.len()) {
            return Err(e
                .place
                .error("Count does not match the number of device files"));
        }
    }
    Ok(())
}

pub(crate) fn apply(b: &mut Builder, nodes: &mut [Node], lines: &[Line]) -> Result<(), ConfError> {
    let mut entries: Vec<Entry> = lines
        .iter()
        .map(|line| entry(b, line))
        .collect::<Result<_, _>>()?;
    for entry in &mut entries {
        if let Some(selected) = &mut entry.nodes
            && selected.iter().any(|n| hostlist::magic(n))
        {
            let inventory: Vec<_> = nodes.iter().map(|n| n.config.name.as_str()).collect();
            let patterns: Vec<_> = selected.iter().cloned().collect();
            let resolved = hostlist::resolve("node", &patterns, &inventory)
                .map_err(|why| entry.place.error(why))?;
            *selected = resolved.into_iter().collect();
        }
    }
    if b.strict {
        let names: HashSet<_> = nodes.iter().map(|n| &n.config.name).collect();
        for e in &entries {
            if let Some(set) = &e.nodes
                && set.iter().any(|name| !names.contains(name))
            {
                return Err(e.place.error("Gres binding names an unknown node"));
            }
        }
    }
    for node in nodes.iter_mut() {
        let name = &node.config.name;
        let here: Vec<&Entry> = entries
            .iter()
            .filter(|e| e.nodes.as_ref().is_none_or(|n| n.contains(name)))
            .collect();
        if b.strict {
            bindings(node, &here)?;
        }
        hand_out(b, node, &here);
        if b.strict {
            let files: HashSet<_> = node
                .config
                .devices
                .iter()
                .filter_map(|d| d.file.as_deref())
                .collect();
            if files.len() != node.config.devices.len() {
                return Err(node
                    .place
                    .error("duplicate device path after assigning GPU numbers"));
            }
        }
        share(b, node, &here);
        for g in &node.gres {
            if !b.cluster.gres_types.contains(&g.kind) {
                b.cluster.gres_types.push(g.kind.clone());
                b.notice(&node.place, &g.kind, false, "is missing from GresTypes");
            }
        }
    }
    for e in entries.iter().filter(|e| !e.name.is_empty()) {
        let listed = |n: &Node| n.gres.iter().any(|g| g.kind == e.name);
        if !nodes.iter().any(listed) {
            b.notice(
                &e.place,
                &e.name,
                true,
                "no node has it in Gres=, so it is ignored",
            );
        }
    }
    Ok(())
}
