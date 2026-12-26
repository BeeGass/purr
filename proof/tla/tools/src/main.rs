//! Drives the real controller through seeded random histories and writes them as the
//! module that `Trace.tla` checks against the specification.
//!
//! The environment here plays the node daemons, the network, the clients and the faults
//! exactly as the actions of `Purr.tla` do, so TLC rejects a trace only where the
//! controller and the specification differ. Each step is one action. A controller step also
//! carries the events and effects the core produced, and the starts its scheduler decided.

mod tla;
mod world;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;

use crate::tla::{seq, set, tla_bool};
use crate::world::World;

const NODES: usize = 2;
/// Job 1 is a batch job, job 2 belongs to an `salloc`, job 3 is a batch job on both
/// nodes, job 4 is an `srun` on both, job 5 an `srun` on one and job 6 a tied batch job
/// on both.
const JOBS: u32 = 6;
const SALLOC: u32 = 2;
const WIDE: u32 = 3;
const SRUN: u32 = 4;
const SMALL_SRUN: u32 = 5;
const TIED: u32 = 6;
/// Jobs whose nodes may send them away.
const GUESTS: [u32; 5] = [1, SALLOC, WIDE, SRUN, TIED];
const USER: u32 = 1000;

/// The jobs of `srun`.
const fn is_srun(j: u32) -> bool {
    j == SRUN || j == SMALL_SRUN
}

/// Jobs that belong to a client.
const fn interactive(j: u32) -> bool {
    j == SALLOC || is_srun(j)
}

/// Jobs that have a client who may go: interactive ones and tied ones.
const fn watched(j: u32) -> bool {
    interactive(j) || j == TIED
}

/// Batches that may wait for the disk at once, `MaxPend`.
const MAX_PENDING: usize = 3;
const SILENT: i64 = 300_000;
const ORPHAN: i64 = 60_000;

type Res<T> = Result<T, String>;

// --- randomness -------------------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }

    fn flip(&mut self) -> bool {
        self.next() & 1 == 1
    }
}

// --- output -------------------------------------------------------------------------------

struct Options {
    out: PathBuf,
    traces: u64,
    steps: usize,
    seed: u64,
    rts: u8,
    no_requeue: bool,
}

fn options() -> Res<Options> {
    let mut o = Options {
        out: PathBuf::from("."),
        traces: 100,
        steps: 150,
        seed: 1,
        rts: 1,
        no_requeue: false,
    };
    let mut args = std::env::args().skip(1);
    while let Some(flag) = args.next() {
        if flag == "--no-requeue" {
            o.no_requeue = true;
            continue;
        }
        let value = args.next().ok_or(format!("{flag} needs a value"))?;
        let number = || {
            value
                .parse::<u64>()
                .map_err(|e| format!("{flag} {value}: {e}"))
        };
        match flag.as_str() {
            "--out" => o.out = PathBuf::from(&value),
            "--traces" => o.traces = number()?,
            "--steps" => o.steps = number()? as usize,
            "--seed" => o.seed = number()?,
            "--rts" => o.rts = u8::try_from(number()?).map_err(|e| e.to_string())?,
            _ => return Err(format!("unknown option {flag}")),
        }
    }
    Ok(o)
}

/// The configuration that goes with the module: the constants of this driver.
fn trace_cfg(o: &Options) -> String {
    let no_requeue = if o.no_requeue { "{1}" } else { "{}" };
    let guests = set(GUESTS);
    let mut cfg = format!(
        "SPECIFICATION TraceSpec\nCHECK_DEADLOCK TRUE\nCONSTANTS\n  Jobs = {{1, 2, 3, 4, 5, 6}}\n  \
         Nodes = {{1, 2}}\n  Interactive = {{{SALLOC}, {SRUN}, {SMALL_SRUN}}}\n  \
         Srun = {{{SRUN}, {SMALL_SRUN}}}\n  Tied = {{{TIED}}}\n  Guests = {guests}\n  \
         Wide = {{{WIDE}, {SRUN}, {TIED}}}\n  \
         NoRequeue = {no_requeue}\n  Endless = {{}}\n  RTS = {}\n  Cap = 2\n  \
         MaxPend = {MAX_PENDING}\n  MaxAtt = 100\n  AllowFalseDown = TRUE\n  Mutations = {{}}\n",
        o.rts
    );
    for budget in [
        "Crashes",
        "Breaks",
        "DaemonCrashes",
        "Reboots",
        "SpoolLosses",
        "LaunchFailures",
        "Cancels",
        "Requeues",
        "ClientDeaths",
        "AdminOps",
        "Suspends",
        "Failures",
        "Evictions",
    ] {
        let _ = writeln!(cfg, "  {budget} = 1000");
    }
    cfg.push_str(
        "INVARIANTS\n  NoFatal\n  RunsOnlyIfLogged\n  AckedSubmitDurable\n  AckedEndStable\n  \
         StrictOneAttempt\n  NeverOverbooked\n  NotOversubscribed\n  LaunchedOnce\n  OneRecord\n  \
         NoReportLost\n  NoZombie\n  NoRestartAfterCancel\n  ScriptNotRerun\n  CompletedIsReal\n  \
         NotBlamedWhenOver\n  BlameFounded\n  UnrunHasNoResult\n  OwnResultKept\n  \
         NoRestartAfterClientGone\n",
    );
    cfg
}

fn run() -> Res<()> {
    let o = options()?;
    let mut module = String::from(
        "----------------------------- MODULE TraceData ------------------------------\n\
         (* Written by tools/ (purr-tracegen); not kept. *)\n",
    );
    let mut names = Vec::new();
    let mut strict = Vec::new();
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    for i in 0..o.traces {
        let seed = o.seed.wrapping_add(i);
        let only_dead_down = i % 2 == 0;
        let mut world = World::new(seed, only_dead_down, o.rts, o.no_requeue)?;
        world
            .play(o.steps)
            .map_err(|e| format!("seed {seed}, step {}: {e}", world.steps.len()))?;
        for step in &world.steps {
            let act = step.split('"').nth(1).unwrap_or_default();
            *counts.entry(act.to_owned()).or_default() += 1;
            // Which kinds of event the traces contain, to see what they exercise.
            for event in step.split("[e |-> \"").skip(1) {
                let name = event.split('"').next().unwrap_or_default();
                *counts.entry(format!("= {name}")).or_default() += 1;
            }
        }
        let name = format!("T{}", i + 1);
        let _ = write!(
            module,
            "{name} == <<\n  {}\n>>\n",
            world.steps.join(",\n  ")
        );
        names.push(name);
        strict.push(tla_bool(only_dead_down).to_owned());
    }
    let _ = write!(
        module,
        "Traces == {}\nStrict == {}\n\
         =============================================================================\n",
        seq(&names),
        seq(&strict)
    );
    std::fs::write(o.out.join("TraceData.tla"), module).map_err(|e| e.to_string())?;
    std::fs::write(o.out.join("Trace.cfg"), trace_cfg(&o)).map_err(|e| e.to_string())?;
    let counts: Vec<String> = counts.iter().map(|(k, v)| format!("{k} {v}")).collect();
    eprintln!("{} traces: {}", o.traces, counts.join(", "));
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}
