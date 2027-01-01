//! Paired Format 7 measurements. Read both systems from one observation.

use super::WIDTH;
use crate::canvas::{Align, Canvas, Log, Look, Theme};
use crate::data::{Problem, Results, Table};

struct Pair {
    purr: f64,
    slurm: f64,
}

fn read(table: &Table, key: &str, metric: &str, purr: &str, slurm: &str) -> Result<Pair, Problem> {
    let wanted = [(key, metric)];
    let mut rows = table.matching(&wanted);
    let row = rows
        .next()
        .ok_or_else(|| Problem(format!("missing {metric}")))?;
    if rows.next().is_some() {
        return Err(Problem(format!("duplicate {metric}")));
    }
    let pair = Pair {
        purr: row.number(purr)?,
        slurm: row.number(slurm)?,
    };
    if ![pair.purr, pair.slurm]
        .iter()
        .all(|v| v.is_finite() && *v >= 0.0)
    {
        return Err(Problem(format!("invalid measurement for {metric}")));
    }
    Ok(pair)
}

fn paired(table: &Table, metric: &str) -> Result<Pair, Problem> {
    read(table, "metric", metric, "purr", "slurm_25_11_2")
}

const PURR: f64 = 729.0;
const SLURM: f64 = WIDTH - 5.0;

fn columns(c: &mut Canvas, y: f64) {
    c.dot(PURR - 45.0, y - 4.0, c.theme.accent);
    c.text(PURR, y, Align::End, Look::Value, "purr");
    c.ring(SLURM - 112.0, y - 4.0, c.theme.gray);
    c.text(SLURM, y, Align::End, Look::Value, "Slurm 25.11.2");
}

fn values(c: &mut Canvas, y: f64, label: &str, pair: &Pair, places: usize, unit: &str) {
    let left = format!("{:.places$} {unit}", pair.purr);
    let right = format!("{:.places$} {unit}", pair.slurm);
    c.text(2.0, y, Align::Start, Look::Label, label);
    c.text(PURR, y, Align::End, Look::Value, &left);
    c.text(SLURM, y, Align::End, Look::Label, &right);
    c.describe(&format!(
        "{label} measured {left} for purr and {right} for Slurm."
    ));
}

pub(crate) fn latency(results: &Results, theme: &'static Theme) -> Result<String, Problem> {
    let idle = results.table("idle-5round.tsv")?;
    let queue = results.table("squeue-columnar-10k.tsv")?;
    let mpi = results.table("mpi-purr-vs-slurm.tsv")?;
    let cluster = results.table("cluster-64node-vs-slurm.tsv")?;
    let disk = results.table("nvme-qd1-and-burst.tsv")?;
    let rows = [
        (
            "Run true on one node",
            read(
                &idle,
                "metric",
                "srun_true_p50_ms",
                "purr_median",
                "slurm_tuned_median",
            )?,
        ),
        (
            "List 10,000 jobs",
            read(
                &queue,
                "workload",
                "squeue_default_10k",
                "purr_squeue_10k_p50_ms",
                "slurm_squeue_10k_p50_ms",
            )?,
        ),
        (
            "Start 16 ranks with PMI-2",
            paired(&mpi, "mpi_4node_16rank_pmi2_fence_p50_ms")?,
        ),
        (
            "Run true on 64 nodes",
            paired(&cluster, "cluster64_srun_64rank_p50_ms")?,
        ),
        (
            "Broadcast 1 MiB to 64 nodes",
            paired(&cluster, "cluster64_sbcast_1mib_p50_ms")?,
        ),
        (
            "Submit one job on NVMe",
            paired(&disk, "nvme_qd1_durable_sbatch_p50_ms")?,
        ),
    ];
    let scale = Log {
        values: (1.0, 3000.0),
        places: (231.0, 602.0),
    };
    let mut c = Canvas::new(theme, WIDTH, 308.0);
    c.heading(
        "How long a command takes",
        "Median time on one host, including the 64-node tests. Each grid step is 10× longer.",
    );
    columns(&mut c, 72.0);
    for tick in scale.tens() {
        let x = scale.at(tick);
        c.rule((x, 82.0), (x, 298.0), theme.grid);
        c.text(x, 72.0, Align::Middle, Look::Note, &format!("{tick} ms"));
    }
    for (i, (label, pair)) in rows.iter().enumerate() {
        if [pair.purr, pair.slurm]
            .iter()
            .any(|v| !(scale.values.0..=scale.values.1).contains(v))
        {
            return Err(Problem(format!("{label} falls outside the latency axis")));
        }
        let y = 100.0 + 36.0 * i as f64;
        let p = scale.at(pair.purr);
        let s = scale.at(pair.slurm);
        c.line(&[(p, y), (s, y)], theme.base);
        c.dot(p, y, theme.accent);
        c.ring(s, y, theme.gray);
        values(&mut c, y + 4.5, label, pair, 2, "ms");
    }
    Ok(c.finish())
}

