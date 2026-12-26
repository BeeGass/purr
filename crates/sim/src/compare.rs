//! The `replay` and `synth` subcommands: play a workload under every policy and compare.

use std::time::Instant;

use purr_sim::replay::{self, Cluster, Job, Kind, Options, Workload, sacct, synth};
use purr_sim::whatif::quantile;

/// Intervals of an idle machine with waiting jobs count as outages from this length.
const OUTAGE: i64 = 300;

struct Settings {
    depths: Vec<u32>,
    instant: bool,
    /// How many of the biggest winners and losers to name.
    list: usize,
}

impl Settings {
    fn policies(&self) -> Vec<Kind> {
        let mut out = vec![Kind::Slurm { timers: true }];
        if self.instant {
            out.push(Kind::Slurm { timers: false });
        }
        out.extend(self.depths.iter().map(|&depth| Kind::Ours { depth }));
        out
    }
}

fn settings(depths: &str, instant: bool, list: usize) -> Result<Settings, String> {
    let depths = depths
        .split(',')
        .map(|d| d.parse().map_err(|e| format!("depth {d}: {e}")))
        .collect::<Result<_, _>>()?;
    Ok(Settings {
        depths,
        instant,
        list,
    })
}

pub(crate) fn replay(args: &[String]) -> Result<bool, String> {
    let mut cluster = Cluster::default();
    let mut file = None;
    let mut columns = None;
    let mut outage = Some(OUTAGE);
    let mut hold_cancelled = false;
    let mut linger = 0;
    let mut depths = "1,10,100,500".to_owned();
    let mut instant = true;
    let mut list = 0;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = || args.next().cloned().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--nodes" => cluster.add(&value()?)?,
            "--columns" => columns = Some(value()?),
            "--outage-min" => {
                let v = value()?;
                outage = Some(v.parse().map_err(|e| format!("{v}: {e}"))?);
            }
            "--no-outages" => outage = None,
            "--hold-cancelled" => hold_cancelled = true,
            "--linger" => linger = value()?.parse().map_err(|e| format!("--linger: {e}"))?,
            "--depths" => depths = value()?,
            "--no-instant" => instant = false,
            "--list" => list = value()?.parse().map_err(|e| format!("--list: {e}"))?,
            other if file.is_none() && !other.starts_with("--") => file = Some(other.to_owned()),
            other => return Err(format!("unknown option {other}")),
        }
    }
    let file = file.ok_or("replay needs a file")?;
    if cluster.groups.is_empty() {
        return Err("replay needs the machines, as --nodes 1x16x2,mem=64G,gpus=1,shards=96".into());
    }
    let text = std::fs::read_to_string(&file).map_err(|e| format!("{file}: {e}"))?;
    let work = sacct::parse(&text, columns.as_deref())?;
    let outages = outage.map_or_else(Vec::new, |least| work.outages(least));
    let options = Options {
        outages,
        hold_cancelled,
        linger,
    };
    describe(&cluster, &work, &options);
    let settings = settings(&depths, instant, list)?;
    compare(&cluster, &work, &options, &settings, true)
}

pub(crate) fn synth(args: &[String]) -> Result<bool, String> {
    let mut site = "all".to_owned();
    let mut seed = 1;
    let mut days = None;
    let mut load = None;
    let mut depths = "1,10,100,500,100000".to_owned();
    let mut instant = true;
    let mut list = 0;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = || args.next().cloned().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--seed" => seed = value()?.parse().map_err(|e| format!("--seed: {e}"))?,
            "--days" => days = Some(value()?.parse().map_err(|e| format!("--days: {e}"))?),
            "--load" => load = Some(value()?.parse().map_err(|e| format!("--load: {e}"))?),
            "--depths" => depths = value()?,
            "--no-instant" => instant = false,
            "--list" => list = value()?.parse().map_err(|e| format!("--list: {e}"))?,
            other if !other.starts_with("--") => other.clone_into(&mut site),
            other => return Err(format!("unknown option {other}")),
        }
    }
    let settings = settings(&depths, instant, list)?;
    let sites: Vec<&synth::Site> = synth::SITES
        .iter()
        .filter(|s| site == "all" || s.name == site)
        .collect();
    if sites.is_empty() {
        let names: Vec<&str> = synth::SITES.iter().map(|s| s.name).collect();
        return Err(format!("sites are {names:?}"));
    }
    for s in sites {
        let (days, load) = (days.unwrap_or(s.days), load.unwrap_or(s.load));
        println!(
            "\n== {}: {}; {days} days at load {load}, seed {seed}",
            s.name, s.about
        );
        let cluster = s.cluster();
        let work = s.workload(seed, days, load);
        describe(&cluster, &work, &Options::default());
        compare(&cluster, &work, &Options::default(), &settings, false)?;
    }
    Ok(true)
}

