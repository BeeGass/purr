//! The commands of `scontrol` that only ask: `show`, `ping` and `write batch_script`.

use std::io::Write;
use std::sync::Arc;

use purr_conf::grammar;
use purr_core::cluster::PartitionConfig;
use purr_core::hostlist;
use purr_core::job::{Job, JobState, StepId};
use purr_core::view::{Answer, JobFilter, LicenseView, NodeView, Query};

use super::{ENTITIES, Scontrol, ecosystem, keyword, show};
use crate::agent;
use crate::ctl::{Controller, CtlError};
use crate::facts::{self, Facts, People};
use crate::json::{Json, Num};
use crate::{jobjson, launch, nodes, sinfo, text};

impl Scontrol {
    pub(super) fn show(&mut self, words: &[String]) {
        let Some(first) = words.first() else {
            return self.fail("too few arguments for keyword:show");
        };
        let (entity, value) = match first.split_once('=') {
            Some((entity, value)) => (entity, Some(value)),
            None => (first.as_str(), words.get(1).map(String::as_str)),
        };
        match keyword(ENTITIES, entity) {
            Some("jobs" | "jobid") => self.show_jobs(value),
            Some("nodes") => self.show_nodes(value),
            Some("partitions") => self.show_partitions(value),
            Some("steps") => self.show_steps(value),
            Some("configuration") => self.show_config(),
            Some("daemons") => {
                agent::as_slurm();
                crate::emit("slurmctld slurmd\n");
            }
            Some("aliases") => self.show_aliases(value),
            Some(form @ ("hostnames" | "hostlist" | "hostlistsorted")) => {
                self.show_hosts(form, value);
            }
            Some("reservations" | "reservationname") => self.show_reservations(value),
            Some("assoc_mgr") => self.show_assoc_mgr(words.get(1..).unwrap_or_default()),
            Some("licenses") => self.show_licenses(value),
            Some("topology") => self.show_topology(value),
            Some("bbstat" | "burstbuffer") => self.show_burst_buffer(value),
            Some("power") => self.show_power(value),
            _ => self.fail(format_args!("invalid entity:{entity} for keyword:show")),
        }
    }

    fn show_licenses(&mut self, name: Option<&str>) {
        let Some(cluster) = self.ask("slurm_load_license", Controller::cluster) else {
            return;
        };
        let filters = match crate::glob::list(name) {
            Ok(names) => names,
            Err(why) => return self.fail(why),
        };
        let chosen = cluster.licenses.iter();
        let mut chosen: Vec<&LicenseView> = chosen
            .filter(|l| name.is_none() || crate::glob::any(&filters, &l.name))
            .collect();
        if self.options.json {
            return crate::emit(&Json::document(|j| {
                j.arr("licenses", |j| {
                    for l in &chosen {
                        j.obj("", |j| license(j, l));
                    }
                });
                j.trailer(&["show"], &cluster.name);
            }));
        }
        if self.answers_programs() {
            for l in chosen {
                crate::emit(&Json::compact(|j| license(j, l)));
            }
            return;
        }
        if cluster.licenses.is_empty() {
            return crate::emit("No licenses configured\n");
        }
        chosen.sort_by(|a, b| a.name.cmp(&b.name));
        let between = if self.options.oneliner { " " } else { "\n    " };
        for l in chosen {
            let free = l.total.saturating_sub(l.used);
            crate::emit(&format!(
                "LicenseName={}{between}Total={} Used={} Free={free} Reserved={} Remote=no\n",
                text::safe(&l.name),
                l.total,
                l.used,
                l.reserved,
            ));
        }
    }

