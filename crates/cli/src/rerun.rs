//! `purr rerun`: what a batch job was made of, and the same job again.

mod saved;
mod show;

#[cfg(test)]
mod tests;

use std::path::Path;
use std::sync::Arc;

use purr_conf::grammar;
use purr_core::job::Job;
use purr_core::msg::{JobSel, Reply};
use purr_core::outcome;
use purr_core::spec::{ArraySpec, JobKind, JobSpec, TaskRange};
use purr_core::view::{Answer, JobsView, Query};

use self::saved::Saved;
use crate::args::Args;
use crate::ctl::{self, Controller};
use crate::facts::{Facts, People};
use crate::json::Json;
use crate::launch::{self, Cmd};
use crate::{Stop, agent, multi, text};

const CMD: &str = "purr rerun";

const OPTIONS: &str = "clusters=M show? save=F verify: check-live: expect= help:h version:V";

const HELP: &str = "\
Usage: purr rerun [--show | --save FILE | --verify [--check-live]] [--expect SHA256] JOBID|FILE

Submits a batch job again as it was: the same script, arguments, options and environment.
With --show it prints what the job was made of instead, and with --save it keeps that in a
file that `purr rerun FILE` submits, also months later. Jobs submitted with `sbatch --bundle`
keep their script and environment as long as their records; of others this works while the
controller holds them. What only meant something then is left out: --dependency, --begin,
--key and --scope.

  -M, --clusters=NAME   of this cluster
      --show            print what the job was made of
      --verify          check the saved bytes and print the input manifest as JSON
      --check-live      also compare each selection with the current working tree
      --expect=SHA256    require a trusted full artifact digest before use
      --save=FILE       keep it in FILE, which holds the environment; only you may read it
";

/// What the job comes from.
enum Origin {
    Job(JobSel),
    File(String),
}

struct Options {
    from: Origin,
    clusters: Option<String>,
    show: bool,
    save: Option<String>,
    verify: bool,
    live: bool,
    expected: Option<String>,
}

fn parse(args: Vec<String>) -> Result<Options, Stop> {
    let args = Args::command(CMD, OPTIONS, HELP, args, &[])?;
    let fail = |m: &str| Stop::error(CMD, m.to_owned());
    let [word] = &args.operands[..] else {
        return Err(fail("a job id or a saved job is needed"));
    };
    let from = match grammar::job_sel(word) {
        Ok(sel)
            if sel
                .tasks
                .as_ref()
                .is_none_or(|t| matches!(t[..], [r] if r.first == r.last)) =>
        {
            Origin::Job(sel)
        }
        Ok(_) => return Err(fail("one job, or one task of an array, at a time")),
        Err(_) => Origin::File(word.clone()),
    };
    let save = args.get("save").map(str::to_owned);
    let show = args.has("show");
    let verify = args.has("verify");
    let live = args.has("check-live");
    if [verify, show, save.is_some()]
        .into_iter()
        .filter(|v| *v)
        .count()
        > 1
    {
        return Err(fail("use only one of --show, --save or --verify"));
    }
    if live && !verify {
        return Err(fail("--check-live requires --verify"));
    }
    let expected = args.get("expect").map(str::to_owned);
    if expected.as_ref().is_some_and(|v| {
        v.len() != 64
            || !v
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    }) {
        return Err(fail("--expect requires a lower-case SHA-256 digest"));
    }
    Ok(Options {
        from,
        clusters: args.get("clusters").map(str::to_owned),
        show,
        save,
        verify,
        live,
        expected,
    })
}

/// The job among those that the id stands for, and the task of an array that was meant.
fn chosen<'a>(jobs: &'a [Arc<Job>], sel: &JobSel) -> Option<(&'a Arc<Job>, Option<u32>)> {
    let job = jobs.iter().min_by_key(|j| j.id)?;
    // `12` is the whole array, `12_3` or the id of a task just that one.
    let whole = sel.tasks.is_none() && job.array.is_none_or(|a| a.base == sel.job);
    let task = job.array.filter(|_| !whole).map(|a| a.task);
    Some((job, task))
}

