//! What the cluster is made of and how it is doing: nodes, partitions, reservations,
//! licences, the controller's counters and the few things done to them.

use std::collections::HashSet;
use std::time::Instant;

use purr_core::cluster::{PartitionConfig, PartitionState};
use purr_core::msg::{ErrorCode, NodeTarget, Reply, Request};
use purr_core::topology::{Plugin, Topology};
use purr_core::view::{Answer, ClusterView, NodeView, Query};
use purr_net::ClientMsg;
use purr_net::json::Value;

use super::jobs::changed;
use super::reply::{Failure, during};
use super::route::Call;
use super::values::{self, Number};
use crate::ctl::CtlError;
use crate::facts::People;
use crate::json::{Json, Num};
use crate::scontrol::reservations::{self, Unmade};
use crate::{launch, nodes, scontrol, sdiag, sinfo};

const NODES: &str = "slurm_load_node";
const PARTITIONS: &str = "slurm_load_partitions";
const RESERVATIONS: &str = "slurm_load_reservations";
const RESERVE: &str = "slurm_create_reservation";
const UPDATE: &str = "slurm_update";

/// The nodes, partitions and reservations.
fn cluster(call: &mut Call, source: &'static str) -> Result<ClusterView, Failure> {
    let view = call.way.ctl().and_then(crate::ctl::Controller::cluster);
    let view = view.map_err(during(source))?;
    call.cluster.clone_from(&view.name);
    Ok(view)
}

/// The path's name of something.
fn argument(call: &Call) -> &str {
    call.args.first().map_or("", String::as_str)
}

pub(super) fn ping(call: &mut Call, j: &mut Json) -> Result<(), Failure> {
    let started = Instant::now();
    let answer = call.way.ctl().and_then(|c| c.ask(Query::Ping));
    let latency = started.elapsed().as_micros();
    let (host, up) = match answer {
        Ok(Answer::Pong {
            host,
            cluster: name,
            ..
        }) => {
            call.cluster = name;
            (host, true)
        }
        // Whoever is not believed is told just that.
        Err(why @ CtlError::Refused(_)) => return Err(Failure::lost(&why, "slurm_ping")),
        _ => (launch::hostname(), false),
    };
    j.arr("pings", |j| {
        j.obj("", |j| {
            j.str("hostname", &host);
            j.str("pinged", if up { "UP" } else { "DOWN" });
            j.raw("responding", up);
            j.raw("latency", latency);
            j.str("mode", "primary");
            j.raw("primary", true);
        });
    });
    Ok(())
}

pub(super) fn diag(call: &mut Call, j: &mut Json) -> Result<(), Failure> {
    let answer = call.way.ctl().and_then(|c| c.ask(Query::Stats));
    let Answer::Stats(stats) = answer.map_err(during("slurm_get_statistics"))? else {
        return Err(Failure::lost(&CtlError::Unexpected, "slurm_get_statistics"));
    };
    sdiag::members(j, &stats);
    Ok(())
}

/// The partitions that `scontrol` would show to who asks.
fn visible<'v>(call: &Call, view: &'v ClusterView) -> Vec<&'v PartitionConfig> {
    let who = call.way.who();
    let shown = |p: &&PartitionConfig| !nodes::closed_to(p, who.uid, || who.gids.clone());
    view.partitions.iter().filter(shown).collect()
}

fn write_nodes(call: &Call, j: &mut Json, view: &ClusterView, chosen: &[&NodeView]) {
    let shown = visible(call, view);
    let people = People::default();
    j.arr("nodes", |j| {
        for node in chosen {
            let theirs = shown.iter().filter(|p| p.nodes.contains(&node.config.name));
            let theirs: Vec<&str> = theirs.map(|p| p.name.as_str()).collect();
            j.obj("", |j| {
                scontrol::show::node_json(j, node, view, &theirs, &people);
            });
        }
    });
    j.num("last_update", Num::from(Some(view.now.secs())));
}

pub(super) fn nodes(call: &mut Call, j: &mut Json) -> Result<(), Failure> {
    let view = cluster(call, NODES)?;
    let all: Vec<&NodeView> = view.nodes.iter().collect();
    write_nodes(call, j, &view, &all);
    Ok(())
}