    fn show_burst_buffer(&mut self, name: Option<&str>) {
        let Some(cluster) = self.ask("slurm_load_burst_stat", Controller::cluster) else {
            return;
        };
        let Some(eco) = self.ask("slurm_load_burst_stat", load_ecosystem) else {
            return;
        };
        let filters = match crate::glob::list(name) {
            Ok(names) => names,
            Err(why) => return self.fail(why),
        };
        let mut view = eco.burst_buffers;
        for recent in eco.recent_bb {
            if !view.claims.iter().any(|c| c.job == recent.job) {
                view.claims.push(recent);
            }
        }
        if name.is_some() {
            view.pools.retain(|p| crate::glob::any(&filters, &p.name));
            view.claims.retain(|c| crate::glob::any(&filters, &c.pool));
        }
        if self.options.json {
            return crate::emit(&ecosystem::bbstat_json(
                &view,
                &cluster.name,
                &["show", "bbstat"],
            ));
        }
        if self.answers_programs() {
            return crate::emit(&ecosystem::bbstat_compact(&view));
        }
        crate::emit(&ecosystem::format_bbstat(&view, self.options.oneliner));
    }

    fn show_power(&mut self, names: Option<&str>) {
        let Some(cluster) = self.ask("slurm_load_node", Controller::cluster) else {
            return;
        };
        let Some(eco) = self.ask("slurm_load_node", load_ecosystem) else {
            return;
        };
        let mut view = if !eco.power_save.nodes.is_empty() || eco.power_save.suspend_time.is_some()
        {
            eco.power_save
        } else {
            let Some(config) = self.ask("slurm_load_ctl_conf", Controller::config) else {
                return;
            };
            ecosystem::power_view_from_cluster(&cluster, Some(&config))
        };
        if let Some(names) = names {
            let patterns = match crate::glob::nodes(names) {
                Ok(patterns) => patterns,
                Err(why) => return self.fail(why),
            };
            let mut matched = Vec::new();
            for pattern in &patterns {
                let mut found = false;
                for node in &view.nodes {
                    if crate::glob::matches(pattern, &node.name, false) {
                        found = true;
                        if !matched.iter().any(
                            |n: &purr_core::machine::ecosystem::PowerNodeStatus| {
                                n.node == node.node
                            },
                        ) {
                            matched.push(node.clone());
                        }
                    }
                }
                if !found {
                    self.fail(format_args!("Node {pattern} not found"));
                }
            }
            view.nodes = matched;
        }
        if self.options.json {
            return crate::emit(&ecosystem::power_json(
                &view,
                &cluster.name,
                &["show", "power"],
            ));
        }
        if self.answers_programs() {
            return crate::emit(&ecosystem::power_compact(&view));
        }
        crate::emit(&ecosystem::format_power(&view, self.options.oneliner));
    }

    fn show_jobs(&mut self, id: Option<&str>) {
        let Ok(sel) = id.map(grammar::job_sel).transpose() else {
            return self.fail("scontrol_print_job error: Invalid job id specified");
        };
        let filter = JobFilter {
            jobs: sel.iter().cloned().collect(),
            ..JobFilter::default()
        };
        let call = "slurm_load_jobs";
        let Some(view) = self.ask(call, |c| c.jobs(filter)) else {
            return;
        };
        let Some(config) = self.ask(call, Controller::config) else {
            return;
        };
        let people = People::default();
        let facts = Facts {
            view: &view,
            config: Some(&config),
            people: &people,
        };
        // A task asked for by its own id is shown under it, not folded into the array.
        let fold = sel.as_ref().is_none_or(|s| {
            let mut jobs = view.jobs.iter();
            jobs.any(|j| j.array.is_some_and(|a| a.base == s.job))
        });
        let programs = self.answers_programs();
        let rows = facts::rows(&view.jobs, fold && !programs);
        if self.options.json {
            crate::emit(&jobjson::document(&[(rows, facts)], &["show"]));
        } else if programs && !rows.is_empty() {
            let Some(nodes) = self.ask(call, |c| agent::nodes_for_shares(c, &view)) else {
                return;
            };
            for row in &rows {
                let job = |j: &mut Json| agent::job(j, row.job, &facts, nodes.as_ref());
                crate::emit(&Json::compact(job));
            }
        } else if !rows.is_empty() {
            // Only the nodes know what a running job does with its GPUs.
            let holds = |j: &Arc<Job>| {
                let mut held = j.alloc.iter().flat_map(|a| &a.nodes);
                j.state == JobState::Running && held.any(|n| !n.devices.is_empty())
            };
            let cluster = if view.jobs.iter().any(holds) {
                self.ask(call, Controller::cluster)
            } else {
                None
            };
            let details = self.options.details;
            let each = rows.iter().map(|r| {
                let mut record = show::job(r, &facts, details);
                record.extend(cluster.as_ref().and_then(|c| show::gpu_line(r.job, c)));
                record
            });
            self.records(&each.collect::<Vec<_>>());
        } else if sel.is_some() {
            self.fail("slurm_load_jobs error: Invalid job id specified");
        } else if !programs {
            crate::emit("No jobs in the system\n");
        }
    }

