//! `purr stacks`: where every process of a job stands, over all its nodes. The looking is done
//! by a step of the job on each node, so that it runs as the job's user; this command starts
//! that step and lists what it says.

mod collect;
mod report;
mod show;

#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::process::{Command, Stdio};
use std::sync::Arc;

use purr_conf::grammar;
use purr_core::hostlist;
use purr_core::job::{Job, JobState};
use purr_core::msg::JobSel;

use self::report::{Process, Record};
use crate::args::Args;
use crate::json::Json;
use crate::{Stop, agent, multi, text};

const CMD: &str = "purr stacks";

const OPTIONS: &str = "clusters=M collect? json? help:h version:V";

const HELP: &str = "\
Usage: purr stacks [--json] JOBID

Says where every process of a running job stands: its state, the function in the kernel that it
waits in, its command line and, for Python programs on nodes with py-spy, the Python stack.
Processes that stand at the same place are listed together, those of all nodes of the job.
Nothing is paused or stopped. It runs as a step of the job, called `stacks`, and so sees what
the job's user may see.

  -M, --clusters=NAME   of this cluster
      --json            JSON
";

/// What would change where the output of the step goes or how its lines arrive.
const OUTPUT_VARS: [&str; 5] = [
    "SLURM_LABELIO",
    "SLURM_UNBUFFEREDIO",
    "SLURM_STDINMODE",
    "SLURM_STDOUTMODE",
    "SLURM_STDERRMODE",
];

struct Options {
    job: Option<JobSel>,
    clusters: Option<String>,
    collect: bool,
    json: bool,
}

fn parse(args: Vec<String>) -> Result<Options, Stop> {
    let args = Args::command(CMD, OPTIONS, HELP, args, &[])?;
    let fail = |m: String| Stop::error(CMD, m);
    let collect = args.has("collect");
    let job = match &args.operands[..] {
        [] if collect => None,
        [word] => {
            let sel = grammar::job_sel(word);
            Some(sel.map_err(|_| fail(format!("Invalid job id: {word}")))?)
        }
        _ => return Err(fail("one job id is needed".to_owned())),
    };
    Ok(Options {
        job,
        clusters: args.get("clusters").map(str::to_owned),
        collect,
        json: args.has("json"),
    })
}

/// The job to look at, among those that the id stands for.
fn chosen(jobs: &[Arc<Job>]) -> Result<&Arc<Job>, String> {
    let runs = |j: &&Arc<Job>| j.state == JobState::Running && !j.is_completing();
    let running: Vec<&Arc<Job>> = jobs.iter().filter(runs).collect();
    match (&running[..], jobs) {
        ([one], _) => Ok(one),
        ([first, ..], _) => {
            let example = first.array.map_or_else(
                || first.id.to_string(),
                |a| format!("{}_{}", a.base, a.task),
            );
            Err(format!(
                "several tasks of it are running; name one, such as {example}"
            ))
        }
        ([], [job, ..]) => {
            let id = job.id;
            Err(match job.state {
                JobState::Suspended => format!(
                    "job {id} is suspended: its processes are frozen, and nothing can look at \
                     them from inside the job"
                ),
                _ if job.is_completing() => format!("job {id} is ending"),
                _ => format!("job {id} is not running"),
            })
        }
        ([], []) => Err("Invalid job id specified".to_owned()),
    }
}

/// Runs the part that looks as a step on every node of the job, and gives what it printed.
fn look(job: &Job, nodes: usize, clusters: Option<&str>) -> Result<String, String> {
    let me = std::env::current_exe().map_err(|e| format!("cannot find this program: {e}"))?;
    let mut srun = Command::new(&me);
    srun.args(["srun", "--overlap", "--immediate", "--quiet", "--time=2"]);
    srun.args(["--job-name=stacks", "--ntasks-per-node=1"]);
    srun.arg(format!("--jobid={}", job.id));
    srun.arg(format!("--nodes={nodes}"));
    srun.arg(format!("--ntasks={nodes}"));
    if let Some(cluster) = clusters {
        srun.arg(format!("--clusters={cluster}"));
    }
    srun.arg("--").arg(&me).args(["stacks", "--collect"]);
    for name in OUTPUT_VARS {
        srun.env_remove(name);
    }
    let out = srun.stdin(Stdio::null()).stderr(Stdio::inherit()).output();
    let out = out.map_err(|e| format!("cannot run srun: {e}"))?;
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// What the lines say: the processes by node, and the nodes that answered.
fn read(said: &str) -> (Vec<(String, Process)>, BTreeSet<String>) {
    let mut processes = Vec::new();
    let mut answered = BTreeSet::new();
    for record in said.lines().filter_map(Record::read) {
        answered.insert(record.node.clone());
        processes.extend(record.process.map(|p| (record.node, p)));
    }
    (processes, answered)
}

fn stacks(options: &Options, sel: &JobSel) -> Result<i32, String> {
    let target = multi::single(CMD, options.clusters.as_deref());
    // It has said why.
    let Ok(target) = target else {
        return Ok(1);
    };
    let mut controller = target.connect().map_err(|e| e.to_string())?;
    let view = controller.look_up(vec![sel.clone()]);
    let view = view.map_err(|e| e.to_string())?;
    let job = chosen(&view.jobs)?;
    let names = &view.names.nodes;
    let nodes: Vec<&String> = job
        .alloc
        .iter()
        .flat_map(|a| &a.nodes)
        .filter_map(|n| names.get(n.node.idx()))
        .collect();
    let said = look(job, nodes.len(), options.clusters.as_deref())?;
    let (processes, answered) = read(&said);
    if answered.is_empty() {
        return Err(format!("no node of job {} could look at it", job.id));
    }
    let silent: Vec<String> = nodes
        .iter()
        .filter(|n| !answered.contains(**n))
        .map(|n| (*n).clone())
        .collect();
    let groups = show::groups(&processes);
    let compact = agent::on() && !options.json;
    let out = if options.json || compact {
        Json::shaped(compact, |j| {
            j.raw("job_id", job.id);
            j.str("name", &job.spec.name);
            j.strs("nodes", &nodes);
            j.strs("silent_nodes", &silent);
            j.arr("groups", |j| {
                for group in &groups {
                    j.obj("", |j| show::group_json(j, group));
                }
            });
        })
    } else {
        let list = hostlist::compress(&nodes);
        let head = format!("job {} ({}) on {list}", job.id, text::safe(&job.spec.name));
        show::words(&head, &groups, &silent)
    };
    crate::emit(&out);
    Ok(i32::from(!silent.is_empty()))
}

/// Runs the command and returns its exit status.
pub fn run(args: Vec<String>) -> i32 {
    let options = match parse(args) {
        Ok(options) => options,
        Err(stop) => return stop.report(),
    };
    if options.collect {
        return collect::run();
    }
    if options.json {
        agent::as_slurm();
    }
    let Some(sel) = &options.job else {
        return 1;
    };
    match stacks(&options, sel) {
        Ok(status) => status,
        Err(why) => {
            crate::complain!(CMD, "{why}");
            1
        }
    }
}