pub(super) fn node(call: &mut Call, j: &mut Json) -> Result<(), Failure> {
    let view = cluster(call, NODES)?;
    let targets = values::hosts(&[argument(call)])?;
    let names: HashSet<String> = if crate::glob::magic(argument(call)) {
        let inventory: Vec<_> = view.nodes.iter().map(|n| n.config.name.as_str()).collect();
        crate::glob::resolve(&targets, &inventory)
            .map_err(Failure::bad)?
            .into_iter()
            .collect()
    } else {
        targets.into_iter().collect()
    };
    let chosen: Vec<&NodeView> = view
        .nodes
        .iter()
        .filter(|n| names.contains(&n.config.name))
        .collect();
    if chosen.is_empty() {
        let why = format!("there is no node {}", argument(call));
        return Err(Failure::missing(ErrorCode::InvalidNodeName, why, NODES));
    }
    write_nodes(call, j, &view, &chosen);
    Ok(())
}

/// What an `update_node_msg` changes.
#[derive(Default)]
struct NodeChange {
    names: Vec<String>,
    state: Option<NodeTarget>,
    reason: Option<String>,
}

impl NodeChange {
    fn read(members: &[(String, Value)]) -> Result<Self, Failure> {
        let mut change = Self::default();
        let mut words = Vec::new();
        for (name, value) in members {
            match name.as_str() {
                "name" | "hostname" => {
                    words.extend(values::list(value, name)?);
                }
                "state" => {
                    change.state = match values::list(value, name)?[..] {
                        [] => None,
                        ["RESUME" | "UNDRAIN" | "IDLE"] => Some(NodeTarget::Resume),
                        ["DRAIN"] => Some(NodeTarget::Drain),
                        ["DOWN"] => Some(NodeTarget::Down),
                        ["SOAK"] => Some(NodeTarget::Soak),
                        ["QUARANTINE"] => Some(NodeTarget::Quarantine),
                        _ => {
                            let code = ErrorCode::NodeState;
                            let why = "the states to ask for are DRAIN, DOWN, RESUME, UNDRAIN, SOAK and QUARANTINE";
                            return Err(Failure::new(400, code.text(), why, UPDATE));
                        }
                    };
                }
                "reason" => change.reason = values::text(value, name)?.map(str::to_owned),
                other => {
                    let why = format!("Update of this parameter is not supported: {other}");
                    return Err(Failure::bad(why));
                }
            }
        }
        change.names = values::hosts(&words)?;
        Ok(change)
    }

    fn apply(self, call: &mut Call) -> Result<(), Failure> {
        let ends = matches!(self.state, Some(NodeTarget::Drain | NodeTarget::Down));
        if ends && self.reason.is_none() {
            return Err(Failure::bad(
                "You must specify a reason when DOWNING or DRAINING a node. Request denied",
            ));
        }
        if self.state.is_none() && self.reason.is_none() {
            return Err(Failure::bad("No changes specified"));
        }
        if self.names.is_empty() {
            let code = ErrorCode::InvalidNodeName;
            return Err(Failure::new(400, code.text(), "no node is named", UPDATE));
        }
        if self.names.iter().any(|n| crate::glob::magic(n)) {
            return Err(Failure::bad(
                "HTTP changes require explicit node names or ranges",
            ));
        }
        let request = Request::UpdateNode {
            nodes: self.names,
            state: self.state,
            reason: self.reason,
        };
        match changed(call, request, UPDATE)?.into_iter().next() {
            Some((_, why)) => Err(Failure::refused(&why, UPDATE)),
            None => Ok(()),
        }
    }
}

pub(super) fn update_node(call: &mut Call, _j: &mut Json) -> Result<(), Failure> {
    let mut change = NodeChange::read(&call.object()?)?;
    change.names = values::hosts(&[argument(call)])?;
    change.apply(call)
}

pub(super) fn update_nodes(call: &mut Call, _j: &mut Json) -> Result<(), Failure> {
    NodeChange::read(&call.object()?)?.apply(call)
}

fn write_partitions(j: &mut Json, view: &ClusterView, chosen: &[&PartitionConfig]) {
    let people = People::default();
    j.arr("partitions", |j| {
        for partition in chosen {
            j.obj("", |j| sinfo::partition_json(j, partition, view, &people));
        }
    });
    j.num("last_update", Num::from(Some(view.now.secs())));
}

pub(super) fn partitions(call: &mut Call, j: &mut Json) -> Result<(), Failure> {
    let view = cluster(call, PARTITIONS)?;
    let all = call
        .param("flags")
        .is_some_and(|f| f.split(',').any(|f| f == "ALL"));
    let chosen = if all {
        view.partitions.iter().collect()
    } else {
        visible(call, &view)
    };
    write_partitions(j, &view, &chosen);
    Ok(())
}