    fn show_nodes(&mut self, names: Option<&str>) {
        let Some(view) = self.ask("slurm_load_node", Controller::cluster) else {
            return;
        };
        let mut chosen: Vec<&NodeView> = Vec::new();
        match names {
            None => chosen.extend(&view.nodes),
            Some(names) => {
                let patterns = match crate::glob::nodes(names) {
                    Ok(patterns) => patterns,
                    Err(why) => return self.fail(why),
                };
                for name in patterns {
                    let mut found = false;
                    for node in view
                        .nodes
                        .iter()
                        .filter(|n| crate::glob::matches(&name, &n.config.name, false))
                    {
                        found = true;
                        if !chosen.iter().any(|n| n.node == node.node) {
                            chosen.push(node);
                        }
                    }
                    if !found {
                        self.fail(format_args!("Node {name} not found"));
                    }
                }
            }
        }
        let all = self.options.all;
        let partitions = |node: &NodeView| {
            let theirs = view
                .partitions
                .iter()
                .filter(|p| p.nodes.contains(&node.config.name) && (all || !nodes::closed(p)));
            theirs.map(|p| p.name.as_str()).collect::<Vec<_>>()
        };
        let people = People::default();
        if self.answers_programs() {
            for node in &chosen {
                crate::emit(&Json::compact(|j| {
                    agent::node(j, node, &view, &partitions(node));
                }));
            }
        } else if self.options.json {
            let text = Json::document(|j| {
                j.arr("nodes", |j| {
                    for node in &chosen {
                        j.obj("", |j| {
                            show::node_json(j, node, &view, &partitions(node), &people);
                        });
                    }
                });
                j.num("last_update", Num::from(Some(view.now.secs())));
                j.trailer(&["show"], &view.name);
            });
            crate::emit(&text);
        } else {
            let details = self.options.details;
            let each = chosen
                .iter()
                .map(|n| show::node(n, &view, &partitions(n), details, &people));
            self.records(&each.collect::<Vec<_>>());
        }
    }

    fn show_partitions(&mut self, name: Option<&str>) {
        let call = "slurm_load_partitions";
        let Some(view) = self.ask(call, Controller::cluster) else {
            return;
        };
        let all = self.options.all;
        let filters = match crate::glob::list(name) {
            Ok(names) => names,
            Err(why) => return self.fail(why),
        };
        let chosen: Vec<_> = view
            .partitions
            .iter()
            .filter(|p| all || !nodes::closed(p))
            .filter(|p| name.is_none() || crate::glob::any(&filters, &p.name))
            .collect();
        let people = People::default();
        if self.answers_programs() {
            for p in &chosen {
                crate::emit(&Json::compact(|j| partition_line(j, p)));
            }
            if let (true, Some(name)) = (chosen.is_empty(), name) {
                self.fail(format_args!("Partition {name} not found"));
            }
        } else if self.options.json {
            let text = Json::document(|j| {
                j.arr("partitions", |j| {
                    for p in &chosen {
                        j.obj("", |j| sinfo::partition_json(j, p, &view, &people));
                    }
                });
                j.num("last_update", Num::from(Some(view.now.secs())));
                j.trailer(&["show"], &view.name);
            });
            crate::emit(&text);
        } else if !chosen.is_empty() {
            let each = chosen.iter().map(|p| show::partition(p, &view, &people));
            self.records(&each.collect::<Vec<_>>());
        } else if let Some(name) = name {
            self.fail(format_args!("Partition {name} not found"));
        } else {
            crate::emit("No partitions in the system\n");
        }
    }

