//! Pull-based parallel work over one existing allocation. A worker process
//! supervises one command at a time. The controller is the sole lease clock.

mod client;
mod worker;

use std::os::unix::process::CommandExt;
use std::process::Command;
use std::time::{Duration, Instant};

use purr_core::ids::{JobId, Run};
use purr_core::msg::JobSel;
use purr_core::spec::{ArraySpec, TaskRange};
use purr_core::sweep::{Answer, MAX_WORKERS, Operation, Plan, Status};
use purr_core::time::Span;

use crate::args::Args;
use crate::ctl::Controller;
use crate::json::Json;
use crate::work::own;
use client::Client;
use worker::CommandLine;

const CMD: &str = "purr sweep";
const HELP: &str = "\
Usage: purr sweep run [--workers N] INPUT [LIMITS] -- COMMAND [ARG ...]
       purr sweep init INPUT [LIMITS] -- COMMAND [ARG ...]
       purr sweep worker [--values FILE] -- COMMAND [ARG ...]
       purr sweep status [JOBID]

INPUT   --array 0-99:2,7%4  or  --values FILE (one UTF-8 parameter per line)
LIMITS  --lease TIME  (default 60s), --attempts N  (default 3 grants per task)

Run inside a batch or interactive allocation. Workers pull one input at a time.
Each command gets PURR_SWEEP_TASK_ID and PURR_SWEEP_GENERATION, plus
PURR_SWEEP_VALUE for a parameter file. A lost or overdue worker can leave a
command running. Use idempotent tasks and choose a lease longer than each task.
See docs/sweeps.md.
";

fn show(run: Run, status: Status) {
    crate::emit(&Json::compact(|j| {
        j.raw("job", run.job);
        j.raw("attempt", run.attempt);
        j.raw("total", status.total);
        j.raw("ready", status.ready);
        j.raw("active", status.active);
        j.raw("issued", status.issued);
        j.raw("expired", status.expired);
        j.raw("succeeded", status.succeeded);
        j.raw("failed", status.failed);
        j.raw("exhausted", status.exhausted);
        j.raw("unfinished", status.unfinished);
        j.raw("closed", status.closed);
        j.raw("done", status.done());
    }));
}

fn status_job(args: &[String]) -> Result<Run, String> {
    let [id] = args else {
        return if args.is_empty() {
            own()
        } else {
            Err("expected one job ID".into())
        };
    };
    let job = JobId(id.parse::<u32>().map_err(|_| "expected a numeric job ID")?);
    let found = Controller::connect()
        .and_then(|mut ctl| ctl.look_up(vec![JobSel::job(job)]))
        .map_err(|e| e.to_string())?;
    found
        .jobs
        .iter()
        .find(|j| j.id == job)
        .map(|j| j.run())
        .ok_or_else(|| "job is not available".into())
}

fn plan(options: &Args, cmd: &CommandLine) -> Result<Plan, String> {
    let array = match (options.get("array"), &cmd.values) {
        (Some(text), None) => purr_conf::grammar::array(text).map_err(|e| e.to_string())?,
        (None, Some(values)) => ArraySpec {
            ranges: vec![TaskRange {
                first: 0,
                last: values.len() as u32 - 1,
                step: 1,
            }],
            max_running: None,
        },
        _ => return Err("choose exactly one of --array or --values".into()),
    };
    let lease = options
        .get("lease")
        .map(purr_conf::grammar::exact)
        .transpose()
        .map_err(|e| e.to_string())?
        .unwrap_or(Span::from_secs(60));
    let attempts = options
        .get("attempts")
        .unwrap_or("3")
        .parse()
        .map_err(|_| "expected a number of attempts")?;
    let plan = Plan {
        array,
        lease,
        attempts,
        command: cmd.digest,
    };
    plan.tasks()?;
    Ok(plan)
}

fn workers(args: &Args) -> Result<usize, String> {
    let inherited = std::env::var("SLURM_NTASKS").ok();
    args.get("workers")
        .or(inherited.as_deref())
        .unwrap_or("1")
        .parse()
        .ok()
        .filter(|n| (1..=MAX_WORKERS).contains(n))
        .ok_or_else(|| format!("--workers needs 1 to {MAX_WORKERS}"))
}