/// The controller's own words where it has some.
fn reason(e: ctl::CtlError) -> String {
    let said = match &e {
        ctl::CtlError::Refused(why) => ctl::detail(why).map(str::to_owned),
        _ => None,
    };
    said.unwrap_or_else(|| e.to_string())
}

/// Puts together what a job of this cluster was made of.
fn of_job(controller: &mut Controller, sel: &JobSel) -> Result<Saved, String> {
    let view: JobsView = controller.look_up(vec![sel.clone()]).map_err(reason)?;
    let (job, task) = chosen(&view.jobs, sel).ok_or("Invalid job id specified")?;
    let id = job.id;
    if job.spec.kind != JobKind::Batch {
        return Err(format!(
            "job {id} was not a batch job: what `srun` and `salloc` ran is not kept"
        ));
    }
    let bundle = match controller.ask(Query::Bundle(id)).map_err(reason)? {
        Answer::Bundle(bundle) => *bundle,
        _ => return Err("Unexpected message received".to_owned()),
    };
    let script = bundle
        .script
        .ok_or_else(|| format!("job {id} has no script"))?;
    let people = People::default();
    let facts = Facts {
        view: &view,
        config: None,
        people: &people,
    };
    let names = &view.names.nodes;
    let nodes = job.alloc.iter().flat_map(|a| &a.nodes);
    let nodes = nodes.filter_map(|n| names.get(n.node.idx()).cloned());
    let mut spec = (*job.spec).clone();
    if spec
        .labels
        .iter()
        .any(|l| l.0 == purr_core::spec::BUNDLE_LABEL)
    {
        if let [part] = job.parts.as_slice()
            && let Some(name) = view.names.partitions.get(part.idx())
        {
            spec.partitions = vec![name.clone()];
        }
        spec.limit = Some(job.limit);
    }
    Ok(Saved {
        job: id,
        task,
        user: people.user(job.spec.cred.uid).to_string(),
        submitted: job.submit,
        started: job.start,
        ended: job.end,
        state: job.state.name().to_owned(),
        nodes: nodes.collect(),
        held: job
            .alloc
            .as_ref()
            .map(|a| facts.held(a).listing(true, false))
            .unwrap_or_default(),
        machines: job.machines.iter().map(|m| (**m).clone()).collect(),
        spec,
        script,
        env: bundle.env,
    })
}

/// The request for the job again, and what of the old one was left out.
fn again(saved: &Saved, line: String) -> (JobSpec, Vec<&'static str>) {
    let mut spec = saved.spec.clone();
    let mut left = Vec::new();
    let mut leave = |out: bool, what| {
        if out {
            left.push(what);
        }
    };
    // What was about other jobs and times of then.
    leave(spec.dependency.take().is_some(), "--dependency");
    leave(spec.begin.take().is_some(), "--begin");
    leave(spec.res.reservation.take().is_some(), "--reservation");
    leave(spec.scope.take().is_some(), "--scope");
    leave(spec.key.take().is_some(), "--key");
    leave(spec.group.take().is_some(), "group membership");
    leave(spec.service.take().is_some(), "service membership");
    leave(spec.dispatch.take().is_some(), "federated identity");
    if spec
        .res
        .extras
        .as_ref()
        .is_some_and(|e| e.learned_watts != 0)
    {
        spec.res.set_extras(|e| e.learned_watts = 0);
    }
    spec.tied = false;
    if let Some(task) = saved.task {
        let (first, last, step) = (task, task, 1);
        spec.array = Some(ArraySpec {
            ranges: vec![TaskRange { first, last, step }],
            max_running: None,
        });
    }
    spec.labels.retain(|l| {
        l.0 != "rerun"
            && l.0 != purr_core::sizing::RECEIPT
            && l.0 != purr_core::sizing::REQUEST
            && l.0 != purr_net::bundle::PROGRAM
            && l.0 != purr_net::bundle::BRANCH
    });
    // What the job found then is not what this one will.
    outcome::forget(&mut spec.labels);
    spec.labels
        .push(("rerun".to_owned(), saved.job.to_string()));
    spec.submit_line = line;
    spec.submit_host = launch::hostname();
    (spec, left)
}