/// Each pair shares a zero baseline and a scale local to the row.
fn bars(c: &mut Canvas, y: f64, label: &str, pair: &Pair, places: usize, unit: &str) {
    let max = pair.purr.max(pair.slurm);
    if max > 0.0 {
        for (v, dy, color) in [
            (pair.purr, -10.0, c.theme.accent),
            (pair.slurm, 2.0, c.theme.gray),
        ] {
            if v > 0.0 {
                c.draw_bar(240.0, y + dy, 360.0 * v / max, 8.0, color);
            }
        }
    }
    values(c, y + 4.5, label, pair, places, unit);
}

pub(crate) fn cluster(results: &Results, theme: &'static Theme) -> Result<String, Problem> {
    let table = results.table("cluster-64node-vs-slurm.tsv")?;
    let mut c = Canvas::new(theme, WIDTH, 337.0);
    c.heading(
        "64 node daemons on one host",
        "Compare bars within a row. Shorter is better except for queries per second.",
    );
    columns(&mut c, 73.0);
    let rows = [
        (
            "Cold start to all nodes idle",
            "cluster64_cold_boot_all_idle_ms",
            1,
            "ms",
        ),
        (
            "Launch 64 ranks · median",
            "cluster64_srun_64rank_p50_ms",
            2,
            "ms",
        ),
        (
            "Broadcast 1 MiB · median",
            "cluster64_sbcast_1mib_p50_ms",
            2,
            "ms",
        ),
        (
            "Finish 256 two-node jobs",
            "cluster64_256_multinode_gang_makespan_s",
            3,
            "s",
        ),
        (
            "Daemon memory · total PSS",
            "cluster64_total_daemon_pss_mb",
            2,
            "MB",
        ),
        (
            "Queue queries · 32 clients",
            "cluster64_32client_squeue_qps",
            1,
            "queries/s",
        ),
    ];
    for (i, (label, metric, places, unit)) in rows.iter().enumerate() {
        bars(
            &mut c,
            101.0 + 42.0 * i as f64,
            label,
            &paired(&table, metric)?,
            *places,
            unit,
        );
    }
    Ok(c.finish())
}