/// Starting an actual step keeps its resource layout, cgroup and signal
/// handling. The supervisor never creates an allocation of its own.
fn launch(
    count: usize,
    options: &Args,
    cmd: &CommandLine,
    client: &mut Client,
) -> Result<Status, String> {
    let mut step = Command::new(purr_sys::os::this_program());
    step.arg0("srun")
        .args(["--kill-on-bad-exit=0", "--wait=0", "--mpi=none"])
        .arg(format!("--ntasks={count}"))
        .args(["purr", "sweep", "worker"]);
    if let Some(path) = options.get("values") {
        step.arg("--values").arg(path);
    }
    let mut child = step
        .arg("--")
        .args(&cmd.argv)
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut check = Instant::now() + Duration::from_millis(500);
    let mut idle = None;
    loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            if !status.success() {
                // Peers may already have recovered all work from a dead worker.
                eprintln!("{CMD}: worker step exited with {status}");
            }
            return client.status();
        }
        if Instant::now() >= check {
            let answer = client.status();
            // A stopped or partitioned worker cannot hold the launcher forever
            // after its last grant expires. Two idle observations give healthy
            // peers time to obtain another grant or finish draining their output.
            let quiescent = answer
                .as_ref()
                .ok()
                .filter(|s| s.done() || s.active == 0 && s.expired != 0)
                .map(|s| s.issued);
            if answer.is_err() || quiescent.is_some() && quiescent == idle {
                // Closing this step client's links reaps only this step.
                // GUARDRAIL-ALLOW(API-PRIV-SILENT-DISCARD): owner=DISCARD-AUDIT reason=best-effort kill before child.wait(); child may already have exited
                let _ = child.kill();
                child.wait().map_err(|e| e.to_string())?;
                return answer;
            }
            idle = quiescent;
            check = Instant::now() + Duration::from_millis(500);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn go(mode: &str, args: &[String]) -> Result<i32, String> {
    if mode == "status" {
        let run = status_job(args)?;
        let status = Client::new(run).status()?;
        show(run, status);
        return Ok(0);
    }
    let fields = match mode {
        "worker" => "values=",
        "init" => "array= values= attempts= lease=",
        "run" => "array= values= attempts= lease= workers=",
        _ => return Err("choose run, init, worker or status".into()),
    };
    let Some(at) = args.iter().position(|a| a == "--") else {
        return Err("supply the command after --".into());
    };
    let options = Args::read(CMD, fields, args[..at].to_vec(), &[]).map_err(|e| match e {
        crate::Stop::Fail(s) | crate::Stop::Print(s) => s,
    })?;
    if !options.operands.is_empty() {
        return Err("unexpected operand before --".into());
    }
    let run = own()?;
    let mut client = Client::new(run);
    let cmd = CommandLine::new(&args[at + 1..], options.get("values"))?;
    if mode == "worker" {
        return worker::work(&mut client, &cmd);
    }
    let count = if mode == "run" { workers(&options)? } else { 0 };
    let plan = plan(&options, &cmd)?;
    let attempts = plan.attempts;
    let (Answer::Status(mut status), _) = client.ask(Operation::Open(plan))? else {
        return Err("unexpected answer to sweep creation".into());
    };
    if mode == "init" {
        show(run, status);
        return Ok(0);
    }
    // Surviving workers normally absorb every loss. If the entire step dies,
    // bound the number of further launches even when no command could start.
    for _ in 0..attempts {
        if status.done() {
            break;
        }
        let next = launch(count, &options, &cmd, &mut client)?;
        if !next.done() && next.issued == status.issued {
            return Err("the worker step made no progress".into());
        }
        status = next;
    }
    show(run, status);
    Ok(i32::from(
        !status.done() || status.failed > 0 || status.exhausted > 0,
    ))
}

/// Entry point for `purr sweep`.
#[must_use]
pub fn run(args: &[String]) -> i32 {
    let Some((mode, rest)) = args.split_first() else {
        crate::emit(HELP);
        return 1;
    };
    if matches!(mode.as_str(), "help" | "-h" | "--help")
        || matches!(rest, [help] if help == "-h" || help == "--help")
    {
        crate::emit(HELP);
        return 0;
    }
    go(mode, rest).map_or_else(
        |e| {
            crate::complain!(CMD, "{e}");
            1
        },
        crate::agent::structured::application_exit,
    )
}