    fn show_steps(&mut self, id: Option<&str>) {
        // Steps, the configuration, host lists and scripts have only their text.
        agent::as_slurm();
        let missing = |id: &str| format!("Job step {id} not found");
        let mut wanted = None;
        let mut sel = None;
        if let Some(id) = id {
            let (job, step) = id.split_once('.').map_or((id, None), |(j, s)| (j, Some(s)));
            sel = grammar::job_sel(job).ok();
            wanted = step.map(|s| {
                let number = s.parse().map(StepId::Num).ok();
                number.or_else(|| (s == "batch").then_some(StepId::Batch))
            });
            if sel.is_none() || wanted == Some(None) {
                return self.fail(missing(id));
            }
        }
        let filter = JobFilter {
            jobs: sel.into_iter().collect(),
            ..JobFilter::default()
        };
        let call = "slurm_get_job_steps";
        let Some(view) = self.ask(call, |c| c.jobs(filter)) else {
            return;
        };
        let Some(config) = self.ask(call, Controller::config) else {
            return;
        };
        let people = People::default();
        let facts = Facts {
            view: &view,
            config: Some(&config),
            people: &people,
        };
        let live = |state| matches!(state, JobState::Running | JobState::Suspended);
        let mut records = Vec::new();
        for job in view.jobs.iter().filter(|j| live(j.state)) {
            for step in facts::steps(job, view.now) {
                if live(step.state) && wanted.flatten().is_none_or(|w| w == step.id) {
                    records.push(show::step(job, &step, &facts));
                }
            }
        }
        match id {
            Some(id) if records.is_empty() => self.fail(missing(id)),
            None if records.is_empty() => crate::emit("No job steps in the system\n"),
            _ => self.records(&records), // exhaustive-ok: Option<&str> when records is non-empty
        }
    }

    fn show_config(&mut self) {
        agent::as_slurm();
        let call = "slurm_load_ctl_conf";
        let ping = |c: &mut Controller| match c.ask(Query::Ping)? {
            Answer::Pong { host, started, .. } => Ok((host, started)),
            Answer::Jobs(_)
            | Answer::Queue(_)
            | Answer::Cluster(_)
            | Answer::Config(_)
            | Answer::Stats(_)
            | Answer::History(_)
            | Answer::Script(_)
            | Answer::Explained(_)
            | Answer::News(_)
            | Answer::Scopes(_, _)
            | Answer::Accounts(_)
            | Answer::Priorities(_)
            | Answer::Report(_)
            | Answer::Accounting(_)
            | Answer::Bundle(_)
            | Answer::ConfigFile(_, _, _)
            | Answer::Crontab(_)
            | Answer::Triggers(_)
            | Answer::Ecosystem(_) => Err(CtlError::Unexpected),
        };
        let Some((host, started)) = self.ask(call, ping) else {
            return;
        };
        if let Some(config) = self.ask(call, Controller::config) {
            crate::emit(&show::config(&config, &host, started, text::now()));
        }
    }

