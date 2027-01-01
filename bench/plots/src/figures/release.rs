//! The figures of the release that the documentation is about.

use super::WIDTH;
use crate::canvas::{Align, Canvas, Log, Look, Theme, count, time};
use crate::data::{Problem, Results, Table};

/// How many times `slurm` is `purr`, as people say it.
fn times(purr: f64, slurm: f64) -> String {
    let factor = slurm / purr;
    if factor < 9.95 {
        format!("{factor:.1}×")
    } else {
        format!("{factor:.0}×")
    }
}

fn median(table: &Table, system: &str, metric: &str) -> Result<f64, Problem> {
    table.mean(&[("metric", metric), ("system", system)], "p50")
}

/// What somebody does, how, and the name of the measurement.
const WAITS: [(&str, &str, &str); 6] = [
    ("Submit a job", "sbatch", "sbatch_sequential_latency_live"),
    ("Run a command", "srun true", "srun_true_latency"),
    (
        "Start the next job",
        "when the one before it ends",
        "submit_to_start_idle_back_to_back",
    ),
    (
        "Fill a gap",
        "a small job beside a large one that waits",
        "submit_to_start_behind_blocked_job",
    ),
    ("List 10,000 jobs", "squeue", "squeue_all"),
    ("Look up one of them", "squeue -j", "squeue_one_job"),
];

pub(crate) fn latency(results: &Results, theme: &'static Theme) -> Result<String, Problem> {
    const TOP: f64 = 112.0;
    const PITCH: f64 = 45.0;
    const SCALE: Log = Log {
        values: (0.3, 50_000.0),
        places: (306.0, 716.0),
    };
    let table = results.table("commands.tsv")?;
    let bottom = TOP + PITCH * (WAITS.len() as f64 - 0.5);
    let mut c = Canvas::new(theme, WIDTH, bottom + 32.0);
    c.heading(
        "How long you wait",
        "Median of three rounds with the state on an NVMe disk. Each line to the right is ten times as long.",
    );
    for (x, name) in [
        (5.0, "purr"),
        (75.0, "Slurm, tuned"),
        (192.0, "Slurm, default"),
    ] {
        mark(&mut c, x, 68.0, name);
        c.text(x + 13.0, 72.5, Align::Start, Look::Label, name);
    }
    c.text(
        WIDTH,
        72.5,
        Align::End,
        Look::Note,
        "faster than tuned Slurm",
    );
    for value in SCALE.tens() {
        let x = SCALE.at(value);
        c.rule((x, TOP - 20.0), (x, bottom), theme.grid);
        let name = if value < 1000.0 {
            format!("{value} ms")
        } else {
            format!("{} s", value / 1000.0)
        };
        c.text(x, bottom + 20.0, Align::Middle, Look::Note, &name);
    }
    for (i, (what, how, metric)) in WAITS.iter().enumerate() {
        let y = TOP + PITCH * i as f64;
        c.text(0.0, y + 1.0, Align::Start, Look::Label, what);
        c.text(0.0, y + 17.0, Align::Start, Look::Note, how);
        let y = y + 4.0;
        let purr = median(&table, "purr", metric)?;
        let tuned = median(&table, "tuned", metric)?;
        let default = median(&table, "slurm", metric)?;
        let (least, most) = (purr.min(tuned).min(default), purr.max(tuned).max(default));
        c.line(&[(SCALE.at(least), y), (SCALE.at(most), y)], theme.grid);
        mark(&mut c, SCALE.at(default), y, "Slurm, default");
        mark(&mut c, SCALE.at(tuned), y, "Slurm, tuned");
        mark(&mut c, SCALE.at(purr), y, "purr");
        c.text(
            SCALE.at(least) - 13.0,
            y + 4.5,
            Align::End,
            Look::Value,
            &time(least),
        );
        c.text(
            SCALE.at(most) + 13.0,
            y + 4.5,
            Align::Start,
            Look::Label,
            &time(most),
        );
        let gain = times(purr, tuned);
        c.text(WIDTH, y + 4.5, Align::End, Look::Value, &gain);
        c.describe(&format!(
            "{what} ({how}): purr {}, tuned Slurm {}, default Slurm {}, {gain} faster than tuned.",
            time(purr),
            time(tuned),
            time(default)
        ));
    }
    Ok(c.finish())
}

