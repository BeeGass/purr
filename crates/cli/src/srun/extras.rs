//! The options of `srun` that go to the nodes with a step: what `--multi-prog` reads, the
//! task hooks and the choice of nodes.

use std::io::Read as _;

use purr_core::multiprog::{self, Fault, Programs};
use purr_core::step::{Extras, NodeChoice};

use crate::launch::{Cmd, Halt, Settings};

/// Reads the file of `--multi-prog`, checks it as Slurm does and sets the number of tasks.
pub(super) fn read_programs(cmd: Cmd, set: &mut Settings, name: &str) -> Result<String, Halt> {
    let unread = |_| cmd.fail(&format!("Could not open multi_prog config file {name}"));
    let mut text = Vec::new();
    let file = std::fs::File::open(name).map_err(unread)?;
    let most = multiprog::MOST as u64 + 1;
    file.take(most).read_to_end(&mut text).map_err(unread)?;
    if text.len() > multiprog::MOST {
        return Err(cmd.fail(&format!("Configuration file {name} is too large")));
    }
    let text = String::from_utf8(text)
        .map_err(|_| cmd.fail(&format!("Configuration file {name} is not valid UTF-8")))?;
    let programs = Programs::parse(&text, set.ntasks).map_err(|fault| match fault {
        Fault::Missing(task) => cmd.fail(&format!(
            "Configuration file {name} invalid, no record for task id {task}"
        )),
        Fault::Line(line, what) => {
            if let Some(what) = what {
                cmd.complain(&what);
            }
            cmd.fail(&format!("Line {line} of configuration file {name} invalid"))
        }
    })?;
    for warning in &programs.warnings {
        cmd.complain(warning);
    }
    set.ntasks = Some(programs.ntasks);
    Ok(text)
}

/// `-r`, `-w` and `-x` of a step, checked as far as the job's variables tell.
fn choice(cmd: Cmd, set: &Settings, job_nodes: Option<u32>) -> Result<NodeChoice, Halt> {
    let relative = set.relative.unwrap_or(0);
    if set.relative.is_some() {
        if !set.nodelist.is_empty() || !set.exclude.is_empty() {
            let why = "-r,--relative not allowed with -w,--nodelist or -x,--exclude.";
            return Err(cmd.fail(why));
        }
        let wanted = set.nodes.map_or(1, |n| n.0);
        if let Some(all) = job_nodes
            && relative.saturating_add(wanted) > all
        {
            return Err(cmd.fail(&format!(
                "--relative and SLURM_JOB_NUM_NODES option incompatible with count of allocated \
                 nodes ({relative}+{wanted}>{all})"
            )));
        }
    }
    let mut only = set.nodelist.clone();
    only.sort();
    only.dedup();
    if let Some(n) = set.ntasks
        && set.nodes.is_none()
        && (n as usize) < only.len()
    {
        let named = only.len();
        cmd.say(&format!(
            "warning: can't run {n} processes on {named} nodes, setting nnodes to {n}"
        ));
    }
    Ok(NodeChoice {
        relative,
        only,
        without: set.exclude.clone(),
    })
}

/// Where the tasks are to run.
#[derive(Clone, Copy)]
pub(super) enum Where {
    NewJob,
    /// A step, with the number of nodes of its job as far as known.
    Step(Option<u32>),
}

/// What goes to the nodes beside the request.
pub(super) fn extras(
    cmd: Cmd,
    set: &Settings,
    multi_prog: Option<String>,
    place: Where,
) -> Result<Extras, Halt> {
    let hook = |given: &Option<String>, option: &str| match given.as_deref() {
        Some(path) if !path.is_empty() && !path.starts_with('/') => Err(cmd.fail(&format!(
            "--{option} must be a fully qualified pathname ({path})"
        ))),
        path => Ok(path.filter(|p| !p.is_empty()).map(str::to_owned)),
    };
    let nodes = match place {
        Where::Step(job_nodes) => choice(cmd, set, job_nodes)?,
        Where::NewJob if set.relative.is_some() => {
            return Err(cmd.fatal("--relative option invalid for job allocation request"));
        }
        // The controller chooses the nodes of a new job.
        Where::NewJob => NodeChoice::default(),
    };
    Ok(Extras {
        multi_prog,
        task_prolog: hook(&set.task_prolog, "task-prolog")?,
        task_epilog: hook(&set.task_epilog, "task-epilog")?,
        nodes,
        // Set by the session, which knows the job.
        held: false,
        program: None,
        rank_slot: None,
        debug_pin: None,
        oci: if matches!(place, Where::Step(_)) {
            set.oci(cmd)?
        } else {
            None
        },
        x11: None,
    })
}
