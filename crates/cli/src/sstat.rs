//! `sstat`: what the steps of running jobs use, as their nodes measure it when asked.

mod fields;
#[cfg(test)]
mod tests;

use purr_conf::grammar;
use purr_core::job::{Job, JobState, StepId};
use purr_core::msg::JobSel;
use purr_core::view::{JobFilter, JobsView};

use self::fields::{Field, Line, all_fields, field};
use crate::args::{Args, items};
use crate::ctl::{Controller, CtlError, Target};
use crate::facts::{Facts, People, Tres};
use crate::running::{self, Running};
use crate::table::pad;
use crate::{Stop, complain, text};

const OPTIONS: &str = "allsteps:a format=o fields= help:h helpformat:e jobs=j noconvert: \
noheader:n parsable:p parsable2:P pidformat:i usage: verbose:v version:V";

const HELP: &str = "\
Usage: sstat [options] -j job[.step],...
  -j, --jobs=list       the jobs or steps to look at; without a step the lowest numbered one
  -a, --allsteps        all running steps of the jobs
  -o, --format=list     these fields, each with an optional %width
  -i, --pidformat       the processes of each step: JobID, Nodelist and Pids
  -e, --helpformat      the fields there are
  -n, --noheader        without a line of headings
  -p, --parsable        separated by |, with one at the end
  -P, --parsable2       separated by |
      --noconvert       sizes in the unit that they are measured in
      --help, --usage   this text
  -V, --version         the version
";

const DEFAULT: &str = "JobID,AllocTRES,MaxVMSize,MaxVMSizeNode,MaxVMSizeTask,AveVMSize,MaxRSS,\
MaxRSSNode,MaxRSSTask,AveRSS,MaxPages,MaxPagesNode,MaxPagesTask,AvePages,MinCPU,MinCPUNode,\
MinCPUTask,AveCPU,NTasks,AveCPUFreq,ReqCPUFreqMin,ReqCPUFreqMax,ReqCPUFreqGov,ConsumedEnergy,\
MaxDiskRead,MaxDiskReadNode,MaxDiskReadTask,AveDiskRead,MaxDiskWrite,MaxDiskWriteNode,\
MaxDiskWriteTask,AveDiskWrite,TRESUsageInAve,TRESUsageInMax,TRESUsageInMaxNode,\
TRESUsageInMaxTask,TRESUsageInMin,TRESUsageInMinNode,TRESUsageInMinTask,TRESUsageInTot,\
TRESUsageOutAve,TRESUsageOutMax,TRESUsageOutMaxNode,TRESUsageOutMaxTask,TRESUsageOutMin,\
TRESUsageOutMinNode,TRESUsageOutMinTask,TRESUsageOutTot";

const PIDS: &str = "JobID,Nodelist,Pids";

/// Which step of a job is meant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Want {
    /// The lowest numbered step, or all of them with `-a`.
    Default,
    Step(StepId),
    /// There is no such step here.
    Extern,
}

#[derive(Debug)]
struct Options {
    fields: Vec<Field>,
    /// Separated by this, and whether it ends each line as well.
    parsable: Option<bool>,
    header: bool,
    all: bool,
    pids: bool,
    no_convert: bool,
    jobs: Vec<(JobSel, Want)>,
}

fn entry(text: &str) -> Result<(JobSel, Want), Stop> {
    let bad = || Stop::Fail(format!("sstat: fatal: Bad job/step specified: {text}\n"));
    let (job, step) = text
        .split_once('.')
        .map_or((text, None), |(j, s)| (j, Some(s)));
    let want = match step {
        None => Want::Default,
        Some("batch") => Want::Step(StepId::Batch),
        Some("extern" | "interactive") => Want::Extern,
        Some(n) => Want::Step(StepId::Num(n.parse().map_err(|_| bad())?)),
    };
    Ok((grammar::job_sel(job).map_err(|_| bad())?, want))
}

fn parse(args: Vec<String>) -> Result<Options, Stop> {
    let args = Args::command("sstat", OPTIONS, HELP, args, &[])?;
    if args.has("helpformat") {
        let names: Vec<String> = all_fields().map(|f| format!("{:<19}", f.name)).collect();
        let lines = names.chunks(4).map(|c| c.join(" ") + "\n").collect();
        return Err(Stop::Print(lines));
    }
    let pids = args.has("pidformat");
    let explicit = args.get("format").or_else(|| args.get("fields"));
    let format = explicit.unwrap_or(if pids { PIDS } else { DEFAULT });
    let mut fields = Vec::new();
    for spec in items(Some(format)) {
        let found = field(spec);
        let bad = || Stop::error("sstat", format_args!("Invalid field requested: \"{spec}\""));
        fields.push(found.ok_or_else(bad)?);
    }
    let mut jobs = Vec::new();
    for list in args
        .get("jobs")
        .into_iter()
        .chain(args.operands.iter().map(String::as_str))
    {
        let items = grammar::job_items(list).map_err(|e| Stop::error("sstat", e))?;
        for job in items {
            jobs.push(entry(job)?);
        }
    }
    if jobs.is_empty() {
        return Err(Stop::error("sstat", "You didn't give me any jobs to stat."));
    }
    Ok(Options {
        fields,
        parsable: args
            .has("parsable2")
            .then_some(false)
            .or_else(|| args.has("parsable").then_some(true)),
        header: !args.has("noheader"),
        all: args.has("allsteps"),
        pids,
        no_convert: args.has("noconvert"),
        jobs,
    })
}