fn mark(c: &mut Canvas, x: f64, y: f64, name: &str) {
    let theme = c.theme;
    match name {
        "purr" => c.dot(x, y, theme.accent),
        "Slurm, tuned" => c.dot(x, y, theme.gray),
        _ => c.ring(x, y, theme.gray),
    }
}

pub(crate) fn load(results: &Results, theme: &'static Theme) -> Result<String, Problem> {
    const SCALE: Log = Log {
        values: (0.3, 2_000.0),
        places: (226.0, 790.0),
    };
    let table = results.table("commands.tsv")?;
    let queries = results.table("queries.tsv")?;
    let rate = |system| queries.mean(&[("system", system)], "queries_per_s");
    let (ours, theirs) = (rate("purr")?, rate("tuned")?);
    let mut c = Canvas::new(theme, WIDTH, 262.0);
    c.heading(
        "When everybody looks at the queue",
        &format!(
            "Sixteen clients list 5,000 jobs without a pause: purr answers {} lists a second, tuned Slurm {}. What does everyone else notice?",
            count(ours),
            count(theirs)
        ),
    );
    c.ring(5.0, 68.0, theme.base);
    c.text(18.0, 72.5, Align::Start, Look::Label, "quiet");
    c.dot(75.0, 68.0, theme.accent);
    c.dot(87.0, 68.0, theme.gray);
    c.text(
        100.0,
        72.5,
        Align::Start,
        Look::Label,
        "while the sixteen ask",
    );
    for value in SCALE.tens() {
        let x = SCALE.at(value);
        c.rule((x, 92.0), (x, 232.0), theme.grid);
        let name = if value < 1000.0 {
            format!("{value} ms")
        } else {
            "1 s".to_owned()
        };
        c.text(x, 252.0, Align::Middle, Look::Note, &name);
    }
    let rows = [
        ("Submit a job", "sbatch", 104.0),
        ("Run a command", "srun", 176.0),
    ];
    for (what, metric, top) in rows {
        c.text(0.0, top + 4.5, Align::Start, Look::Label, what);
        for (i, (system, name, color)) in [
            ("purr", "purr", theme.accent),
            ("tuned", "Slurm, tuned", theme.gray),
        ]
        .into_iter()
        .enumerate()
        {
            let y = top + 26.0 * i as f64;
            let calm = median(&table, system, &format!("calm_{metric}"))?;
            let busy = median(&table, system, &format!("storm_{metric}"))?;
            c.text(200.0, y + 4.5, Align::End, Look::Note, name);
            let (from, to) = (SCALE.at(calm), SCALE.at(busy));
            c.line(&[(from, y), (to, y)], color);
            c.ring(from, y, theme.base);
            c.dot(to, y, color);
            let close = (to - from).abs() < 40.0;
            if !close {
                c.text(from - 13.0, y + 4.5, Align::End, Look::Label, &time(calm));
            }
            c.text(to + 13.0, y + 4.5, Align::Start, Look::Value, &time(busy));
            c.describe(&format!(
                "{what}, {name}: {} when quiet, {} under load.",
                time(calm),
                time(busy)
            ));
        }
    }
    Ok(c.finish())
}