pub(super) fn partition(call: &mut Call, j: &mut Json) -> Result<(), Failure> {
    let view = cluster(call, PARTITIONS)?;
    let name = argument(call);
    let patterns = crate::glob::list(Some(name)).map_err(Failure::bad)?;
    let found: Vec<_> = visible(call, &view)
        .into_iter()
        .filter(|p| crate::glob::any(&patterns, &p.name))
        .collect();
    if found.is_empty() {
        let why = format!("there is no partition {name}");
        let code = ErrorCode::InvalidPartition;
        return Err(Failure::missing(code, why, PARTITIONS));
    }
    write_partitions(j, &view, &found);
    Ok(())
}

fn partition_state(members: &[(String, Value)]) -> Result<PartitionState, Failure> {
    let mut state = None;
    for (field, value) in members {
        match field.as_str() {
            "state" => {
                let words = values::list(value, field)?;
                state = match words.as_slice() {
                    [] => None,
                    [one] => Some(match one.to_ascii_uppercase().as_str() {
                        "UP" => PartitionState::Up,
                        "DOWN" => PartitionState::Down,
                        "DRAIN" => PartitionState::Drain,
                        "INACTIVE" => PartitionState::Inactive,
                        _ => {
                            let why = "the states to ask for are UP, DOWN, DRAIN and INACTIVE";
                            return Err(Failure::new(400, ErrorCode::Invalid.text(), why, UPDATE));
                        }
                    }),
                    _ => {
                        let why = "the states to ask for are UP, DOWN, DRAIN and INACTIVE";
                        return Err(Failure::new(400, ErrorCode::Invalid.text(), why, UPDATE));
                    }
                };
            }
            other => {
                let why = format!("Update of this parameter is not supported: {other}");
                return Err(Failure::bad(why));
            }
        }
    }
    state.ok_or_else(|| Failure::bad("No changes specified"))
}

pub(super) fn update_partition(call: &mut Call, _j: &mut Json) -> Result<(), Failure> {
    let name = argument(call);
    if name.is_empty() {
        let code = ErrorCode::InvalidPartition;
        return Err(Failure::new(
            400,
            code.text(),
            "no partition is named",
            UPDATE,
        ));
    }
    if crate::glob::magic(name) {
        return Err(Failure::bad(
            "HTTP changes require explicit partition names",
        ));
    }
    let state = partition_state(&call.object()?)?;
    let request = Request::UpdatePartition {
        name: name.to_owned(),
        state,
    };
    match changed(call, request, UPDATE)?.into_iter().next() {
        Some((_, why)) => Err(Failure::refused(&why, UPDATE)),
        None => Ok(()),
    }
}

fn write_topology(j: &mut Json, topology: &Topology) {
    let block = match topology.plugin {
        Plugin::Block => true,
        Plugin::Flat | Plugin::Tree => false,
    };
    let size = |level: usize| topology.block_sizes.get(level).copied().unwrap_or(0);
    let mut index = 0_usize;
    j.arr("topology", |j| {
        for unit in &topology.units {
            j.obj("", |j| {
                if block {
                    j.str("BlockName", &unit.name);
                    j.raw("BlockIndex", index);
                    j.raw("BlockSize", size(0));
                } else {
                    j.str("SwitchName", &unit.name);
                    j.raw("Level", unit.level);
                    j.raw("LinkSpeed", unit.link_speed);
                }
                j.strs("Nodes", unit.nodes.iter().map(String::as_str));
                if !unit.switches.is_empty() {
                    j.strs("Switches", unit.switches.iter().map(String::as_str));
                }
            });
            index += 1;
        }
        if block {
            for level in 1..topology.block_sizes.len() {
                let width = topology.blocks_in(level);
                for base in topology.units.chunks(width) {
                    let names: Vec<&str> = base.iter().map(|u| u.name.as_str()).collect();
                    let nodes = base.iter().flat_map(|u| u.nodes.iter().map(String::as_str));
                    j.obj("", |j| {
                        j.str("AggregatedBlock", &purr_core::hostlist::compress(&names));
                        j.raw("BlockIndex", index);
                        j.raw("BlockSize", size(level));
                        j.strs("Nodes", nodes);
                    });
                    index += 1;
                }
            }
        }
    });
}

