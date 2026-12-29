//! One durable home decision and at most one receiving site per logical job.

mod placement;
mod stage;

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use purr_core::federation::{Action, Dispatch, Policy, Record, Route, valid};
use purr_core::msg::{Reply, Request};
use purr_core::spec::{Constraint, JobSpec, Stdio};
use purr_net::federation::fingerprint;
use purr_net::sites::Site;

use crate::args::Args;
use crate::ctl::{self, Controller, Target};
use crate::json::Json;
use crate::launch::Cmd;
use crate::{Stop, agent, sbatch};

const HELP:&str = "\
Usage: purr federation submit --key ID [--fabric TAG] [--dataset TAG [--stage FILE]] -- SBATCH_ARGS...
       purr federation show ID
       purr federation queue
       purr federation sites
       purr federation cancel ID

Queue a single batch job with an enduring per-user key. Site tags are node
features fabric_TAG and data_TAG. A staged file is available as PURR_STAGED_INPUT.
The default export is NIL. A retry keeps its first site. See docs/federation.md.
";

struct Queue {
    policy: Policy,
    sites: BTreeMap<String, Target>,
    hints: Vec<Site>,
    received: Instant,
}

fn action(ctl: &mut Controller, operation: Action) -> Result<Reply, String> {
    let request = Request::Federation(Box::new(operation));
    match ctl.request(request).map_err(|e| e.to_string())? {
        Reply::Refused(e) => Err(ctl::detail(&e).unwrap_or(e.reason()).to_owned()),
        other => Ok(other),
    }
}

fn records(ctl: &mut Controller, operation: Action) -> Result<Vec<Record>, String> {
    match action(ctl, operation)? {
        Reply::Federation(items) => Ok(items),
        Reply::Submitted { .. }
        | Reply::Refused(_)
        | Reply::Estimate { .. }
        | Reply::Reserved(_)
        | Reply::Failed(_)
        | Reply::Event(_)
        | Reply::Accounted(_)
        | Reply::Undone { .. }
        | Reply::Service(_)
        | Reply::Sweep(_)
        | Reply::Dispatch(_)
        | Reply::Artifact(..)
        | Reply::TriggerSet(_) => Err("unexpected federation reply".into()),
    }
}

fn permit(ctl: &mut Controller, operation: Action) -> Result<Box<Dispatch>, String> {
    match action(ctl, operation)? {
        Reply::Dispatch(grant) => Ok(grant),
        Reply::Submitted { .. }
        | Reply::Refused(_)
        | Reply::Estimate { .. }
        | Reply::Reserved(_)
        | Reply::Failed(_)
        | Reply::Event(_)
        | Reply::Accounted(_)
        | Reply::Undone { .. }
        | Reply::Service(_)
        | Reply::Sweep(_)
        | Reply::Federation(_)
        | Reply::Artifact(..)
        | Reply::TriggerSet(_) => Err("the home did not authorize the dispatch".into()),
    }
}

fn show(row: &Record, uncertain: bool) {
    let route = &row.route;
    crate::emit(&Json::compact(|j| {
        j.str(
            "id",
            &format!("{}/{}/{}", route.federation, route.owner, route.key),
        );
        j.str("site", &route.site);
        if let Some(job) = row.job {
            j.raw("job", job);
        }
        let state = match (uncertain, row.state, row.cancelled) {
            (true, _, true) => "CANCEL_UNCONFIRMED",
            (true, _, false) => "UNREACHABLE",
            (_, Some(state), _) => state.name(),
            (_, None, true) => "CANCELLED",
            _ => "PINNED",
        };
        j.str("state", state);
        if let Some(tag) = &route.dataset {
            j.str("dataset", tag);
        }
        if let Some(tag) = &route.fabric {
            j.str("fabric", tag);
        }
        j.raw("staged", route.staged);
    }));
}

fn open(target: &Target) -> Result<Controller, String> {
    let mut ctl = target
        .federation()
        .map_err(|e| format!("{}: {e}", target.name))?;
    let stream = ctl.conn().stream();
    let timeout = Some(Duration::from_secs(8));
    stream
        .set_read_timeout(timeout)
        .and_then(|()| stream.set_write_timeout(timeout))
        .map_err(|e| e.to_string())?;
    ctl.entered().map_err(|e| e.to_string())?;
    Ok(ctl)
}

impl Queue {
    fn new() -> Result<Self, String> {
        if agent::scope().is_some() || std::env::var_os("SLURM_JWT").is_some() {
            return Err("federation requires an unconfined Unix login".into());
        }
        let view = open(&Target::own())?
            .directory(true)
            .map_err(|e| e.to_string())?;
        let received = Instant::now();
        let policy = view.policy;
        if !(2..=16).contains(&policy.sites.len())
            || !policy.sites.contains(&view.source)
            || !policy.sites.contains(&policy.home)
            || policy.sites.windows(2).any(|p| p[0] >= p[1])
            || !policy.sites.iter().all(|name| valid(name))
        {
            return Err("invalid federation directory".into());
        }
        let sites = ctl::federation_targets(view.source)?
            .into_iter()
            .filter(|s| policy.sites.contains(&s.name))
            .map(|s| (s.name.clone(), s))
            .collect();
        Ok(Self {
            policy,
            sites,
            hints: view.sites,
            received,
        })
    }