/// The same two commands with the state of both systems on different file systems.
pub(crate) fn storage(results: &Results, theme: &'static Theme) -> Result<String, Problem> {
    let table = results.table("storage.tsv")?;
    let mut c = Canvas::new(theme, WIDTH, 246.0);
    c.heading(
        "Your disk decides what certainty costs",
        "purr waits until the disk has a job before it says yes. Slurm answers from memory, and writes it down seconds later.",
    );
    let panels = [
        ("Submit a job", "sbatch_sequential_latency_live", 0.0, 8.0),
        (
            "Run a command",
            "srun_true_latency",
            WIDTH / 2.0 + 12.0,
            32.0,
        ),
    ];
    for (what, metric, left, most) in panels {
        let start = left + 112.0;
        let room = WIDTH / 2.0 - 12.0 - 112.0 - 62.0;
        c.text(left, 78.0, Align::Start, Look::Value, what);
        c.rule((start, 90.0), (start, 236.0), theme.base);
        for (i, (disk, name)) in [
            ("tmpfs", "In memory"),
            ("xfs", "XFS, NVMe"),
            ("btrfs", "Btrfs, NVMe"),
        ]
        .into_iter()
        .enumerate()
        {
            let y = 96.0 + 48.0 * i as f64;
            c.text(start - 12.0, y + 21.0, Align::End, Look::Label, name);
            for (j, (system, color)) in [("purr", theme.accent), ("tuned", theme.gray)]
                .into_iter()
                .enumerate()
            {
                let wanted = [("metric", metric), ("system", system), ("disk", disk)];
                let ms = table.mean(&wanted, "p50")?;
                if ms > most {
                    return Err(Problem(format!("{metric} on {disk} is off the axis")));
                }
                let y = y + 17.0 * j as f64;
                let length = ms / most * room;
                c.draw_bar(start, y, length, 15.0, color);
                let look = if j == 0 { Look::Value } else { Look::Label };
                c.text(
                    start + length + 8.0,
                    y + 12.0,
                    Align::Start,
                    look,
                    &time(ms),
                );
                let who = if j == 0 { "purr" } else { "tuned Slurm" };
                c.describe(&format!("{what}, {name}, {who}: {}.", time(ms)));
            }
        }
    }
    c.dot(WIDTH - 158.0, 73.5, theme.accent);
    c.text(WIDTH - 146.0, 78.0, Align::Start, Look::Label, "purr");
    c.dot(WIDTH - 96.0, 73.5, theme.gray);
    c.text(WIDTH, 78.0, Align::End, Look::Label, "Slurm, tuned");
    Ok(c.finish())
}

pub(crate) fn footprint(results: &Results, theme: &'static Theme) -> Result<String, Problem> {
    let table = results.table("footprint.tsv")?;
    let size = results.table("size.tsv")?;
    let of = |queue: &str, column: &str| -> Result<[f64; 2], Problem> {
        let one = |system| table.mean(&[("system", system), ("metric", queue)], column);
        Ok([one("purr")?, one("tuned")?])
    };
    let daemons = |system| size.mean(&[("system", system)], "daemons");
    let panels = [
        (
            "Memory, empty queue",
            "MB",
            of("footprint_empty", "memory_mb")?,
        ),
        (
            "Memory, 10,000 jobs",
            "MB",
            of("footprint_queue", "memory_mb")?,
        ),
        (
            "Wakes up when idle",
            "times a second",
            of("footprint_empty", "wakeups_per_s")?,
        ),
        (
            "Daemons to look after",
            "with accounting",
            [daemons("purr")?, daemons("slurm")?],
        ),
    ];
    Ok(super::footprint::panels(
        theme,
        "Easy to forget about",
        "One controller and one node on the same machine, with nothing to do.",
        &panels,
    ))
}