pub(super) fn topology(call: &mut Call, j: &mut Json) -> Result<(), Failure> {
    const SOURCE: &str = "slurm_load_topo";
    let config = call
        .way
        .ctl()
        .and_then(crate::ctl::Controller::config)
        .map_err(during(SOURCE))?;
    call.cluster.clone_from(&config.name);
    write_topology(j, &config.topology);
    Ok(())
}

/// The `reservations` member, with those that `wanted` picks.
fn write_reservations(j: &mut Json, view: &ClusterView, wanted: impl Fn(&str) -> bool) {
    j.arr("reservations", |j| {
        for reservation in view.reservations.iter().filter(|r| wanted(&r.name)) {
            j.obj("", |j| reservations::json(j, reservation, view));
        }
    });
    j.num("last_update", Num::from(Some(view.now.secs())));
}

pub(super) fn reservations(call: &mut Call, j: &mut Json) -> Result<(), Failure> {
    let view = cluster(call, RESERVATIONS)?;
    write_reservations(j, &view, |_| true);
    Ok(())
}

pub(super) fn reservation(call: &mut Call, j: &mut Json) -> Result<(), Failure> {
    let view = cluster(call, RESERVATIONS)?;
    let name = argument(call);
    let patterns = crate::glob::list(Some(name)).map_err(Failure::bad)?;
    if !view
        .reservations
        .iter()
        .any(|r| crate::glob::any(&patterns, &r.name))
    {
        let why = format!("there is no reservation {name}");
        let code = ErrorCode::Reservation;
        return Err(Failure::missing(code, why, RESERVATIONS));
    }
    write_reservations(j, &view, |found| crate::glob::any(&patterns, found));
    Ok(())
}

/// The key of `scontrol` for each field of a `reservation_desc_msg`.
pub(super) const RESERVATION_KEYS: &[(&str, &str)] = &[
    ("accounts", "Accounts"),
    ("burst_buffer", "BurstBuffer"),
    ("comment", "Comment"),
    ("core_count", "CoreCnt"),
    ("duration", "Duration"),
    ("end_time", "EndTime"),
    ("features", "Features"),
    ("flags", "Flags"),
    ("groups", "Groups"),
    ("licenses", "Licenses"),
    ("max_start_delay", "MaxStartDelay"),
    ("name", "ReservationName"),
    ("node_count", "NodeCnt"),
    ("node_list", "Nodes"),
    ("partition", "PartitionName"),
    ("start_time", "StartTime"),
    ("tres", "TRES"),
    ("users", "Users"),
];

/// The words of `scontrol` that say what a `reservation_desc_msg` says.
fn reservation_words(call: &mut Call, members: &[(String, Value)]) -> Result<Vec<String>, Failure> {
    let mut words = Vec::new();
    for (name, value) in members {
        let Some((_, key)) = RESERVATION_KEYS.iter().find(|k| k.0 == name) else {
            call.warn(format!("{name} is not known and has no effect"), RESERVE);
            continue;
        };
        let word = match name.as_str() {
            "start_time" | "end_time" => values::instant(value, name)?,
            "duration" if value.as_str().is_some() => value.as_str().map(str::to_owned),
            "duration" | "node_count" | "core_count" | "max_start_delay" => {
                match values::number(value, name)? {
                    Number::Unset => None,
                    Number::Infinite => Some("UNLIMITED".to_owned()),
                    Number::Is(n) => Some(n.to_string()),
                }
            }
            "tres" => (*value != Value::Null).then(|| "set".to_owned()),
            _ => {
                // exhaustive-ok: matching &str reservation field name
                let list = values::list(value, name)?;
                if name == "node_list" {
                    values::bounded(list.iter().copied())?;
                }
                (!list.is_empty()).then(|| list.join(","))
            }
        };
        words.extend(word.map(|word| format!("{key}={word}")));
    }
    Ok(words)
}

/// Whether a field of this name is parsed as part of a `reservation_desc_msg`.
#[cfg(test)]
pub(super) fn reads_reservation(name: &str, value: &Value) -> bool {
    let mut call = Call {
        way: super::auth::Way::new(super::auth::Proof::Kernel(purr_core::spec::Cred {
            uid: 0,
            gid: 0,
            groups: Vec::new(),
        })),
        args: Vec::new(),
        params: Vec::new(),
        body: Vec::new(),
        content_type: None,
        warnings: Vec::new(),
        cluster: String::new(),
    };
    let members = [(name.to_owned(), value.clone())];
    reservation_words(&mut call, &members).is_ok() && call.warnings.is_empty()
}