    fn connect(&self, name: &str) -> Result<Controller, String> {
        let site = self
            .sites
            .get(name)
            .ok_or_else(|| format!("no peer for {name}"))?;
        let mut ctl = open(site)?;
        self.identify(&mut ctl, name)?;
        Ok(ctl)
    }

    fn identify(&self, ctl: &mut Controller, name: &str) -> Result<(), String> {
        let view = ctl.directory(false).map_err(|e| format!("{name}: {e}"))?;
        if view.source != name || view.policy != self.policy {
            return Err(format!("site {name} disagrees about federation membership"));
        }
        Ok(())
    }

    fn list(&self, key: Option<&str>) -> Result<(), String> {
        let op = key.map_or(Action::Queue, |k| Action::Show(k.into()));
        let mut home = self.connect(&self.policy.home)?;
        let rows = records(&mut home, op.clone())?;
        if key.is_some() && rows.is_empty() {
            return Err("unknown federated job".into());
        }
        let mut remote = BTreeMap::new();
        let mut uncertain = false;
        for row in rows {
            let site = &row.route.site;
            if *site == self.policy.home {
                show(&row, false);
                continue;
            }
            let site_rows = remote.entry(site.clone()).or_insert_with(|| {
                self.connect(site)
                    .and_then(|mut c| records(&mut c, op.clone()))
            });
            let dest = site_rows
                .as_ref()
                .ok()
                .and_then(|items| items.iter().find(|r| r.route == row.route));
            let unknown = site_rows.is_err() || row.cancelled && !dest.is_some_and(|r| r.cancelled);
            uncertain |= unknown;
            if unknown {
                show(&row, true);
            } else {
                show(dest.unwrap_or(&row), false);
            }
        }
        if uncertain {
            Err("one or more destinations could not be confirmed".into())
        } else {
            Ok(())
        }
    }

    fn cancel(&self, key: &str) -> Result<(), String> {
        let mut home = self.connect(&self.policy.home)?;
        let grant = permit(
            &mut home,
            Action::Permit {
                key: key.to_owned(),
                cancel: true,
            },
        )?;
        let site = &grant.route.site;
        let pending = |error: String| {
            format!(
                "cancellation unconfirmed at {site}: {error}. Retry purr federation cancel {key}"
            )
        };
        let mut dest = self.connect(site).map_err(pending)?;
        let mut reply = records(&mut dest, Action::Fence((*grant).clone())).map_err(pending)?;
        let record = reply.pop().ok_or("missing cancellation acknowledgement")?;
        show(&record, false);
        Ok(())
    }
}

fn constrained(spec: &mut JobSpec, route: &Route) {
    let resources = &mut spec.res;
    let mut clauses = Vec::new();
    clauses.extend(resources.constraint.take());
    if let Some(tag) = &route.fabric {
        clauses.push(Constraint::Has(format!("fabric_{tag}")));
    }
    if let Some(tag) = &route.dataset
        && !route.staged
    {
        clauses.push(Constraint::Has(format!("data_{tag}")));
    }
    resources.constraint = match clauses.len() {
        0 => None,
        1 => clauses.pop(),
        _ => Some(Constraint::All(clauses)),
    };
}

