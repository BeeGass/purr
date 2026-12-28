//! The resources of an allocation by the names that limits and records use.

use super::Tres;
use crate::cluster::NodeConfig;
use crate::job::{Alloc, NodeAlloc};

/// Calls `f` with each resource held on one node: `cpu`, `mem` in MB, and `gres/kind` for
/// every kind of device or counted resource, also as `gres/kind:model` where the device has a
/// model. A whole device counts as one, a shared one by its shares.
pub fn on_node(
    alloc: &NodeAlloc,
    node: Option<&NodeConfig>,
    gres_names: &[String],
    f: &mut dyn FnMut(&str, u64),
) {
    let kind = |idx: u8| gres_names.get(usize::from(idx)).map_or("", String::as_str);
    f("cpu", u64::from(alloc.cpus));
    f("mem", alloc.mem_mb);
    for held in &alloc.devices {
        let device = node.and_then(|n| n.devices.get(usize::from(held.device)));
        let kind = kind(held.kind.0);
        let whole = device.is_none_or(|d| d.kind == kind);
        let amount = if whole { 1 } else { u64::from(held.units) };
        f(&format!("gres/{kind}"), amount);
        if let Some(model) = device.and_then(|d| d.model.as_deref()) {
            f(&format!("gres/{kind}:{model}"), amount);
        }
    }
    for held in &alloc.counts {
        f(
            &format!("gres/{}", kind(held.kind.0)),
            u64::from(held.units),
        );
    }
}

/// Everything an allocation holds, `node` and `billing` among it.
#[must_use]
pub fn tres_of<'a>(
    alloc: &Alloc,
    node: &dyn Fn(usize) -> Option<&'a NodeConfig>,
    gres_names: &[String],
) -> Tres {
    let mut out = Tres::new();
    for a in &alloc.nodes {
        on_node(a, node(a.node.idx()), gres_names, &mut |name, amount| {
            *out.entry(name.to_owned()).or_insert(0) += amount;
        });
    }
    out.insert("node".to_owned(), alloc.nodes.len() as u64);
    if alloc.billing > 0 {
        out.insert("billing".to_owned(), alloc.billing);
    }
    out
}