/// Creates the reservation, or changes the one of its name. Returns the name.
fn create_or_change(call: &mut Call, members: &[(String, Value)]) -> Result<String, Failure> {
    let words = reservation_words(call, members)?;
    let view = cluster(call, RESERVE)?;
    let named = members.iter().find(|m| m.0 == "name");
    let named = named.and_then(|m| m.1.as_str());
    let update = view
        .reservations
        .iter()
        .any(|r| Some(r.name.as_str()) == named);
    let spec = reservations::request(&words, update, &view, false).map_err(|why| match why {
        Unmade::Mistaken(why) => Failure::bad(why),
        Unmade::Refused(code) => Failure::refused(&code.into(), RESERVE),
        Unmade::Both => Failure::bad("Reservations can't have users and groups specified"),
    })?;
    let request = Request::Reserve(Box::new(spec));
    let reply = call.way.ctl().and_then(|c| c.request(request));
    match reply.map_err(during(RESERVE))? {
        Reply::Reserved(name) => Ok(name),
        Reply::Refused(why) => Err(Failure::refused(&why, RESERVE)),
        Reply::Failed(failed) => match failed.into_iter().next() {
            Some((_, why)) => Err(Failure::refused(&why, RESERVE)),
            None => Err(Failure::lost(&CtlError::Unexpected, RESERVE)),
        },
        Reply::Submitted { .. }
        | Reply::Estimate { .. }
        | Reply::Event(_)
        | Reply::Accounted(_)
        | Reply::Undone { .. }
        | Reply::Service(_)
        | Reply::Sweep(_)
        | Reply::Dispatch(_)
        | Reply::Federation(_)
        | Reply::Artifact(_, _)
        | Reply::TriggerSet(_) => Err(Failure::lost(&CtlError::Unexpected, RESERVE)),
    }
}

/// Writes the reservations that were just made or changed.
fn show_made(call: &mut Call, j: &mut Json, made: &[String]) -> Result<(), Failure> {
    let view = cluster(call, RESERVATIONS)?;
    write_reservations(j, &view, |name| made.iter().any(|m| m == name));
    Ok(())
}

pub(super) fn reserve(call: &mut Call, j: &mut Json) -> Result<(), Failure> {
    let members = call.object()?;
    let name = create_or_change(call, &members)?;
    show_made(call, j, &[name])
}

pub(super) fn reserve_many(call: &mut Call, j: &mut Json) -> Result<(), Failure> {
    let members = call.object()?;
    let wanted = members.iter().find(|m| m.0 == "reservations");
    let wanted = wanted.and_then(|m| m.1.as_array());
    let wanted = wanted.ok_or_else(|| Failure::bad("there is no list of reservations"))?;
    let mut made = Vec::new();
    for one in wanted {
        let Value::Object(members) = one else {
            return Err(Failure::bad("a reservation is not a JSON object"));
        };
        made.push(create_or_change(call, members)?);
    }
    show_made(call, j, &made)
}

pub(super) fn unreserve(call: &mut Call, _j: &mut Json) -> Result<(), Failure> {
    let request = Request::Unreserve(argument(call).to_owned());
    match changed(call, request, "slurm_delete_reservation")?
        .into_iter()
        .next()
    {
        Some((_, why)) => Err(Failure::refused(&why, "slurm_delete_reservation")),
        None => Ok(()),
    }
}

pub(super) fn licenses(call: &mut Call, j: &mut Json) -> Result<(), Failure> {
    let view = cluster(call, "slurm_load_licenses")?;
    j.arr("licenses", |j| {
        for license in &view.licenses {
            j.obj("", |j| scontrol::license(j, license));
        }
    });
    j.num("last_update", Num::from(Some(view.now.secs())));
    Ok(())
}

pub(super) fn reconfigure(call: &mut Call, _j: &mut Json) -> Result<(), Failure> {
    const SOURCE: &str = "slurm_reconfigure";
    let done = call
        .way
        .ctl()
        .and_then(|c| c.command(&ClientMsg::Reconfigure));
    done.map_err(during(SOURCE))?.map_err(|why| {
        let denied = why.starts_with(ErrorCode::AccessDenied.text());
        let status = if denied { 403 } else { 500 };
        Failure::new(status, &why, why.clone(), SOURCE)
    })
}

#[cfg(test)]
mod tests {
    use purr_core::topology::Unit;
    use purr_net::json;

    use super::*;

