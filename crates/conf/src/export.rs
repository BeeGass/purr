//! A copy of the accepted main file, independent of subsequent disk edits.
//! Runtime node and partition states are projected onto one captured turn.

use std::collections::BTreeMap;
use std::fmt::{self, Write as _};
use std::path::{Path, PathBuf};

use purr_core::cluster::{NodeAdmin, PartitionState};
use purr_core::view::ClusterView;

use crate::syntax::Line;

/// The file and its accepted input. Never expose the contents through a
/// public cluster view or through formatting a daemon diagnostic.
pub struct ConfigSource {
    path: PathBuf,
    input: Input,
}

enum Input {
    Legacy(Vec<Vec<(String, String)>>),
    Unified(String),
}

impl fmt::Debug for ConfigSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConfigSource")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

fn partition(state: PartitionState) -> &'static str {
    match state {
        PartitionState::Up => "UP",
        PartitionState::Inactive => "INACTIVE",
        PartitionState::Down => "DOWN",
        PartitionState::Drain => "DRAIN",
    }
}

fn node(state: NodeAdmin) -> &'static str {
    match state {
        NodeAdmin::Up => "UNKNOWN",
        NodeAdmin::Down => "DOWN",
        NodeAdmin::Drain => "DRAIN",
        NodeAdmin::Soak => "SOAK",
        NodeAdmin::Quarantine => "QUARANTINE",
    }
}

fn changes(view: &ClusterView) -> impl Iterator<Item = (&str, &str, Option<&str>)> {
    view.nodes.iter().filter_map(|n| {
        let reason = n.status.reason.as_ref().map(|why| why.text.as_str());
        (n.config.initial != n.status.admin || n.config.reason.as_deref() != reason)
            .then(|| (n.config.name.as_str(), node(n.status.admin), reason))
    })
}

fn field(out: &mut String, key: &str, value: &str) -> Result<(), String> {
    if value.chars().any(|c| c.is_control() || c == '"') || value.contains("\\#") {
        return Err(format!(
            "{key} cannot be represented losslessly in a configuration line"
        ));
    }
    if value.is_empty() || value.contains([' ', '#']) || value.ends_with('\\') {
        let _ = write!(out, "{key}=\"{value}\"");
    } else {
        let _ = write!(out, "{key}={value}");
    }
    Ok(())
}

impl ConfigSource {
    pub(crate) fn capture(path: &Path, lines: &[Line], unified: Option<String>) -> Self {
        let input = match unified {
            Some(s) => Input::Unified(s),
            None => Input::Legacy(lines.iter().map(|l| l.pairs.clone()).collect()),
        };
        Self {
            path: std::path::absolute(path).unwrap_or_else(|_| path.into()),
            input,
        }
    }

    /// Returns the absolute input path, syntax and reloadable file contents.
    /// Includes have already been expanded by the normal loader.
    ///
    /// # Errors
    ///
    /// Returns an error if the accepted path is not valid UTF-8, a field value
    /// cannot be represented losslessly, a unified TOML document is missing
    /// valid partition or down-node tables, or the exported configuration
    /// exceeds the loader size limit.
    pub fn render(&self, view: &ClusterView) -> Result<(String, bool, String), String> {
        let path = self
            .path
            .to_str()
            .ok_or("the configuration path is not UTF-8")?;
        let states = view
            .partitions
            .iter()
            .map(|p| (p.name.as_str(), partition(p.state)))
            .collect::<BTreeMap<_, _>>();
        let text = match &self.input {
            Input::Legacy(lines) => {
                let mut output = String::new();
                for line in lines {
                    let state = line.first().and_then(|(key, name)| {
                        key.eq_ignore_ascii_case("PartitionName")
                            .then(|| states.get(name.as_str()))
                            .flatten()
                    });
                    let mut sep = "";
                    for (key, value) in line {
                        if state.is_some() && key.eq_ignore_ascii_case("state") {
                            continue;
                        }
                        output.push_str(sep);
                        field(&mut output, key, value)?;
                        sep = " ";
                    }
                    if let Some(s) = state {
                        let _ = write!(output, " State={s}");
                    }
                    output.push('\n');
                }
                for (name, state, reason) in changes(view) {
                    field(&mut output, "DownNodes", name)?;
                    let _ = write!(output, " State={state}");
                    if let Some(reason) = reason {
                        output.push(' ');
                        field(&mut output, "Reason", reason)?;
                    }
                    output.push('\n');
                }
                output
            }
            Input::Unified(document) => {
                let mut tables: toml::Table =
                    toml::from_str(document).map_err(|e| e.to_string())?;
                let partitions = tables
                    .get_mut("partitions")
                    .and_then(toml::Value::as_array_mut)
                    .ok_or("no partition table in the accepted document")?;
                for value in partitions {
                    let table = value.as_table_mut().ok_or("invalid partition table")?;
                    let name = table
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case("PartitionName"))
                        .and_then(|(_, v)| v.as_str())
                        .ok_or("missing partition name")?;
                    let state = *states.get(name).ok_or("partition has no live state")?;
                    table.retain(|k, _| !k.eq_ignore_ascii_case("state"));
                    table.insert("State".into(), toml::Value::String(state.into()));
                }
                for (name, state, reason) in changes(view) {
                    let mut row = toml::Table::new();
                    row.insert("DownNodes".into(), name.into());
                    row.insert("State".into(), state.into());
                    if let Some(text) = reason {
                        row.insert("Reason".into(), text.into());
                    }
                    tables
                        .entry("down")
                        .or_insert_with(|| toml::Value::Array(Vec::new()))
                        .as_array_mut()
                        .ok_or("invalid down-node table")?
                        .push(toml::Value::Table(row));
                }
                toml::to_string(&tables).map_err(|e| e.to_string())?
            }
        };
        if text.len() as u64 > crate::syntax::MAX_FILE {
            return Err("configuration export exceeds the loader limit".into());
        }
        Ok((
            path.to_owned(),
            matches!(self.input, Input::Unified(_)),
            text,
        ))
    }
}