fn describe(cluster: &Cluster, work: &Workload, options: &Options) {
    let jobs = &work.jobs;
    let fitting = jobs.iter().filter(|j| cluster.fits(j)).count();
    let cancelled = jobs.iter().filter(|j| j.withdrawn.is_some()).count();
    let capped = jobs.iter().filter(|j| j.capped).count();
    let down: i64 = options.outages.iter().map(|o| o.1 - o.0).sum();
    println!(
        "{} jobs ({} never runnable, {cancelled} cancelled while waiting, {capped} cut at their limit), {} nodes, {} outages of {:.1} h in all",
        jobs.len(),
        jobs.len() - fitting,
        cluster.groups.iter().map(|g| g.count).sum::<u32>(),
        options.outages.len(),
        down as f64 / 3600.0,
    );
    for (why, n) in &work.skipped {
        println!("  left out: {n} rows {why}");
    }
}

/// Jobs that are big for the machines they run on.
fn is_large(cluster: &Cluster, job: &Job) -> bool {
    let Some(g) = cluster.groups.first() else {
        return false;
    };
    let nodes: u32 = cluster.groups.iter().map(|g| g.count).sum();
    if nodes > 1 {
        return job.nodes >= (nodes / 8).max(2);
    }
    job.cpus >= g.cores * g.threads / 2
        || job.mem_mb >= g.mem_mb / 2
        || job.gpus > 0
        || (g.gpus > 0 && job.shards >= g.units / 2)
}

struct Waits {
    jobs: usize,
    waited: usize,
    mean: f64,
    median: i64,
    p90: i64,
    p99: i64,
    max: i64,
    hours: f64,
    slowdown: f64,
}

/// Waiting times of the jobs that ran, under the starts given.
fn waits(work: &Workload, starts: &[Option<i64>], keep: impl Fn(&Job) -> bool) -> Waits {
    let mut list = Vec::new();
    let mut slowdown = 0.0;
    for (j, s) in work.jobs.iter().zip(starts) {
        if let Some(s) = s
            && j.withdrawn.is_none()
            && keep(j)
        {
            let w = (s - j.eligible).max(0);
            list.push(w);
            slowdown += ((w + j.runtime) as f64 / j.runtime.max(10) as f64).max(1.0);
        }
    }
    list.sort_unstable();
    let n = list.len().max(1) as f64;
    let total: i64 = list.iter().sum();
    Waits {
        jobs: list.len(),
        waited: list.iter().filter(|w| **w >= 1).count(),
        mean: total as f64 / n,
        median: quantile(&list, 0.5),
        p90: quantile(&list, 0.9),
        p99: quantile(&list, 0.99),
        max: list.last().copied().unwrap_or(0),
        hours: total as f64 / 3600.0,
        slowdown: slowdown / n,
    }
}

/// Core and memory use while at least one job waited, and core use over the whole span.
fn use_of(cluster: &Cluster, work: &Workload, starts: &[Option<i64>]) -> (f64, f64, f64) {
    let mut marks: Vec<(i64, i64, i64, i64)> = Vec::new();
    let (mut work_core_s, mut first, mut last) = (0.0, i64::MAX, i64::MIN);
    let threads = cluster.groups.first().map_or(1, |g| g.threads);
    for (j, s) in work.jobs.iter().zip(starts) {
        if !cluster.fits(j) {
            continue;
        }
        let waiting_until = s.or(j.withdrawn).unwrap_or(j.eligible);
        marks.push((j.eligible, 0, 0, 1));
        marks.push((waiting_until.max(j.eligible), 0, 0, -1));
        let Some(s) = s.filter(|_| j.withdrawn.is_none()) else {
            continue;
        };
        let cores = i64::from(j.nodes * j.cpus.div_ceil(threads));
        let mem = i64::from(j.nodes) * j.mem_mb as i64;
        marks.push((s, cores, mem, 0));
        marks.push((s + j.runtime, -cores, -mem, 0));
        work_core_s += cores as f64 * j.runtime as f64;
        first = first.min(j.eligible);
        last = last.max(s + j.runtime);
    }
    marks.sort_unstable();
    let total_mem: u64 = cluster
        .groups
        .iter()
        .map(|g| u64::from(g.count) * g.mem_mb)
        .sum();
    let (mut cores, mut mem, mut waiting, mut before) = (0, 0, 0, 0);
    let (mut while_cores, mut while_mem, mut while_time) = (0.0, 0.0, 0.0);
    for (at, c, m, w) in marks {
        let dt = (at - before) as f64;
        if waiting > 0 {
            while_cores += cores as f64 * dt;
            while_mem += mem as f64 * dt;
            while_time += dt;
        }
        before = at;
        cores += c;
        mem += m;
        waiting += w;
    }
    let share = |v: f64, of: f64| if of > 0.0 { 100.0 * v / of } else { 0.0 };
    let all = cluster.cores() as f64;
    (
        share(while_cores, while_time * all),
        share(while_mem, while_time * total_mem as f64),
        share(work_core_s, last.saturating_sub(first).max(1) as f64 * all),
    )
}