    fn show_aliases(&mut self, filter: Option<&str>) {
        agent::as_slurm();
        let Some(view) = self.ask("slurm_load_node", Controller::cluster) else {
            return;
        };
        let patterns = match crate::glob::list(filter) {
            Ok(list) => list,
            Err(why) => return self.fail(why),
        };
        let mut names: Vec<&str> = view
            .nodes
            .iter()
            .map(|n| n.config.name.as_str())
            .filter(|name| filter.is_none() || crate::glob::any(&patterns, name))
            .collect();
        names.sort_unstable();
        names.dedup();
        if names.is_empty() {
            crate::emit("\n");
        } else {
            crate::emit(&format!("{}\n", names.join(" ")));
        }
    }

    /// `show hostnames|hostlist|hostlistsorted`; a list may be a file of names.
    fn show_hosts(&mut self, form: &str, value: Option<&str>) {
        agent::as_slurm();
        let from_env = || std::env::var("SLURM_NODELIST").ok();
        let value = match value {
            Some(v) => Some(v.to_owned()),
            None if form == "hostnames" => from_env(),
            None => None,
        };
        let mut list = value.unwrap_or_default();
        if list.contains('/') {
            match std::fs::read_to_string(&list) {
                Ok(file) => list = file.split_whitespace().collect::<Vec<_>>().join(","),
                Err(e) => return self.fail(format_args!("scontrol: error: {list}: {e}")),
            }
        }
        if list.is_empty() {
            // Slurm calls this a success.
            eprintln!("scontrol: error: host list is empty");
            return;
        }
        let Some(mut names) = hostlist::patterns(&list, 1 << 20, false) else {
            return self.fail(format_args!("scontrol: error: invalid host list: {list}"));
        };
        if crate::glob::magic(&list) {
            let Some(view) = self.ask("slurm_load_node", Controller::cluster) else {
                return;
            };
            let inventory: Vec<_> = view.nodes.iter().map(|n| n.config.name.as_str()).collect();
            names = match crate::glob::resolve(&names, &inventory) {
                Ok(names) => names,
                Err(why) => return self.fail(why),
            };
        }
        let out = match form {
            "hostnames" => names.join("\n"),
            "hostlist" => text::ranges_in_order(&names),
            _ => text::node_list(&names),
        };
        crate::emit(&format!("{out}\n"));
    }

    pub(super) fn ping(&mut self) {
        // Whether it is there now is just what is asked.
        let answer = self.target.try_connect();
        let answer = answer.and_then(|mut c| c.ask(Query::Ping));
        if self.answers_programs() {
            self.acted = true;
            match answer {
                Ok(Answer::Pong { .. }) | Err(CtlError::Refused(_)) => {}
                Ok(_) => self.lost("scontrol", &CtlError::Unexpected),
                Err(why) => self.lost("scontrol", &why),
            }
            return;
        }
        let (host, state) = match answer {
            Ok(Answer::Pong { host, .. }) => (host, "UP"),
            // It is there, it just does not answer everybody.
            Err(CtlError::Refused(_)) => (launch::hostname(), "UP"),
            _ => {
                self.status = 1;
                (launch::hostname(), "DOWN")
            }
        };
        crate::emit(&format!("Slurmctld(primary) at {host} is {state}\n"));
        if state == "DOWN" && rustix::process::getuid().is_root() {
            let rule = "*".repeat(42);
            crate::emit(&format!(
                "{rule}\n** RESTORE SLURMCTLD DAEMON TO SERVICE **\n{rule}\n"
            ));
        }
    }

