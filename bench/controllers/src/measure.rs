//! Paired campaigns. A row represents one complete policy run, never a winning subset.
use crate::advice::Policy;
use crate::replay::{Fault, ResultRow, play};
use crate::workload::{self, Job, Shape};
use std::io::{self, Write};
use std::path::Path;
use std::time::Instant;

const HEADER: &str = "case,seed,slots,jobs,policy,load,mean_wait_s,p50_s,p95_s,p99_s,bsld,awf_s,util_pct,productive_pct,steady_pct,idle_pending_slot_h,small_p95_s,medium_p95_s,wide_p95_s,worst_group_bsld,promises,late,slip_p99_s,peak_excess,settle_s,recovery_s,retries,wasted_slot_s,fallback_s,rejected,ticks,risk_ticks,iterations,action_tv,overtakes,controller_us,placement_us,passes,wall_us,checksum";

fn pct(values: &mut [u64], percent: usize) -> String {
    if values.is_empty() {
        return String::new();
    }
    values.sort_unstable();
    values[(values.len() * percent).div_ceil(100) - 1].to_string()
}
fn optional(t: Option<u64>) -> String {
    t.map_or_else(String::new, |x| x.to_string())
}

struct Trial<'a> {
    jobs: &'a [Job],
    capacity: usize,
    seed: u64,
    name: &'a str,
    fault: Fault,
    telemetry: bool,
}

impl Trial<'_> {
    // These models have their own decision timers. Export only quantities
    // derivable from the observed start vector. A missing plan is not zero slip.
    fn reference(&self, out: &mut dyn Write) -> io::Result<()> {
        use purr_sim::replay as sim;
        let mut cluster = sim::Cluster::default();
        cluster
            .add(&format!("{}x1x1,mem=4096", self.capacity))
            .map_err(io::Error::other)?;
        let work = sim::Workload {
            jobs: self
                .jobs
                .iter()
                .map(|j| sim::Job {
                    id: j.id.to_string(),
                    submitted: j.submit as i64,
                    eligible: j.submit as i64,
                    nodes: j.nodes as u32,
                    cpus: 1,
                    runtime: j.actual as i64,
                    limit: j.limit as i64,
                    ..sim::Job::default()
                })
                .collect(),
            ..sim::Workload::default()
        };
        for (name, kind) in [
            ("Purr", sim::Kind::Ours { depth: 100 }),
            ("Easy", sim::Kind::Ours { depth: 1 }),
            ("SlurmModel", sim::Kind::Slurm { timers: true }),
            ("SlurmNoTimers", sim::Kind::Slurm { timers: false }),
        ] {
            let starts = sim::play(&cluster, &work, kind, &sim::Options::default())
                .map_err(io::Error::other)?;
            let mut waits = Vec::new();
            let mut slowdown = 0.0;
            for (job, start) in self.jobs.iter().zip(starts) {
                let t = start.ok_or_else(|| io::Error::other("unplaced reference job"))?;
                let delay = u64::try_from(t - job.submit as i64).map_err(io::Error::other)?;
                waits.push(delay);
                slowdown += ((delay + job.actual) as f64 / job.actual.max(10) as f64).max(1.0);
            }
            assert_eq!(waits.len(), self.jobs.len());
            let mean = waits.iter().sum::<u64>() as f64 / waits.len() as f64;
            let bsld = slowdown / waits.len() as f64;
            writeln!(
                out,
                "{},{},{name},{mean:.6},{},{bsld:.6}",
                self.name,
                self.seed,
                pct(&mut waits, 95)
            )?;
        }
        Ok(())
    }

    fn write(&self, out: &mut dyn Write, policy: Policy) -> io::Result<()> {
        let begin = Instant::now();
        let mut r = play(self.jobs, self.capacity, policy, self.fault, self.telemetry);
        let wall = begin.elapsed().as_micros();
        let mut waits = Vec::new();
        let mut bands: [Vec<u64>; 3] = Default::default();
        let mut groups = [(0.0, 0_u64); 4];
        let mut bsld = 0.0;
        let mut weighted = 0.0;
        let mut useful = 0.0;
        for j in self.jobs {
            let first_wait = r.start[j.id] - j.submit;
            waits.push(first_wait);
            let band = if j.nodes <= 2 {
                0
            } else if j.nodes <= 8 {
                1
            } else {
                2
            };
            bands[band].push(first_wait);
            let time = (r.finish[j.id] - j.submit) as f64;
            let slowdown = (time / j.actual.max(10) as f64).max(1.0);
            let area = (j.nodes as f64) * j.actual as f64;
            useful += area;
            weighted += time * area;
            bsld += slowdown;
            groups[j.group].0 += slowdown;
            groups[j.group].1 += 1;
        }
        let n = waits.len() as f64;
        let mean = waits.iter().map(|v| *v as f64).sum::<f64>() / n;
        let worst = groups
            .iter()
            .filter(|g| g.1 > 0)
            .map(|g| g.0 / g.1 as f64)
            .fold(0.0, f64::max);
        let span = self
            .jobs
            .last()
            .ok_or_else(|| io::Error::other("no jobs to measure"))?
            .submit
            - self.jobs[0].submit;
        let load = if span > 0 {
            format!("{:.6}", useful / (self.capacity as f64 * span as f64))
        } else {
            String::new()
        };
        let steady = if r.steady_supply > 0 {
            format!(
                "{:.6}",
                100.0 * r.steady_work as f64 / r.steady_supply as f64
            )
        } else {
            String::new()
        };
        let ResultRow { ref mut slip, .. } = r;
        let late = slip.iter().filter(|&&v| v > 0).count();
        let fields = [
            self.name.to_owned(),
            self.seed.to_string(),
            self.capacity.to_string(),
            self.jobs.len().to_string(),
            format!("{policy:?}"),
            load,
            format!("{mean:.6}"),
            pct(&mut waits, 50),
            pct(&mut waits, 95),
            pct(&mut waits, 99),
            format!("{:.6}", bsld / n),
            format!("{:.6}", weighted / useful),
            format!("{:.6}", 100.0 * r.work as f64 / r.available as f64),
            format!("{:.6}", 100.0 * useful / r.available as f64),
            steady,
            format!("{:.6}", r.idle_pending as f64 / 3600.0),
            pct(&mut bands[0], 95),
            pct(&mut bands[1], 95),
            pct(&mut bands[2], 95),
            format!("{worst:.6}"),
            r.promised.to_string(),
            late.to_string(),
            pct(slip, 99),
            r.peak_excess.to_string(),
            optional(r.settle),
            optional(r.recovery),
            r.retries.to_string(),
            r.wasted.to_string(),
            r.fallback_s.to_string(),
            r.rejected.to_string(),
            r.ticks.to_string(),
            r.forecast_ticks.to_string(),
            r.corrections.to_string(),
            format!("{:.6}", r.variation),
            r.interventions.to_string(),
            format!("{:.3}", r.control_ns as f64 / 1000.0),
            format!("{:.3}", r.placement_ns as f64 / 1000.0),
            r.passes.to_string(),
            wall.to_string(),
            format!("{:016x}", r.checksum),
        ];
        assert_eq!(fields.len(), HEADER.split(',').count());
        writeln!(out, "{}", fields.join(","))
    }

    fn paired(&self, out: &mut dyn Write) -> io::Result<()> {
        let mut order = Policy::ALL;
        order.rotate_left(self.seed as usize % Policy::ALL.len());
        for policy in order {
            self.write(out, policy)?;
        }
        Ok(())
    }
}