struct Row {
    name: String,
    starts: Vec<Option<i64>>,
    seconds: f64,
}

fn compare(
    cluster: &Cluster,
    work: &Workload,
    options: &Options,
    settings: &Settings,
    history: bool,
) -> Result<bool, String> {
    let mut rows = Vec::new();
    let real: Vec<Option<i64>> = work.jobs.iter().map(|j| j.real_start).collect();
    if history {
        rows.push(Row {
            name: "what happened".into(),
            starts: real.clone(),
            seconds: 0.0,
        });
    }
    for kind in settings.policies() {
        let begun = Instant::now();
        let starts = replay::play(cluster, work, kind, options)?;
        rows.push(Row {
            name: kind.to_string(),
            starts,
            seconds: begun.elapsed().as_secs_f64(),
        });
    }

    println!(
        "\n{:<22}{:>8}{:>8}{:>9}{:>8}{:>9}{:>9}{:>10}{:>9}{:>10}{:>8}{:>8}{:>8}{:>7}",
        "policy",
        "jobs",
        "waited",
        "mean s",
        "p50 s",
        "p90 s",
        "p99 s",
        "max s",
        "total h",
        "slowdown",
        "cpu%wt",
        "mem%wt",
        "cpu%",
        "run s"
    );
    for row in &rows {
        let w = waits(work, &row.starts, |_| true);
        let (cpu_wait, mem_wait, cpu_all) = use_of(cluster, work, &row.starts);
        println!(
            "{:<22}{:>8}{:>8}{:>9.1}{:>8}{:>9}{:>9}{:>10}{:>9.1}{:>10.2}{:>8.1}{:>8.1}{:>8.1}{:>7.1}",
            row.name,
            w.jobs,
            w.waited,
            w.mean,
            w.median,
            w.p90,
            w.p99,
            w.max,
            w.hours,
            w.slowdown,
            cpu_wait,
            mem_wait,
            cpu_all,
            row.seconds
        );
    }
    println!("\nlarge jobs only");
    println!(
        "{:<22}{:>8}{:>8}{:>9}{:>8}{:>9}{:>9}{:>10}{:>9}{:>10}",
        "policy",
        "jobs",
        "waited",
        "mean s",
        "p50 s",
        "p90 s",
        "p99 s",
        "max s",
        "total h",
        "slowdown"
    );
    for row in &rows {
        let w = waits(work, &row.starts, |j| is_large(cluster, j));
        println!(
            "{:<22}{:>8}{:>8}{:>9.1}{:>8}{:>9}{:>9}{:>10}{:>9.1}{:>10.2}",
            row.name, w.jobs, w.waited, w.mean, w.median, w.p90, w.p99, w.max, w.hours, w.slowdown
        );
    }

    let base_name = if history {
        "what happened"
    } else {
        "Slurm model"
    };
    let base = rows
        .iter()
        .find(|r| r.name == base_name)
        .map(|r| r.starts.clone());
    if let Some(base) = base {
        who_loses(cluster, work, &base, base_name, &rows);
        if settings.list > 0 {
            movers(work, &base, base_name, &rows, settings.list);
        }
    }
    if history {
        fidelity(work, &real, &rows);
    }
    Ok(true)
}