pub(crate) fn gpu(results: &Results, theme: &'static Theme) -> Result<String, Problem> {
    let table = results.table("gpu-purr-vs-slurm.tsv")?;
    let whole = paired(&table, "concurrent_4x1gb_cuda_makespan_vs_whole_gpu_s")?;
    let shard = paired(&table, "concurrent_4x1gb_cuda_makespan_vs_slurm_shard_s")?;
    if whole.purr.to_bits() != shard.purr.to_bits() {
        return Err(Problem("inconsistent purr GPU baseline".to_owned()));
    }
    let mut c = Canvas::new(theme, WIDTH, 315.0);
    c.heading(
        "Four CUDA jobs on one RTX PRO 6000",
        "Elapsed time until all four 1 GiB jobs finish. Shards let the jobs share the card.",
    );
    let max = whole.slurm.max(shard.slurm).max(shard.purr);
    if max == 0.0 {
        return Err(Problem("missing GPU durations".to_owned()));
    }
    for (i, (label, v, color)) in [
        ("purr · enforced shards", shard.purr, theme.accent),
        ("Slurm · shards", shard.slurm, theme.gray),
        ("Slurm · whole card per job", whole.slurm, theme.gray),
    ]
    .iter()
    .enumerate()
    {
        let y = 75.0 + 34.0 * i as f64;
        let length = 550.0 * v / max;
        c.text(2.0, y + 4.5, Align::Start, Look::Label, label);
        c.draw_bar(221.0, y - 7.0, length, 14.0, color);
        c.text(
            234.0 + length,
            y + 4.5,
            Align::Start,
            Look::Value,
            &format!("{v:.3} s"),
        );
        c.describe(&format!("{label} took {v:.3} seconds."));
    }
    c.rule((0.0, 172.0), (WIDTH, 172.0), theme.grid);
    c.text(
        2.0,
        202.0,
        Align::Start,
        Look::Value,
        "Single CUDA step · 15 rounds · compare within each row",
    );
    columns(&mut c, 202.0);
    bars(
        &mut c,
        236.0,
        "Median",
        &paired(&table, "srun_gpu_cuda_kernel_p50_ms")?,
        2,
        "ms",
    );
    bars(
        &mut c,
        280.0,
        "95th percentile",
        &paired(&table, "srun_gpu_cuda_kernel_p95_ms")?,
        2,
        "ms",
    );
    Ok(c.finish())
}

pub(crate) fn durability(results: &Results, theme: &'static Theme) -> Result<String, Problem> {
    let table = results.table("nvme-qd1-and-burst.tsv")?;
    let mut c = Canvas::new(theme, WIDTH, 332.0);
    c.heading("What it costs to wait for disk", "On btrfs and NVMe, purr syncs its log before replying. Slurm acknowledged from memory in this run.");
    columns(&mut c, 76.0);
    c.text(
        2.0,
        76.0,
        Align::Start,
        Look::Note,
        "Compare bars within a row",
    );
    bars(
        &mut c,
        106.0,
        "One submission · median",
        &paired(&table, "nvme_qd1_durable_sbatch_p50_ms")?,
        2,
        "ms",
    );
    bars(
        &mut c,
        149.0,
        "Finish 1,000 jobs",
        &paired(&table, "nvme_burst_1000_makespan_s")?,
        3,
        "s",
    );
    c.rule((0.0, 180.0), (WIDTH, 180.0), theme.grid);
    c.text(
        2.0,
        210.0,
        Align::Start,
        Look::Value,
        "Jobs recovered after killing the controller immediately after 200 acknowledgements",
    );
    c.text(
        2.0,
        232.0,
        Align::Start,
        Look::Note,
        "Each filled square represents 10 recovered jobs.",
    );
    let lost = paired(&table, "nvme_sigkill_200_acked_jobs_lost")?;
    for (i, (label, missing, color)) in [
        ("purr", lost.purr, theme.accent),
        ("Slurm", lost.slurm, theme.gray),
    ]
    .iter()
    .enumerate()
    {
        if *missing > 200.0 || missing % 10.0 != 0.0 {
            return Err(Problem(format!("cannot show {missing} lost jobs in tens")));
        }
        let kept = 200 - *missing as usize;
        let y = 260.0 + 36.0 * i as f64;
        c.text(2.0, y + 5.0, Align::Start, Look::Label, label);
        for j in 0..20 {
            let x = 108 + j * 31;
            let fill = if j * 10 < kept { color } else { "none" };
            c.raw(&format!(r#"<rect x="{x}" y="{}" width="20" height="20" rx="3" fill="{fill}" stroke="{color}"/>"#, y - 10.0));
        }
        c.text(
            SLURM,
            y + 5.0,
            Align::End,
            Look::Value,
            &format!("{kept} of 200"),
        );
        c.describe(&format!("{label} recovered {kept} of 200 accepted jobs."));
    }
    Ok(c.finish())
}