    fn write_config(&mut self, args: &[String]) {
        use std::os::unix::fs::OpenOptionsExt;
        if args.len() > 1 || args.first().is_some_and(String::is_empty) {
            return self.fail("usage: scontrol write config [file]");
        }
        let Some(Answer::ConfigFile(source, unified, contents)) =
            self.ask("write config", |c| match c.ask(Query::ExportConfig)? {
                file @ Answer::ConfigFile(..) => Ok(file),
                _ => Err(CtlError::Unexpected),
            })
        else {
            return;
        };
        let base = args.first().unwrap_or(&source);
        let stamp = text::now().0;
        let path = if unified {
            format!(
                "{}.{stamp}.toml",
                base.strip_suffix(".toml").unwrap_or(base)
            )
        } else {
            format!("{base}.{stamp}")
        };
        let mut options = std::fs::OpenOptions::new();
        let mut file = match options.write(true).create_new(true).mode(0o600).open(&path) {
            Ok(f) => f,
            Err(e) => return self.fail(format_args!("scontrol: error: {path}: {e}")),
        };
        if let Err(e) = file
            .write_all(contents.as_bytes())
            .and_then(|()| file.sync_all())
        {
            return self.fail(format_args!(
                "scontrol: incomplete configuration {path}: {e}"
            ));
        }
        crate::emit(&format!("Configuration data saved to {path}\n"));
    }

    pub(super) fn write_script(&mut self, words: &[String]) {
        let few = "too few arguments for keyword:write";
        let Some((what, rest)) = words.split_first() else {
            return self.fail(few);
        };
        if what.len() >= 3 && "config".starts_with(&what.to_ascii_lowercase()) {
            return self.write_config(rest);
        }
        if what.len() < 5 || !"batch_script".starts_with(&what.to_ascii_lowercase()) {
            return self.fail(format_args!("invalid entity:{what} for keyword:write"));
        }
        agent::as_slurm();
        let Some(id) = rest.first() else {
            return self.fail(few);
        };
        let missing = "job script retrieval failed: Invalid job id specified";
        let Ok(sel) = grammar::job_sel(id) else {
            return self.fail(missing);
        };
        let call = "job script retrieval failed";
        // A task of an array has an id of its own.
        let job = if sel.tasks.is_none() {
            sel.job
        } else {
            let filter = JobFilter {
                jobs: vec![sel],
                ..JobFilter::default()
            };
            let Some(view) = self.ask(call, |c| c.jobs(filter)) else {
                return;
            };
            match view.jobs.first() {
                Some(job) => job.id,
                None => return self.fail(missing),
            }
        };
        let Some(script) = self.ask(call, |c| c.script(job)) else {
            return;
        };
        let Some(script) = script else {
            return self.fail(missing);
        };
        let file = rest
            .get(1)
            .cloned()
            .unwrap_or_else(|| format!("slurm-{id}.sh"));
        if file == "-" {
            // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort stdout write for '-'; preserves exit behavior on closed pipe
            let _ = std::io::stdout().write_all(&script);
        } else if let Err(e) = std::fs::write(&file, &script) {
            self.fail(format_args!("scontrol: error: {file}: {e}"));
        } else {
            crate::emit(&format!("batch script for job {id} written to {file}\n"));
        }
    }
}

/// One partition, for a program.
fn partition_line(j: &mut Json, partition: &PartitionConfig) {
    j.str("schema", agent::SCHEMA);
    j.str("partition", &partition.name);
    j.str("state", show::state_name(partition.state));
    j.str("nodes", &text::node_list(&partition.nodes));
    if partition.default {
        j.raw("default", true);
    }
    if !partition.max_time.is_unlimited() {
        j.raw("max_time_s", partition.max_time.secs());
    }
    if partition.require_scope {
        j.raw("require_scope", true);
    }
}

/// A licence as `--json` writes it, with the names Slurm gives the figures.
pub(crate) fn license(j: &mut Json, l: &LicenseView) {
    j.str("LicenseName", &l.name);
    j.raw("Total", l.total);
    j.raw("Used", l.used);
    j.raw("Free", l.total.saturating_sub(l.used));
    j.raw("Remote", false);
    j.raw("Reserved", l.reserved);
}