/// Writes one line of the table.
fn write_line(out: &mut String, options: &Options, mut value: impl FnMut(&Field) -> String) {
    if let Some(trailing) = options.parsable {
        for (i, field) in options.fields.iter().enumerate() {
            if i > 0 {
                out.push('|');
            }
            out.push_str(&text::safe(&value(field)));
        }
        if trailing {
            out.push('|');
        }
    } else {
        for field in &options.fields {
            let text = value(field);
            let text = text::safe(&text);
            if field.width > 0 && text.chars().count() > field.width {
                out.extend(text.chars().take(field.width - 1));
                out.push('+');
            } else {
                pad(out, &text, field.width, field.right, false);
            }
            out.push(' ');
        }
    }
    out.push('\n');
}

fn header(options: &Options) -> String {
    let mut out = String::new();
    write_line(&mut out, options, |f| f.name.to_owned());
    if options.parsable.is_none() {
        for field in &options.fields {
            out.extend(std::iter::repeat_n('-', field.width));
            out.push(' ');
        }
        out.push('\n');
    }
    out
}

/// What one job has to show: its steps, each with what was asked for of it.
struct Found<'a> {
    job: String,
    alloc: &'a Job,
    facts: Facts<'a>,
    steps: Vec<Running>,
}

impl Found<'_> {
    fn tres(&self, step: &Running) -> String {
        let Some(alloc) = &self.alloc.alloc else {
            return String::new();
        };
        let part = Tres {
            cpu: step.cpus.into(),
            node: step.nodes.len().max(1) as u64,
            ..self.facts.held(alloc)
        };
        part.sorted(false, text::mem)
    }

    fn lines(&self, options: &Options) -> String {
        let mut out = String::new();
        for step in &self.steps {
            let tres = self.tres(step);
            let line = Line {
                job: &self.job,
                step,
                tres: &tres,
                no_convert: options.no_convert,
            };
            if !options.pids {
                write_line(&mut out, options, |f| line.value(f.name));
                continue;
            }
            for node in &step.nodes {
                let pids = step.tasks.iter().filter(|(n, _)| n == node);
                let pids: Vec<String> = pids
                    .flat_map(|(_, t)| t.pids.iter().map(ToString::to_string))
                    .collect();
                let pids = pids.join(",");
                write_line(&mut out, options, |f| match f.name {
                    "Nodelist" => node.clone(),
                    "Pids" => pids.clone(),
                    name => line.value(name),
                });
            }
        }
        out
    }
}

/// The steps that are asked for, or why there are none.
fn chosen(steps: Vec<Running>, want: Want, all: bool, job: &str) -> Result<Vec<Running>, String> {
    let none = || format!("No steps running for job {job}");
    let name = |step: &str| format!("StepId={job}.{step} not found running.");
    match want {
        Want::Extern => Err(name("extern")),
        Want::Step(id) => {
            let found: Vec<Running> = steps.into_iter().filter(|s| s.id == id).collect();
            let step = match id {
                StepId::Batch => "batch".to_owned(),
                StepId::Num(n) => n.to_string(),
            };
            (!found.is_empty())
                .then_some(found)
                .ok_or_else(|| name(&step))
        }
        Want::Default if all => (!steps.is_empty()).then_some(steps).ok_or_else(none),
        Want::Default => {
            let numbered = steps.into_iter().filter(|s| s.id != StepId::Batch);
            let lowest = numbered.min_by_key(|s| s.id);
            lowest.map(|s| vec![s]).ok_or_else(none)
        }
    }
}

/// Asks the controller about the job and its nodes about its steps.
fn look(
    home: &Target,
    view: &JobsView,
    sel: &JobSel,
    want: Want,
    options: &Options,
    out: &mut String,
) {
    let people = People::default();
    let facts = Facts {
        view,
        config: None,
        people: &people,
    };
    if view.jobs.is_empty() {
        complain!("sstat", "couldn't get steps for JobId={}", sel.job);
        return;
    }
    let holds = |j: &&Job| matches!(j.state, JobState::Running | JobState::Suspended);
    let running: Vec<&Job> = view.jobs.iter().map(|j| &**j).filter(holds).collect();
    if running.is_empty() {
        complain!("sstat", "No steps running for job {sel}");
        return;
    }
    for job in running {
        let name = match job.array {
            Some(a) => format!("{}_{}", a.base, a.task),
            None => job.id.to_string(),
        };
        let nodes = facts.node_names(job);
        let heard = running::ask(home, job.id, &nodes, false);
        for (node, why) in &heard.failed {
            complain!("sstat", "{node}: {why}");
        }
        match chosen(running::steps(&heard), want, options.all, &name) {
            Ok(steps) => {
                let found = Found {
                    job: name,
                    alloc: job,
                    facts,
                    steps,
                };
                out.push_str(&found.lines(options));
            }
            // A node that could not be asked may have had them.
            Err(_) if heard.nodes.is_empty() => {}
            Err(why) => complain!("sstat", "{why}"),
        }
    }
}

fn stat(options: &Options) -> Result<(), CtlError> {
    let home = Target::own();
    let mut ctl: Controller = home.connect()?;
    for (sel, want) in &options.jobs {
        let view = ctl.jobs(JobFilter {
            jobs: vec![sel.clone()],
            ..JobFilter::default()
        })?;
        let mut out = String::new();
        look(&home, &view, sel, *want, options, &mut out);
        crate::emit(&out);
    }
    Ok(())
}

/// Runs the command and returns its exit status.
pub fn run(args: Vec<String>) -> i32 {
    let options = match parse(args) {
        Ok(options) => options,
        Err(stop) => return stop.report(),
    };
    if options.header {
        crate::emit(&header(&options));
    }
    match stat(&options) {
        Ok(()) => 0,
        Err(e) => {
            complain!("sstat", "{e}");
            1
        }
    }
}