/// Jobs that start later than under the baseline, and by how much.
fn who_loses(
    cluster: &Cluster,
    work: &Workload,
    base: &[Option<i64>],
    base_name: &str,
    rows: &[Row],
) {
    println!("\njobs that start later than in \"{base_name}\"");
    println!(
        "{:<22}{:>8}{:>10}{:>9}{:>9}{:>10}{:>9} |{:>8}{:>9}{:>10}{:>9}{:>9}",
        "policy",
        "later",
        "median s",
        "p90 s",
        "p99 s",
        "max s",
        "hours",
        "large",
        "median s",
        "p90 s",
        "max s",
        "hours"
    );
    for row in rows.iter().filter(|r| r.name != base_name) {
        let delays = |large_only: bool| -> Vec<i64> {
            let mut d: Vec<i64> = (work.jobs.iter().zip(base).zip(&row.starts))
                .filter(|((j, _), _)| {
                    j.withdrawn.is_none() && (!large_only || is_large(cluster, j))
                })
                .filter_map(|((_, b), s)| Some(s.as_ref()? - b.as_ref()?))
                .filter(|d| *d > 1)
                .collect();
            d.sort_unstable();
            d
        };
        let (all, large) = (delays(false), delays(true));
        let hours = |d: &[i64]| d.iter().sum::<i64>() as f64 / 3600.0;
        println!(
            "{:<22}{:>8}{:>10}{:>9}{:>9}{:>10}{:>9.1} |{:>8}{:>9}{:>10}{:>9}{:>9.1}",
            row.name,
            all.len(),
            quantile(&all, 0.5),
            quantile(&all, 0.9),
            quantile(&all, 0.99),
            all.last().copied().unwrap_or(0),
            hours(&all),
            large.len(),
            quantile(&large, 0.5),
            quantile(&large, 0.9),
            large.last().copied().unwrap_or(0),
            hours(&large),
        );
    }
}

/// The jobs that gain and lose most under each policy, by name.
fn movers(work: &Workload, base: &[Option<i64>], base_name: &str, rows: &[Row], count: usize) {
    for row in rows.iter().filter(|r| r.name != base_name) {
        let mut moved: Vec<(i64, &Job, i64)> = (work.jobs.iter().zip(base).zip(&row.starts))
            .filter(|((j, _), _)| j.withdrawn.is_none())
            .filter_map(|((j, b), s)| {
                let (b, s) = (b.as_ref()?, s.as_ref()?);
                Some((s - b, j, b - j.eligible))
            })
            .filter(|m| m.0 != 0)
            .collect();
        moved.sort_by_key(|m| (m.0, m.1.id.len(), &m.1.id));
        let winners = moved.iter().take(count).take_while(|m| m.0 < 0);
        let losers = moved.iter().rev().take(count).take_while(|m| m.0 > 0);
        println!("\n{}: biggest changes against \"{base_name}\"", row.name);
        println!(
            "{:<14}{:>10}{:>10}{:>7}{:>6}{:>9}{:>6}{:>7}{:>10}{:>10}",
            "job",
            "waits s",
            "change s",
            "nodes",
            "cpus",
            "mem MB",
            "gpus",
            "shards",
            "limit s",
            "ran s"
        );
        for (change, j, waited) in winners.chain(losers) {
            println!(
                "{:<14}{:>10}{:>+10}{:>7}{:>6}{:>9}{:>6}{:>7}{:>10}{:>10}",
                j.id,
                waited + change,
                change,
                j.nodes,
                j.cpus,
                j.mem_mb,
                j.gpus,
                j.shards,
                j.limit,
                j.runtime
            );
        }
    }
}

/// How close each policy comes to what really happened, job by job.
fn fidelity(work: &Workload, real: &[Option<i64>], rows: &[Row]) {
    println!("\nshare of jobs whose start is within this of the real one");
    println!(
        "{:<22}{:>8}{:>8}{:>8}{:>8}{:>10}{:>10}",
        "policy", "1 s", "10 s", "60 s", "600 s", "earlier", "later"
    );
    for row in rows.iter().filter(|r| r.name != "what happened") {
        let diffs: Vec<i64> = (work.jobs.iter().zip(real).zip(&row.starts))
            .filter(|((j, _), _)| j.withdrawn.is_none())
            .filter_map(|((_, r), s)| Some(s.as_ref()? - r.as_ref()?))
            .collect();
        let n = diffs.len().max(1) as f64;
        let within = |t: i64| 100.0 * diffs.iter().filter(|d| d.abs() <= t).count() as f64 / n;
        let earlier = diffs.iter().filter(|d| **d < -60).count();
        let later = diffs.iter().filter(|d| **d > 60).count();
        println!(
            "{:<22}{:>7.1}%{:>7.1}%{:>7.1}%{:>7.1}%{:>10}{:>10}",
            row.name,
            within(1),
            within(10),
            within(60),
            within(600),
            earlier,
            later
        );
    }
}