fn number(
    args: &[String],
    index: usize,
    default: usize,
    max: usize,
) -> Result<usize, Box<dyn std::error::Error>> {
    let Some(s) = args.get(index) else {
        return Ok(default);
    };
    let n = s.parse::<usize>()?;
    if n == 0 || n > max {
        return Err(format!("argument {index} must be in 1..={max}").into());
    }
    Ok(n)
}

fn warm(
    out: &mut dyn Write,
    window: &str,
    jobs: &[Job],
    first: usize,
    capacity: usize,
) -> io::Result<()> {
    if first == 0
        || first >= jobs.len()
        || jobs[first - 1].submit >= jobs[first].submit
        || window.contains([',', '\n', '\r'])
    {
        return Err(io::Error::other("unusable day boundary"));
    }
    writeln!(
        out,
        "window,policy,score_jobs,mean_wait_s,p95_s,wide_p95_s,checksum"
    )?;
    for policy in Policy::FOLLOW {
        let run = play(jobs, capacity, policy, Fault::None, false);
        let mut waits = Vec::new();
        let mut wide = Vec::new();
        for job in &jobs[first..] {
            let wait = run.start[job.id] - job.submit;
            waits.push(wait);
            if crate::tier::wide(job.nodes, capacity) {
                wide.push(wait);
            }
        }
        let mean = waits.iter().sum::<u64>() as f64 / waits.len() as f64;
        writeln!(
            out,
            "{window},{policy:?},{},{mean:.6},{},{},{:016x}",
            waits.len(),
            pct(&mut waits, 95),
            pct(&mut wide, 95),
            run.checksum
        )?;
        out.flush()?;
    }
    Ok(())
}