/// Says if the directory has another commit checked out than the job ran with.
fn drifted(spec: &JobSpec) {
    let Some((_, then)) = spec.labels.iter().find(|l| l.0 == "commit") else {
        return;
    };
    if let Some(now) = agent::head(Path::new(&spec.cwd))
        && now != *then
    {
        let (cwd, then, now) = (
            text::safe(&spec.cwd),
            then.get(..12).unwrap_or(then),
            now.get(..12).unwrap_or(&now),
        );
        eprintln!("{CMD}: note: {cwd} is at commit {now} now; the job ran at {then}");
    }
}

fn submit(controller: &mut Controller, saved: &Saved) -> Result<i32, String> {
    let (spec, left) = again(saved, format!("purr rerun {}", saved.job));
    if !left.is_empty() {
        let left = left.join(", ");
        eprintln!("{CMD}: note: left out, as it was about then: {left}");
    }
    if !spec.labels.iter().any(|l| l.0 == purr_net::bundle::LABEL) {
        drifted(&spec);
    }
    let sent = launch::try_submit(
        Cmd::Sbatch,
        controller,
        &spec,
        Some(&saved.script),
        &saved.env,
        false,
    );
    let reply = sent.map_err(|f| match f.detail {
        Some(detail) => format!("{}\n{CMD}: error: {detail}", f.why),
        None => f.why,
    })?;
    let Reply::Submitted { job, .. } = reply else {
        return Err("Unexpected message received".to_owned());
    };
    let out = if agent::speaks() {
        Json::compact(|j| {
            j.str("schema", agent::SCHEMA);
            j.raw("job", job);
        })
    } else {
        format!("Submitted batch job {job}\n")
    };
    crate::emit(&out);
    Ok(0)
}

fn rerun(options: &Options) -> Result<i32, String> {
    let connect = || -> Result<Controller, String> {
        let target = multi::single(CMD, options.clusters.as_deref());
        // It has said why.
        let target = target.map_err(|_| String::new())?;
        target.connect().map_err(|e| e.to_string())
    };
    let (saved, digest) = match &options.from {
        Origin::Job(sel) => {
            let saved = of_job(&mut connect()?, sel)?;
            let digest = purr_net::bundle::digest(&saved.encode()?);
            if options
                .expected
                .as_ref()
                .is_some_and(|want| *want != digest)
            {
                return Err("the retained job differs from --expect".into());
            }
            (saved, digest)
        }
        Origin::File(path) => {
            Saved::read(Path::new(path), options.verify, options.expected.as_deref())?
        }
    };
    let inputs = purr_net::bundle::checked(&saved.spec, &saved.script)?;
    if options.verify {
        if options.live {
            let entries = inputs.as_ref().ok_or("this job has no pinned inputs")?;
            let selections = entries
                .iter()
                .filter(|i| i.selected)
                .map(|i| (i.kind, i.path.clone()))
                .collect::<Vec<_>>();
            let current = crate::provenance::capture(&saved.spec.cwd, &selections)?;
            if current != *entries {
                return Err("the selected files have changed since capture".into());
            }
        }
        crate::emit(&show::manifest(
            &saved,
            &digest,
            inputs.as_deref().unwrap_or_default(),
        ));
        return Ok(0);
    }
    if options.show {
        crate::emit(&show::words(&saved));
        return Ok(0);
    }
    if let Some(file) = &options.save {
        saved.write(Path::new(file))?;
        crate::emit(&format!(
            "job {} saved to {}\n",
            saved.job,
            text::safe(file)
        ));
        return Ok(0);
    }
    submit(&mut connect()?, &saved)
}

/// Runs the command and returns its exit status.
pub fn run(args: Vec<String>) -> i32 {
    let options = match parse(args) {
        Ok(options) => options,
        Err(stop) => return stop.report(),
    };
    match rerun(&options) {
        Ok(status) => status,
        Err(why) => {
            // An empty one has been said already.
            if !why.is_empty() {
                crate::complain!(CMD, "{why}");
            }
            1
        }
    }
}