    fn unit(name: &str, level: u32, nodes: &[&str], below: &[&str]) -> Unit {
        let owned = |list: &[&str]| list.iter().map(|s| (*s).to_owned()).collect();
        Unit {
            name: name.into(),
            nodes: owned(nodes),
            switches: owned(below),
            level,
            link_speed: 100,
        }
    }

    fn parsed(text: &str) -> Result<Vec<(String, Value)>, String> {
        match json::parse(text.as_bytes()).map_err(|e| e.to_string())? {
            Value::Object(members) => Ok(values::once(members)),
            other => Err(format!("expected object: {other:?}")),
        }
    }

    #[test]
    fn partition_state_accepts_all_states_and_rejects_invalid_requests() {
        for (body, expected) in [
            (r#"{"state":["UP"]}"#, PartitionState::Up),
            (r#"{"state":["DOWN"]}"#, PartitionState::Down),
            (r#"{"state":["DRAIN"]}"#, PartitionState::Drain),
            (r#"{"state":["INACTIVE"]}"#, PartitionState::Inactive),
            (r#"{"state":"drain"}"#, PartitionState::Drain),
        ] {
            let members = parsed(body).ok();
            assert_eq!(
                members.as_deref().and_then(|m| partition_state(m).ok()),
                Some(expected),
                "{body}"
            );
        }
        for bad in [
            "{}",
            r#"{"state":[]}"#,
            r#"{"state":null}"#,
            r#"{"state":["BOGUS"]}"#,
            r#"{"state":["UP","DOWN"]}"#,
            r#"{"max_time":10}"#,
        ] {
            let members = parsed(bad).ok();
            let status = members
                .as_deref()
                .and_then(|m| partition_state(m).err())
                .map(|f| f.status);
            assert_eq!(status, Some(400), "{bad}");
        }
    }

    #[test]
    fn topology_document_matches_flat_tree_and_block_layouts() {
        let flat = Json::document(|j| write_topology(j, &Topology::default()));
        let flat_val = json::parse(flat.as_bytes()).ok();
        let flat_items = flat_val
            .as_ref()
            .and_then(|v| v.get("topology"))
            .and_then(Value::as_array);
        assert_eq!(flat_items.map(<[purr_net::json::Value]>::len), Some(0));

        let tree = Topology {
            plugin: Plugin::Tree,
            units: vec![
                unit("s1", 0, &["n1", "n2"], &[]),
                unit("top", 1, &["n1", "n2"], &["s1"]),
            ],
            ..Topology::default()
        };
        let tree_doc = Json::document(|j| write_topology(j, &tree));
        let tree_val = json::parse(tree_doc.as_bytes()).ok();
        let items = tree_val
            .as_ref()
            .and_then(|v| v.get("topology"))
            .and_then(Value::as_array);
        assert_eq!(items.map(<[purr_net::json::Value]>::len), Some(2));
        let top = items.and_then(|a| a.get(1));
        assert_eq!(
            top.and_then(|v| v.get("SwitchName"))
                .and_then(Value::as_str),
            Some("top")
        );
        assert_eq!(
            top.and_then(|v| v.get("Level")).and_then(Value::as_i64),
            Some(1)
        );
        assert_eq!(
            top.and_then(|v| v.get("LinkSpeed")).and_then(Value::as_i64),
            Some(100)
        );
        assert!(top.and_then(|v| v.get("Switches")).is_some());

        let block = Topology {
            plugin: Plugin::Block,
            block_sizes: vec![2, 4],
            units: vec![
                unit("b1", 0, &["n1", "n2"], &[]),
                unit("b2", 0, &["n3", "n4"], &[]),
            ],
            ..Topology::default()
        };
        let block_doc = Json::document(|j| write_topology(j, &block));
        let block_val = json::parse(block_doc.as_bytes()).ok();
        let items = block_val
            .as_ref()
            .and_then(|v| v.get("topology"))
            .and_then(Value::as_array);
        assert_eq!(items.map(<[purr_net::json::Value]>::len), Some(3));
        let agg = items.and_then(|a| a.get(2));
        assert_eq!(
            agg.and_then(|v| v.get("AggregatedBlock"))
                .and_then(Value::as_str),
            Some("b[1-2]")
        );
        assert_eq!(
            agg.and_then(|v| v.get("BlockIndex"))
                .and_then(Value::as_i64),
            Some(2)
        );
        assert_eq!(
            agg.and_then(|v| v.get("BlockSize")).and_then(Value::as_i64),
            Some(4)
        );
    }
}