pub(crate) fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut out = io::BufWriter::new(io::stdout().lock());
    match args.first().map(String::as_str) {
        Some("warm") if args.len() == 5 => {
            let capacity = number(&args, 2, 9856, 65536)?;
            let first = number(&args, 3, 1, 100_000)?;
            let jobs = workload::load(Path::new(&args[1]), capacity)?;
            warm(&mut out, &args[4], &jobs, first, capacity)?;
        }
        Some("capture") if args.len() == 1 => crate::sensors::capture(&mut out)?,
        Some("score-sensors") if args.len() == 2 => {
            crate::calibration::follow::sensors(&mut out, Path::new(&args[1]))?;
        }
        Some("followcal") if (2..=3).contains(&args.len()) => {
            let seeds = number(&args, 2, 50, 50)?;
            let mut diag = std::fs::File::create_new(&args[1])?;
            crate::calibration::follow::write(&mut out, &mut diag, seeds)?;
        }
        Some("followup") if args.len() <= 2 => {
            let n = number(&args, 1, 50, 50)?;
            writeln!(out, "{HEADER}")?;
            for seed in 1001..1001 + n as u64 {
                for (name, shape, fault) in [
                    ("mixed", Shape::Mixed, Fault::None),
                    ("burst", Shape::Burst, Fault::None),
                    ("capacity", Shape::Mixed, Fault::Capacity),
                    ("restart", Shape::Mixed, Fault::Restart),
                    ("stale", Shape::Mixed, Fault::Stale),
                    ("corrupt", Shape::Mixed, Fault::Corrupt),
                ] {
                    let jobs = workload::generate(shape, seed, 256, 32, 0.85);
                    let trial = Trial {
                        jobs: &jobs,
                        capacity: 32,
                        seed,
                        name,
                        fault,
                        telemetry: true,
                    };
                    let mut policies = Policy::FOLLOW;
                    policies.rotate_left(seed as usize % Policy::FOLLOW.len());
                    for policy in policies {
                        trial.write(&mut out, policy)?;
                    }
                }
                out.flush()?;
            }
        }
        Some(mode @ ("suite" | "reference")) if args.len() <= 5 => {
            let seeds = number(&args, 1, 19, 512)?;
            let count = number(&args, 2, 256, 10000)?;
            let capacity = number(&args, 3, 32, 1024)?;
            let first = number(&args, 4, 101, 1_000_000)? as u64;
            let header = if mode == "reference" {
                "case,seed,policy,mean_wait_s,p95_s,bsld"
            } else {
                HEADER
            };
            writeln!(out, "{header}")?;
            for seed in first..first + seeds as u64 {
                for (name, shape, load, fault) in [
                    ("light", Shape::Mixed, 0.50, Fault::None),
                    ("mixed", Shape::Mixed, 0.85, Fault::None),
                    ("knee", Shape::Mixed, 1.00, Fault::None),
                    ("overload", Shape::Mixed, 1.20, Fault::None),
                    ("accurate", Shape::Accurate, 0.85, Fault::None),
                    ("burst", Shape::Burst, 0.85, Fault::None),
                    ("drift", Shape::Drift, 0.85, Fault::None),
                    ("restart", Shape::Mixed, 0.85, Fault::Restart),
                    ("capacity", Shape::Mixed, 0.85, Fault::Capacity),
                    ("stale", Shape::Mixed, 0.85, Fault::Stale),
                    ("corrupt", Shape::Mixed, 0.85, Fault::Corrupt),
                ] {
                    let jobs = workload::generate(shape, seed, count, capacity, load);
                    if jobs.is_empty() {
                        return Err("unsupported workload size or load".into());
                    }
                    let trial = Trial {
                        jobs: &jobs,
                        capacity,
                        seed,
                        name,
                        fault,
                        telemetry: true,
                    };
                    if mode == "suite" {
                        trial.paired(&mut out)?;
                    } else if fault == Fault::None {
                        trial.reference(&mut out)?;
                    }
                }
                out.flush()?;
            }
        }
        Some("trace") if args.len() == 3 => {
            let capacity = number(&args, 2, 32, 65536)?;
            let jobs = workload::load(Path::new(&args[1]), capacity)?;
            writeln!(out, "{HEADER}")?;
            for (name, fault) in [
                ("trace", Fault::None),
                ("restart", Fault::Restart),
                ("capacity", Fault::Capacity),
            ] {
                Trial {
                    jobs: &jobs,
                    capacity,
                    seed: 0,
                    name,
                    fault,
                    telemetry: false,
                }
                .paired(&mut out)?;
            }
        }
        Some("actor") if args.len() == 1 => crate::actor::run(&mut out, Policy::GuardedEkf)?,
        Some("reference-actor") if args.len() == 1 => crate::actor::run(&mut out, Policy::Full)?,
        Some("calibrate") if args.len() <= 3 => {
            let seeds = number(&args, 1, 8, 512)?;
            let count = number(&args, 2, 192, 10000)?;
            writeln!(out, "{}", crate::calibration::HEADER)?;
            for seed in 1..=seeds as u64 {
                crate::calibration::write(&mut out, seed, count)?;
            }
        }
        Some("micro") if args.len() == 1 || (args.len() == 2 && args[1] == "--quick") => {
            crate::micro::run(&mut out, args.len() == 2)?;
        }
        _ => {
            return Err(concat!(
                "expected suite or reference [seeds [jobs [slots [first-seed]]]], ",
                "trace FILE SLOTS, calibrate [seeds [jobs]], actor, micro [--quick], ",
                "followup [seeds], warm FILE SLOTS FIRST WINDOW, capture, score-sensors FILE ",
                "or followcal DIAGNOSTICS.csv [seeds]"
            )
            .into());
        }
    }
    out.flush()?;
    Ok(())
}