/// The 64 nodes: one scale for everything, which is how many times better purr did.
pub(crate) fn cluster(results: &Results, theme: &'static Theme) -> Result<String, Problem> {
    const ROWS: [(&str, &str, bool, usize, &str); 6] = [
        (
            "Launch 64 ranks",
            "cluster64_srun_64rank_p50_ms",
            false,
            0,
            "ms",
        ),
        (
            "Answer queue queries",
            "cluster64_32client_squeue_qps",
            true,
            0,
            "/s",
        ),
        (
            "Memory of all daemons",
            "cluster64_total_daemon_pss_mb",
            false,
            0,
            "MB",
        ),
        (
            "Finish 256 two-node jobs",
            "cluster64_256_multinode_gang_makespan_s",
            false,
            2,
            "s",
        ),
        (
            "Send 1 MiB to every node",
            "cluster64_sbcast_1mib_p50_ms",
            false,
            0,
            "ms",
        ),
        (
            "Start the whole cluster",
            "cluster64_cold_boot_all_idle_ms",
            false,
            0,
            "ms",
        ),
    ];
    let table = results.table("cluster-64node-vs-slurm.tsv")?;
    let scale = Log {
        values: (1.0, 40.0),
        places: (218.0, 610.0),
    };
    let mut c = Canvas::new(theme, WIDTH, 322.0);
    c.heading(
        "64 nodes, and how many times better",
        "Real daemons and TCP connections, all on one machine. The line on the left is Slurm 25.11.2.",
    );
    c.text(746.0, 72.0, Align::End, Look::Value, "purr");
    c.text(WIDTH, 72.0, Align::End, Look::Label, "Slurm");
    for value in [1.0, 2.0, 5.0, 10.0, 20.0] {
        let x = scale.at(value);
        let color = if value > 1.0 { theme.grid } else { theme.gray };
        c.rule((x, 84.0), (x, 314.0), color);
        let name = if value > 1.0 {
            format!("{value}×")
        } else {
            "the same".to_owned()
        };
        c.text(x, 72.0, Align::Middle, Look::Note, &name);
    }
    for (i, (what, metric, more_is_better, places, unit)) in ROWS.into_iter().enumerate() {
        let y = 102.0 + 39.0 * i as f64;
        let wanted = [("metric", metric)];
        let purr = table.mean(&wanted, "purr")?;
        let slurm = table.mean(&wanted, "slurm_25_11_2")?;
        let factor = if more_is_better {
            purr / slurm
        } else {
            slurm / purr
        };
        if !(scale.values.0..=scale.values.1).contains(&factor) {
            return Err(Problem(format!("{what} is off the axis")));
        }
        let x = scale.at(factor);
        c.text(0.0, y + 4.5, Align::Start, Look::Label, what);
        c.line(&[(scale.places.0, y), (x, y)], theme.accent);
        c.dot(x, y, theme.accent);
        let gain = times(1.0, factor);
        c.text(x + 13.0, y + 4.5, Align::Start, Look::Value, &gain);
        let shown = |value: f64| match places {
            0 => format!("{} {unit}", count(value)),
            _ => format!("{value:.places$} {unit}"),
        };
        let (ours, theirs) = (shown(purr), shown(slurm));
        c.text(746.0, y + 4.5, Align::End, Look::Value, &ours);
        c.text(WIDTH, y + 4.5, Align::End, Look::Label, &theirs);
        c.describe(&format!("{what}: purr {ours}, Slurm {theirs}, {gain}."));
    }
    Ok(c.finish())
}

pub(crate) fn shards(results: &Results, theme: &'static Theme) -> Result<String, Problem> {
    let table = results.table("gpu-purr-vs-slurm.tsv")?;
    let value = |metric: &str, system: &str| table.mean(&[("metric", metric)], system);
    let (whole, shard) = (
        "concurrent_4x1gb_cuda_makespan_vs_whole_gpu_s",
        "concurrent_4x1gb_cuda_makespan_vs_slurm_shard_s",
    );
    let rows = [
        (
            "purr, shards",
            "memory limits enforced",
            value(shard, "purr")?,
        ),
        (
            "Slurm, shards",
            "counted, not enforced",
            value(shard, "slurm_25_11_2")?,
        ),
        (
            "Slurm, whole card",
            "one job after another",
            value(whole, "slurm_25_11_2")?,
        ),
    ];
    let most = rows.iter().map(|row| row.2).fold(1.0, f64::max);
    let mut c = Canvas::new(theme, WIDTH, 196.0);
    c.heading(
        "Four small jobs on one large card",
        "Seconds until all four CUDA jobs of 1 GiB are over, on an RTX PRO 6000.",
    );
    c.rule((170.0, 60.0), (170.0, 188.0), theme.base);
    for (i, (name, more, seconds)) in rows.into_iter().enumerate() {
        let y = 66.0 + 42.0 * i as f64;
        let color = if i == 0 { theme.accent } else { theme.gray };
        let length = seconds / most * 610.0;
        c.text(158.0, y + 11.0, Align::End, Look::Label, name);
        c.text(158.0, y + 27.0, Align::End, Look::Note, more);
        c.draw_bar(170.0, y + 3.0, length, 22.0, color);
        let shown = format!("{seconds:.1} s");
        c.text(180.0 + length, y + 18.5, Align::Start, Look::Value, &shown);
        c.describe(&format!("{name}, {more}: {shown}."));
    }
    Ok(c.finish())
}