fn load_ecosystem(c: &mut Controller) -> Result<purr_core::view::EcosystemView, CtlError> {
    match c.ask(Query::Ecosystem)? {
        Answer::Ecosystem(view) => Ok(*view),
        Answer::Jobs(_)
        | Answer::Queue(_)
        | Answer::Cluster(_)
        | Answer::Config(_)
        | Answer::Stats(_)
        | Answer::History(_)
        | Answer::Script(_)
        | Answer::Pong { .. }
        | Answer::Explained(_)
        | Answer::News(_)
        | Answer::Scopes(_, _)
        | Answer::Accounts(_)
        | Answer::Priorities(_)
        | Answer::Report(_)
        | Answer::Accounting(_)
        | Answer::Bundle(_)
        | Answer::ConfigFile(_, _, _)
        | Answer::Crontab(_)
        | Answer::Triggers(_) => Err(CtlError::Unexpected),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launch::{Cmd, Key, Settings, Source, read_args, read_env};
    use crate::opts::Order;
    use crate::sreport::Unit;
    use crate::sreport::wckey::{WckeyReportKind, render_live_wckey_report};
    use purr_core::ids::JobId;
    use purr_core::machine::burst_buffer::{BbClaim, BbPhase};
    use purr_core::machine::ecosystem::{BurstBufferPoolStatus, WckeyRow};
    use purr_core::view::EcosystemView;

    #[test]
    fn cli_live_wckey_bbstat_sreport_wired() -> Result<(), Box<dyn std::error::Error>> {
        let env_given = read_env(Cmd::Sbatch, |name| match name {
            "SLURM_WCKEY" => Some("from-slurm-env".to_owned()),
            "SBATCH_WCKEY" => Some("from-sbatch-env".to_owned()),
            _ => None,
        });
        assert!(env_given.contains(&(Key::Wckey, Some("from-slurm-env".to_owned()))));
        assert!(env_given.contains(&(Key::Wckey, Some("from-sbatch-env".to_owned()))));

        let args = ["--wckey=proj-alpha", "--bb=capacity=4G", "--wrap=true"].map(str::to_owned);
        let (given, _) = read_args(Cmd::Sbatch, Order::OptionsFirst, args)
            .map_err(|h| format!("parse halted with {}", h.0))?;
        let mut set = Settings::default();
        set.apply_all(Cmd::Sbatch, Source::Cli, &given)
            .map_err(|h| format!("apply halted with {}", h.0))?;
        assert_eq!(set.wckey.as_deref(), Some("proj-alpha"));
        assert_eq!(set.burst_buffer.as_deref(), Some("capacity=4G"));
        assert_eq!(
            set.vars.get("SLURM_WCKEY").map(String::as_str),
            Some("proj-alpha")
        );
        assert_eq!(
            set.vars.get("SLURM_BURST_BUFFER").map(String::as_str),
            Some("capacity=4G")
        );
        assert!(!set.ignored.contains(&"wckey"));

        let mut eco = EcosystemView::default();
        eco.burst_buffers.pools.push(BurstBufferPoolStatus {
            name: "default".to_owned(),
            total_gib: 1024,
            used_gib: 0,
            free_gib: 1024,
        });
        eco.recent_bb.push(BbClaim {
            job: JobId(7),
            pool: "default".to_owned(),
            gib: 4,
            phase: BbPhase::Released,
        });
        let mut view = eco.burst_buffers.clone();
        view.claims.extend(eco.recent_bb.clone());
        let formatted = ecosystem::format_bbstat(&view, false);
        assert!(formatted.contains("Name=default"));
        assert!(formatted.contains("JobId=7"));
        assert!(formatted.contains("State=Released"));

        eco.wckeys.push(WckeyRow {
            user: "alice".to_owned(),
            name: "proj-alpha".to_owned(),
            is_default: false,
            jobs: 1,
            cpu_secs: 60,
        });
        let report = render_live_wckey_report(
            &eco,
            &[],
            "e2e",
            WckeyReportKind::SizesByWckey,
            Unit::Minutes,
            false,
            Some(false),
        );
        assert_eq!(report, "e2e|proj-alpha|1|1\n");
        Ok(())
    }
}