impl Queue {
    fn submit(&self, mut job: sbatch::Job, args: &Args) -> Result<(), String> {
        if job.set.race_group.is_some() {
            return Err("federated jobs cannot use a local --race-group".into());
        }
        if job.set.clusters.is_some()
            || job.set.auto_mem.is_some()
            || job.set.size_hints
            || job.set.test_only
            || job.set.wait
            || job.spec.tied
            || job.spec.key.is_some()
            || job.spec.array.is_some()
            || job.spec.service.is_some()
            || job.spec.group.is_some()
            || job.spec.scope.is_some()
            || job.spec.requeue == Some(true)
            || job.spec.dependency.is_some()
            || job.spec.save_and_yield
        {
            return Err("expected one independent batch job without --clusters, --key, --scope, --wait, --requeue, --test-only or arrays".into());
        }
        job.spec.requeue = Some(false);
        let key = args
            .get("key")
            .filter(|k| valid(k))
            .ok_or("a permanent --key is required")?;
        let stage = args.get("stage");
        if stage.is_some()
            && job
                .spec
                .labels
                .iter()
                .any(|l| l.0 == purr_net::bundle::LABEL)
        {
            return Err("use pinned inputs or --stage, not both".into());
        }
        let mut route = Route {
            federation: self.policy.name.clone(),
            home: self.policy.home.clone(),
            owner: String::new(),
            key: key.to_owned(),
            site: String::new(),
            digest: [0; 32],
            dataset: args.get("dataset").map(str::to_owned),
            fabric: args.get("fabric").map(str::to_owned),
            staged: false,
        };
        if !route.dataset.as_deref().is_none_or(valid)
            || !route.fabric.as_deref().is_none_or(valid)
            || stage.is_some() && route.dataset.is_none()
        {
            return Err("expected a valid tag and --dataset with --stage".into());
        }
        let mut home = self.connect(&self.policy.home)?;
        let prior = records(&mut home, Action::Show(key.into()))?.pop();
        if let Some(previous) = &prior {
            if previous.cancelled {
                return Err("this key was cancelled and cannot be reused".into());
            }
            route.site.clone_from(&previous.route.site);
            route.staged = previous.route.staged;
        } else {
            // Ask only for placement. The user's script, staged data and
            // environment go exclusively to the selected site.
            for cold in [false, true] {
                if cold && stage.is_none() {
                    break;
                }
                route.staged = cold;
                let mut trial = job.spec.clone();
                trial.submit_line.clear();
                trial.script_path.clear();
                trial.argv.clear();
                trial.labels.clear();
                trial.comment = None;
                trial.submit_host.clear();
                trial.stdio = Stdio::default();
                constrained(&mut trial, &route);
                if let Some(winner) = self.discover(&trial, &route) {
                    route.site = winner;
                    break;
                }
            }
            if route.site.is_empty() {
                return Err(
                    "no reachable site offered the requested resources, fabric and data".into(),
                );
            }
        }
        constrained(&mut job.spec, &route);
        if route.staged {
            let path = stage.ok_or("this binding requires its original --stage input")?;
            job.script = stage::bundle(&job.script, path)?;
        }
        // Bind the permit to the selected site's concrete names. A later
        // inventory change cannot silently give an old key a new target.
        if Controller::needs_inventory(&job.spec) {
            self.connect(&route.site)?
                .resolve_submission(&mut job.spec)
                .map_err(|e| e.to_string())?;
        }
        route.digest = fingerprint(&job.spec, &job.script, &job.env)?;
        let grant = permit(&mut home, Action::Pin(route))?;
        let site = grant.route.site.clone();
        job.spec.dispatch = Some(grant);
        let mut dest = self
            .connect(&site)
            .map_err(|e| format!("bound to {site}: {e}. Retry the same key"))?;
        let reply = dest
            .submit(job.spec, Some(job.script), job.env, (false, true))
            .map_err(|e| format!("unconfirmed at {site}: {e}. Retry the same key"))?;
        match reply {
            Reply::Submitted { .. } => self.list(Some(key)),
            Reply::Refused(e) => Err(ctl::detail(&e).unwrap_or(e.reason()).to_owned()),
            Reply::Estimate { .. }
            | Reply::Reserved(_)
            | Reply::Failed(_)
            | Reply::Event(_)
            | Reply::Accounted(_)
            | Reply::Undone { .. }
            | Reply::Service(_)
            | Reply::Sweep(_)
            | Reply::Dispatch(_)
            | Reply::Federation(_)
            | Reply::Artifact(..)
            | Reply::TriggerSet(_) => Err("unexpected submission reply".into()),
        }
    }
}

fn go(args: Vec<String>) -> Result<(), String> {
    let Some((cmd, rest)) = args.split_first() else {
        crate::emit(HELP);
        return Ok(());
    };
    match (cmd.as_str(), rest) {
        ("--help" | "-h" | "help", _) => {
            crate::emit(HELP);
            Ok(())
        }
        ("queue", []) => Queue::new()?.list(None),
        ("sites", []) => {
            Queue::new()?.show_sites();
            Ok(())
        }
        ("show", [key]) => Queue::new()?.list(Some(key)),
        ("cancel", [key]) => Queue::new()?.cancel(key),
        ("submit", args) => {
            let split = args
                .iter()
                .position(|a| a == "--")
                .ok_or("separate federation options from sbatch arguments with --")?;
            let options = Args::read(
                "purr federation",
                "key= dataset= fabric= stage=",
                args[..split].to_vec(),
                &[],
            )
            .map_err(|e| match e {
                Stop::Fail(s) | Stop::Print(s) => s,
            })?;
            if !options.operands.is_empty() || args.len() == split + 1 {
                return Err(HELP.to_owned());
            }
            let mut batch = vec!["--export=NIL".to_owned()];
            batch.extend_from_slice(&args[split + 1..]);
            let job = sbatch::read(Cmd::Sbatch, &batch).map_err(|_| "invalid batch job")?;
            Queue::new()?.submit(job, &options)
        }
        _ => Err(HELP.to_owned()), // exhaustive-ok: string/slice command tuple
    }
}

/// Command entry for the federated batch queue.
#[must_use]
pub fn run(args: Vec<String>) -> i32 {
    match go(args) {
        Ok(()) => 0,
        Err(why) => {
            eprintln!("purr federation: {why}");
            1
        }
    }
}
