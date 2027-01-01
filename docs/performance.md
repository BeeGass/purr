# Performance

The released purr 0.2.2 finished 1,000 independent short jobs in 2.05 seconds
on our XFS setup. Tuned Slurm 25.11.2 took 3.37 seconds. Slurm accepted a
1,000-task array sooner, and on a different drive with Btrfs it accepted
individual jobs sooner too. These experiments measured one host.

For the current checkout, [compare against stock and tuned Slurm](../bench/README.md#test-against-stock-and-tuned-slurm)
with `just bench-slurm`. The test uses identical workload sizes and checks
individual rounds and latency ranks. The historical release tables below
use different sample counts and cannot establish a pass for a new build.

The [controller experiments](controller-experiments.md) replay identical
arrivals through alternative queue policies. They measure scheduling
outcomes and estimator costs separately from these live client timings.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/figures/latency-dark.svg">
  <img src="../.assets/figures/latency-light.svg" width="100%" alt="How long six everyday things take with purr, with Slurm tuned for quick starts and with Slurm as it comes. The first table below has the numbers.">
</picture>

- [Waiting](#waiting)
- [Many short jobs](#many-short-jobs)
- [When everybody asks](#when-everybody-asks)
- [Your disk decides](#your-disk-decides)
- [After a crash](#after-a-crash)
- [What it costs to have it](#what-it-costs-to-have-it)
- [Large clusters](#large-clusters)
- [Sharing a card](#sharing-a-card)
- [Where purr is not ahead](#where-purr-is-not-ahead)
- [How it was measured](#how-it-was-measured), and how to do it yourself

**Slurm, default** uses the packaged scheduler settings. **Slurm, tuned**
checks for backfill every second, sets `batch_sched_delay=0` and runs
`/usr/bin/true` as its epilog. These changes help some workloads and hurt
others. Both columns use the same [test adapter](../bench/adapter-slurm.sh).

## Waiting

Each value is the arithmetic mean of the round medians. The two job-start
rows used two rounds apiece. The other commands used three. Both systems
stored state on the same XFS volume.

| Mean of round medians, ms | purr | Slurm, tuned | Slurm, default |
|---|--:|--:|--:|
| `sbatch` returns | **0.96** | 1.24 | 1.20 |
| `srun true` has run | **5.0** | 24.6 | 14.3 |
| Submission to script start, back-to-back jobs | **4.1** | 427 | 2,980 |
| A small job starts beside a large one that waits | **15** | 444 | 24,000 |
| `squeue` with 10,000 jobs in the queue | **11** | 27 | 28 |
| `squeue -j` for one of them | **0.69** | 1.20 | 1.19 |
| `scontrol show job` for one of them | **0.80** | 1.21 | 1.19 |
| `scancel` of a waiting job | **0.79** | 1.04 | 1.01 |
| `squeue` with an empty queue | **0.65** | 1.00 | 1.00 |

The back-to-back test waits for an empty queue before submitting the next job.
Its timer starts at submission and ends at a timestamp written by the script.
The wait for the preceding job to finish falls outside that interval.

Launching `/usr/bin/true` directly took about 0.2 ms. The end-to-end measurements
also include the client, controller, scheduling, storage and job launch. The
backfill comparison changes several scheduler settings together.

The [individual rounds](../bench/results/0.2.2/commands.tsv) show the spread.
For example, after a quiet interval the purr start-time medians were **15.64
and 5.57 ms**. Starting jobs back to back gave **4.05 and 4.22 ms**. With
20 or 50 calls in a round the nearest-rank p99 equals the maximum. Count
that as one tail observation.

## Many short jobs

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/figures/throughput-dark.svg">
  <img src="../.assets/figures/throughput-light.svg" width="100%" alt="Mean completion rates for 1,000 jobs in three rounds were 487 jobs per second for purr and 297 for tuned Slurm. Default Slurm completed 2.9 jobs per second in one 200-job round.">
</picture>

The [burst results](../bench/results/0.2.2/burst.tsv) separate the time spent
submitting work from the time until all 1,000 jobs finished. Each row below
averages three rounds on an initially idle node.

| Workload | purr admission | Tuned Slurm admission | purr completion | Tuned Slurm completion |
|---|---:|---:|---:|---:|
| 1,000 `sbatch` calls from eight clients | 200 ms | 275 ms | 2.05 s | 3.37 s |
| One `sbatch` call for a 1,000-task array | 2.12 ms | 1.46 ms | 1.98 s | 3.33 s |

An array admission measures one request. It cannot establish the sustained
rate of independent requests. For queued work, the drain clock starts when
the blocking job is cancelled. The completion probe polls every 100 ms.

| Time until the last job finished | purr, 1,000 jobs | Slurm tuned, 1,000 jobs | Slurm default, **200 jobs** |
|---|--:|--:|--:|
| Independent jobs, idle | 2.05 s | 3.37 s | 68.02 s |
| Array, idle | 1.98 s | 3.33 s | 68.67 s |
| Independent jobs, queued | 2.04 s | 2.53 s | 66.02 s |
| Array, queued | 1.96 s | 2.51 s | 66.03 s |

The default Slurm column is one smaller run. Scaling the idle independent
run linearly to 1,000 jobs would give 5.7 minutes. That is an estimate.
Thousands of tasks of a few milliseconds each are better off in one job with
[workers that fetch them](sweeps.md), whatever the scheduler.

## When everybody asks

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/figures/load-dark.svg">
  <img src="../.assets/figures/load-light.svg" width="100%" alt="How long sbatch and srun take while it is quiet, and while sixteen clients list a queue of 5,000 jobs without a pause. The table below has the numbers.">
</picture>

Sixteen clients list a queue of 5,000 jobs again and again, as fast as they can, and somebody wants
to work meanwhile:

| Mean of three round medians, ms | purr | Slurm, tuned |
|---|--:|--:|
| `sbatch`, nobody asks | **0.89** | 1.45 |
| `sbatch`, while everybody asks | **3.1** | 17 |
| `srun true`, nobody asks | **6.0** | 1,000 |
| `srun true`, while everybody asks | **17** | 1,000 |

The [mean query rates](../bench/results/0.2.2/queries.tsv) were 1,298 and
338 lists per second respectively. Under load, purr's `sbatch` medians
ranged from 2.80 to 3.50 ms. purr answers queries using
[a copy of its state](design/architecture.md#reading-snapshots).

## Your disk decides

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/figures/storage-dark.svg">
  <img src="../.assets/figures/storage-light.svg" width="100%" alt="Mean of three latency medians on tmpfs, XFS on a WD SN850X and Btrfs on a Samsung 9100 PRO. The submission ranking depends on this combination of hardware and filesystem.">
</picture>

The released controller waits for a synced record before acknowledging
`sbatch`. Both schedulers used the same storage for each paired run.
The XFS volume was on a WD SN850X. The Btrfs volume used a Samsung 9100 PRO
with zstd:1 compression. The figures therefore measure two combined setups.
`tmpfs` is a volatile reference and loses state on power failure.

| Mean of three round medians, ms | purr | Slurm, tuned |
|---|--:|--:|
| `sbatch`, in memory (`tmpfs`) | **0.72** | 1.19 |
| `sbatch`, XFS on NVMe | **0.96** | 1.24 |
| `sbatch`, Btrfs on NVMe | 4.66 | **1.26** |
| `srun true`, in memory | **1.7** | 24.4 |
| `srun true`, XFS on NVMe | **5.0** | 24.6 |
| `srun true`, Btrfs on NVMe | **18** | 24.7 |

Eight clients also submitted 125 independent jobs each, while jobs could run.
The rates below average three rounds and count accepted submissions per second.

| Storage | purr | Slurm, tuned |
|---|---:|---:|
| In memory | 4,360 | 3,846 |
| XFS on WD SN850X | 4,845 | 3,668 |
| Btrfs on Samsung 9100 PRO | 866 | 3,633 |

See the [latency samples by round](../bench/results/0.2.2/storage.tsv)
and [parallel submission rates](../bench/results/0.2.2/storage-submissions.tsv).
The XFS rows reuse the main run. To isolate a filesystem effect, repeat
the measurements on the same device with comparable mount and power settings.

## After a crash

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/figures/durability-dark.svg">
  <img src="../.assets/figures/durability-light.svg" width="100%" alt="Of a hundred accepted jobs, a hundred are left with purr and one with Slurm when the controller is killed and started again">
</picture>

| Work accepted before `kill -9` | Delay | Trials per profile | purr lost | Slurm tuned lost | Slurm default lost |
|---|---|---:|---:|---:|---:|
| 100 jobs, one after another | None | 9 | 0 | 99 | 99 |
| 1 job | None | 9 | 0 | 1 | 1 |
| 120 jobs, ten a second | None | 3 | 0 | 14–16 | 15–18 |
| 100 jobs, one after another | 6 s | 3 | 0 | 0 | 0 |

Each cell gives the observed range of losses per trial. In the [24 trials per
profile](../bench/results/0.2.2/crash.tsv), purr lost no acknowledged jobs and
reused no IDs. Slurm reused IDs after losing records. These trials killed the
controller process. Power loss and disk loss require separate checks. See
[standby replication](design/format-7.md#what-survives-a-controller-failure).

## What it costs to have it

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/figures/footprint-dark.svg">
  <img src="../.assets/figures/footprint-light.svg" width="100%" alt="Three-round mean PSS in MiB, voluntary context switches per second and process counts for purr and tuned Slurm.">
</picture>

| | purr | Slurm, tuned |
|---|--:|--:|
| Proportional set size, empty queue | **7.1 MiB** | 12.5 MiB |
| Proportional set size, 10,000 jobs waiting | **31.5 MiB** | 85.9 MiB |
| Voluntary context switches per second while idle | **0.1** | 134 |
| Processes counted in the sample | 1 | 3 |
| Lines of code, without comments and tests | **195,000** | 522,000 |

The [three-round measurements](../bench/results/0.2.2/footprint.tsv)
include the combined purr process or Slurm's controller, script helper and
node daemon. They exclude `munged`, `slurmdbd` and its database. PSS apportions
shared pages across processes. The legacy `wakeups_per_s` column reports
changes in Linux voluntary context-switch counters over 30 seconds.
That is a proxy for idle activity, with no direct measure of energy use.

## Large clusters

No large cluster of real machines has run purr yet. There are two ways to learn something without one.

**64 nodes on one machine.** Real daemons, real TCP connections, but no network between them:

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/figures/cluster-dark.svg">
  <img src="../.assets/figures/cluster-light.svg" width="100%" alt="On one host purr launched 64 ranks 28 times as fast and served 2.9 times as many queue queries per second. Its daemons used 46.59 MB, or 73.51 MB with tunnels, against 107.89 MB for Slurm excluding munged.">
</picture>

The [development build](../bench/results/format7/verified-all-axes-r13.json)
used 46.59 MB for its controller and node daemons. Adding 65 detached TCP
tunnels brought the measured total to **73.51 MB**. The same Slurm daemon
baseline of 107.89 MB excludes `munged` in both rows. Its ratio to purr
falls from 2.32× to 1.47× when the tunnels are included.

This run predates 0.2.2. When the first controller was killed, the standby
had taken over after 55 ms, with all 20 jobs. The
[comparison of the development builds](benchmarks/slurm-comparison.md#clusters-and-mpi) has the
details, and the start of MPI programs.

**The scheduler alone**, in `purr-sim bench`, with nodes that are all busy and 10,000 jobs waiting:

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/figures/scheduler-dark.svg">
  <img src="../.assets/figures/scheduler-light.svg" width="100%" alt="Time of one pass over 10,000 waiting jobs against the number of nodes, for the easiest and the hardest of six kinds of queues">
</picture>

| Milliseconds for one pass | 10 nodes | 100 | 1,000 | 10,000 |
|---|--:|--:|--:|--:|
| All alike, each a part of one node | 0.3 | 0.4 | 0.6 | 2.1 |
| All alike, each parts of 2 to 16 nodes | 1.0 | 2.8 | 4.6 | 8.7 |
| All alike, each 2 to 16 whole nodes | 0.9 | 2.6 | 17 | 171 |
| All different, each a part of one node | 1.0 | 1.2 | 2.2 | 6.2 |
| All different, each parts of 2 to 16 nodes | 3.0 | 5.9 | 12 | 51 |
| All different, each 2 to 16 whole nodes | 1.3 | 3.1 | 17 | 175 |

A pass over the whole queue is the worst case. A new job at the end of the queue continues the last
pass, which takes a few microseconds, and a pass that takes long is interrupted every few tens of
milliseconds to answer commands.

## Sharing a card

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/figures/shards-dark.svg">
  <img src="../.assets/figures/shards-light.svg" width="100%" alt="Four CUDA jobs of 1 GiB on one RTX PRO 6000 take 1.7 s with purr's shards, 2.0 s with Slurm's shards and 10.0 s when each job gets the whole card.">
</picture>

Both systems can divide a card. The difference is that purr can also hold each job to its part of the
memory, and did so here.

When a guest uses a card that somebody else has reserved, what does the owner lose?

| On an RTX PRO 6000 | |
|---|--:|
| Owner alone on the card | 3,000 kernels a second |
| Owner with stopped guests beside it, which keep their memory | 2,980 kernels a second (99.3 %) |
| A job that does not lend starts after guests were sent away for it | 0.2 s |

These are from [the tests on a real card](../tests/README.md#gpus), with a build of December 2026. The
timeline in [Keeping GPUs busy](gpus.md) was recorded with 0.1.0.

## Where purr is not ahead

- **On the Btrfs and Samsung configuration**, `sbatch` returned in 4.66 ms
  for purr and 1.26 ms for tuned Slurm. Eight clients submitted 866 jobs/s
  and 3,633 jobs/s respectively.
- **Array admission on XFS** took 2.12 ms for purr and 1.46 ms for tuned
  Slurm. The 1,000 tasks finished sooner with purr.
- **Against its own first version.** 0.1.0 needed 2.0 ms for `srun true` and 0.42 s for the thousand
  jobs in the same setup. Since then a node also syncs what it knows about each job, five small files,
  so that a crash cannot leave one of them empty. `StateSaveLocation` and `SlurmdSpoolDir` on a quick
  file system matter for that reason.
- **The slowest of many steps on a GPU.** With a build of December 2026 one step in twenty took 404 ms,
  and 334 ms with Slurm; the medians were the same. 0.2.2 keeps its GPU meter running between steps to
  avoid that, which has not been measured on a real card yet.
- **Size on disk.** Two programs and two MPI libraries take 17.6 MB.
  The [size table](../bench/results/0.2.2/size.tsv) retains an older Slurm
  package estimate. The file sets differ, so a direct ranking would be misleading.

## How it was measured

| | |
|---|---|
| Versions | The released `purr-0.2.2-linux-x86_64`, and Slurm 25.11.2 as Ubuntu 26.04 packages it |
| Machine | AMD Ryzen 9 9950X3D, of which each measurement had 4 cores and 8 threads; 1 January 2027 |
| State | XFS on the same WD SN850X for both systems except in the storage comparison |
| Rounds | Three with fresh state per profile, two in the backfill scenario and one 200-job burst for default Slurm. Timings average per-round p50s, rates average per-round rates and burst durations average elapsed seconds. |
| Setup | The systems ran sequentially in one container. The launcher requested 2 GiB. Docker had a separate 14 GiB ceiling. Container peak use was not recorded. Per-job cgroup enforcement was disabled. |
| GPU, 64 nodes | Measured earlier on the same machine, as their sections say |

See the [run conditions and binary digest](../bench/results/0.2.2/conditions.json)
and [tables behind the figures](../bench/results/0.2.2). CI redraws the charts
from those tables. Reproducing a chart checks the rendering, while a fresh
benchmark measures the code and hardware in use. To try a comparison,
use an otherwise idle machine with Slurm installed.

```bash
cargo build --locked --release -p purr --bin purr
PURR="${CARGO_TARGET_DIR:-target}/release/purr" COUNT=200 SCENARIO_TIMEOUT=1800 \
    SYSTEMS="slurm tuned purr" RESULTS_DIR="$(mktemp -d)" \
    bench/compare.sh -r 3 srun_true sbatch_submit deep_queue burst
```

This example uses the same 200-job burst for every system. The historical
table above records the different batch sizes originally measured.
[Benchmarks](../bench/README.md) explains the scripts. We would like to
[hear what you find](https://github.com/BeeGass/purr/issues), most of all from clusters of real machines
and from people who have tuned Slurm for years.

Older numbers are in the [archive](benchmarks/archive.md): 0.1.0, and the development of its
successors. The [comparison of the development builds](benchmarks/slurm-comparison.md) covers MPI,
failover and 208 commands compared one by one.
