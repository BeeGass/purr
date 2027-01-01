# Performance

## Format 7 measurements

On a single Linux workstation, purr launched `srun true` in **2.40 ms**, listed
10,000 waiting jobs in **7.19 ms**, booted a 64-node test cluster to idle in
**133.0 ms**, and broadcast a 1 MiB ELF across 64 nodes in **26.16 ms**. The
corresponding medians for tuned Slurm 25.11.2 were **26.80 ms**, **32.13 ms**,
**172.5 ms**, and **39.29 ms**. Slurm returned sooner for a single submission on
NVMe (`2.01 ms` acknowledging in volatile RAM versus `2.96 ms` for purr waiting
on `pwritev2(..., RWF_DSYNC)`), while losing `200` of `200` acknowledged jobs on
immediate `SIGKILL` versus `0` of `200` for purr.

These [Format 7 results](../bench/results/format7) come from several development builds
leading up to and following 0.2.0. The [comparison tables](benchmarks/slurm-comparison.md) give the
[builds and conditions](benchmarks/slurm-comparison.md#builds-and-conditions), sample sizes
and links to individual measurements. Each pair below compares one workload on that host.
Use the [benchmark guide](../bench/README.md) to run the single-node scenarios or redraw
the figures from the saved results.

- [Commands and queue traffic](#commands-and-queue-traffic)
- [Durability on NVMe](#durability-on-nvme)
- [GPUs](#gpus)
- [A cluster on one host](#a-cluster-on-one-host)
- [Archive for 0.1.0](#archive-for-010) and [Format 6](#format-6-measurements-vs-slurm-25112)

### Commands and queue traffic

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/format7/latency-dark.svg">
  <img src="../.assets/format7/latency-light.svg" width="100%" alt="Median command times. Purr finishes single-node and 64-node launches, a 10,000-job listing, a PMI-2 exchange and a 64-node 1 MiB broadcast sooner. Slurm acknowledges a single NVMe submission from memory sooner.">
</picture>

The [idle launch test](../bench/results/format7/idle-5round.tsv) alternated the two
systems for five rounds. The median of the five purr launch medians was 2.40 ms,
with individual rounds between 2.38 and 2.43 ms. The separate
[queue test](../bench/results/format7/squeue-columnar-10k.tsv) took 20 samples over
five rounds with 10,000 pending jobs. Asking for the long listing with `squeue -l`
took 7.83 ms for purr and 32.37 ms for Slurm.

What happens to a writer when many people watch the queue? With
[32 clients listing 5,000 jobs](../bench/results/format7/live-replica-scale.tsv),
purr served 1,160.1 queries/s and Slurm served 635.5. The median `sbatch` during the
test took 0.96 ms and 161.12 ms respectively. Those timings include the load from
the readers. For the controller's internal dispatch time, see the
[separate array experiment](benchmarks/slurm-comparison.md#queue-traffic).

### Durability on NVMe

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/format7/durability-dark.svg">
  <img src="../.assets/format7/durability-light.svg" width="100%" alt="On Btrfs NVMe, purr took 2.96 ms to durably acknowledge a single submission and 8.744 s to finish 1,000 jobs. Slurm took 2.01 ms in memory and 22.492 s. After a controller kill purr lost 0 of 200 acknowledged jobs and Slurm lost 200.">
</picture>

With one submission outstanding, purr performed a single-syscall
`pwritev2(..., RWF_DSYNC)` write into its pre-zeroed `FS_NOCOW_FL` write-ahead log
(`2.96 ms` p50, `3.07 ms` p95). Slurm acknowledged the submission in memory (`2.01 ms`
p50, `2.43 ms` p95). Concurrent submissions share a sync in purr. In the
[1,000-job run](../bench/results/format7/nvme-qd1-and-burst.tsv), purr accepted
3,082.1 durable jobs/s and Slurm accepted 2,731.2 jobs/s, and purr completed all
1,000 jobs in 8.744 s versus 22.492 s. The time to finish all jobs includes execution
as well as submission.

The crash test killed the controller immediately after it acknowledged 200 jobs.
The machine and storage stayed powered. A different
[submission trial](benchmarks/slurm-comparison.md#storage-and-recovery) recorded higher
burst throughput for Slurm. Keep the timing and the acknowledgement policy together
when comparing your own storage.

### GPUs

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/format7/gpu-dark.svg">
  <img src="../.assets/format7/gpu-light.svg" width="100%" alt="Four CUDA tasks finished in 1.667 s on purr shards, 2.005 s on Slurm shards and 10.006 s with whole-card reservations. The purr single-step median was slightly lower and its revision 12 95th percentile higher.">
</picture>

On one [RTX PRO 6000 Blackwell](../bench/results/format7/gpu-purr-vs-slurm.tsv),
the largest difference came from letting four 1 GiB CUDA jobs share a card.
Both schedulers could place them on shards. Purr also enforced the VRAM limit in
this test. For a single CUDA step in revision 12 (`4658890`), the median times were
close at 305.31 and 307.54 ms, with a longer p95 for purr at 404.09 versus 334.18 ms
caused by per-step `purr meter` teardown and `nvmlInit_v2()` respawn. Revision 13
keeps the GPU meter warm for three seconds after the last GPU step (`0` respawns
across 15 back-to-back shard steps, `10.17 ms` p50 / `11.97 ms` p95 under a
`115 ms`-cold-init `GpuMeter`) and adds conservation-bounded, stranger-discounted
proportional shard energy accounting; physical RTX PRO 6000 CUDA timings await host
reboot after an NVML library upgrade (`595.112.07` kernel module vs `595.112.13`
userspace).

A [separate lending test](../bench/results/format7/physical-gpu-rtx6000.json)
measured 3,000.12 kernels/s for the owner alone and 2,980.14 with the guests
frozen, or **99.33%** of the solo rate. The guests made progress while the owner
rested. See [Keeping GPUs busy](gpus.md) for the settings and limits.

### A cluster on one host

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/format7/cluster-dark.svg">
  <img src="../.assets/format7/cluster-light.svg" width="100%" alt="With 64 node daemons, purr started the cluster sooner, used less memory, served more queue reads and finished 64-rank launches, 1 MiB file broadcasts and two-node jobs sooner.">
</picture>

The [64-node run](../bench/results/format7/cluster-64node-vs-slurm.tsv) used real
daemon processes and TCP connections on the same workstation. Cold boot to all 64
nodes idle took 133.0 ms on purr (including standby controller and Noise-TCP tunnels)
versus 172.5 ms on Slurm. Launching one rank per node took 63.16 ms on purr and
1,773.71 ms on Slurm at the median. A 1 MiB `sbcast` took 26.16 ms on purr (p95
32.11 ms at `K=16`) and 39.29 ms on Slurm. These results include local process and
protocol overhead. Physical switches and traffic between hosts remain unmeasured here.

With event-driven replication push (`0.63 ms` catch-up) and separate state
directories, killing the primary controller produced a recorded **55.05 ms** takeover
including CLI failover (and **53.66 ms** with 20 of 20 jobs surviving immediate
zero-wait `SIGKILL` plus primary WAL deletion under `PURR_HA_SYNC_MODE=quorum`).
The [recovery tests](../crates/purr/tests/daemon_cli_ha_e2e.rs) also exercise
the shared-state configuration. The [comparison](benchmarks/slurm-comparison.md#clusters-and-mpi)
separates the arrangements and the MPI startup measurements.

## Archive for 0.1.0

The following single-node tables and figures describe **purr 0.1.0**. Later
development experiments are labelled separately. The [development checks](development-checks.md)
include a paired scheduler comparison. The [original scripts](../bench/README.md)
ran a private Slurm and purr by turns for two rounds on one machine. The
[tables](../bench/results) behind the figures remain in the repository.

- [Waiting](#waiting)
- [Many short jobs](#many-short-jobs)
- [While everybody asks](#while-everybody-asks)
- [The scheduler on large clusters](#the-scheduler-on-large-clusters)
- [GPUs in 0.1.0](#gpus-in-010)
- [What it costs to have it](#what-it-costs-to-have-it)
- [After a crash](#after-a-crash)
- [Conditions](#conditions), and what was not measured

**Slurm, default** is Slurm 25.11 as it comes. **Slurm, tuned** looks for jobs to backfill every
second instead of every 30, does not batch submissions, and has an epilog so that it looks for the
next job when one ends.

### Waiting

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/latency-dark.svg">
  <img src="../.assets/latency-light.svg" width="100%" alt="How long six common things take with purr, with Slurm tuned for quick starts and with Slurm as it comes">
</picture>

| Median, in milliseconds | purr | Slurm, tuned | Slurm, default |
|---|--:|--:|--:|
| `sbatch` returns | **0.7** | 1.5 | 1.4 |
| `srun true` has run | **1.9** | 25.5 | 15.3 |
| The next job starts after one that has just ended | **2.3** | 320 | 3,000 |
| A small job starts beside a large one that waits | **13** | 390 | 26,000 |
| A job starts after some quiet seconds | **13** | 160 | 970 |
| `squeue`, nothing in the queue | **0.4** | 1.1 | 1.1 |
| `squeue`, 10,000 jobs in the queue | **20** | 29 | 31 |
| `squeue -j` or `scontrol show job` for one of 10,000 | **0.5** | 1.2 | 1.3 |
| `scancel` of a waiting job | **0.6** | 1.1 | 1.1 |

Merely starting a program takes 0.2 ms on this machine.

Slurm looks for work when a timer says so. purr has no such timer: a job starts when something
changes that lets it start, and the rest is the cost of starting a process in a control group.
`sbatch` returns when the job is on disk with purr, and when it is in memory with Slurm.

Without a pause between submissions the disk is awake. On a quiet machine it decides: many SSDs save
power after a tenth of a second and take some 10 ms to wake up. The first `sbatch` after a pause then
returns in 11 ms, and the job starts after 13 ms. That is why "a small job starts" takes longer in
the table than "the next job": there was a pause before each.

### Many short jobs

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/throughput-dark.svg">
  <img src="../.assets/throughput-light.svg" width="100%" alt="Jobs per second when a thousand jobs run a program that does nothing">
</picture>

| Until the last of 1,000 jobs is over | purr | Slurm, tuned | Slurm, default |
|---|--:|--:|--:|
| An `sbatch` for each, eight at once | **0.42 s** | 4.2 s | 5.7 min |
| One job array | **0.32 s** | 4.3 s | 5.7 min |
| All of them queued behind a large job that ends | **0.33 s** | 3.4 s | 5.5 min |

For Slurm with its default settings, the time was measured with 200 jobs and multiplied by five.

### While everybody asks

Sixteen clients list a queue of 5,000 jobs again and again, as fast as they can, and somebody wants
to work meanwhile:

| Median, in milliseconds | purr | Slurm, tuned |
|---|--:|--:|
| `sbatch`, nobody asks | **0.7** | 1.7 |
| `sbatch`, while everybody asks | **6** | 20 |
| `srun true`, nobody asks | **2.8** | 1,000 |
| `srun true`, while everybody asks | **19** | 1,000 |
| Lists of 5,000 jobs answered in a second | **810** | 335 |

With 5,000 jobs in its queue, tuned Slurm starts `srun` at the next turn of its timer, which is one
second. Slurm with its default settings takes half a minute for each start and was left out.
Large listings use two reader threads. They can share an immutable snapshot
and the first brief local listing up to 1 MiB. The current
[snapshot rules](design/architecture.md#reading-snapshots) also permit reuse
across turns within one clock millisecond when the underlying data has
not changed. Responses still wait for their own commit ticket. Socket
handling and snapshot construction cost controller time, and readers
and the controller compete for CPU and memory bandwidth.

#### Concurrent array queries in development

In one [private-controller run](../crates/ctld/tests/query_storm.rs),
eight concurrent readers completed 50,000 brief queries of a held
64-task array in 3.623 s. Each reply was checked for membership and state.
The writer timed 64 submissions before the storm and 64 spaced through
it. Timing starts before sending the request and ends when a simulated
node receives the launch after durable admission.

| Load | Median | p95 | p99 | Maximum |
|---|---:|---:|---:|---:|
| No readers | 3.720 ms | 3.900 ms | 7.351 ms | 14.493 ms |
| Eight readers | 4.038 ms | 4.282 ms | 4.319 ms | 5.134 ms |

The median increased by 0.318 ms. One run with 64 probes per condition
cannot establish a tail bound or a reduction in the worst case. This
workload measures local request handling and dispatch, excluding process
startup, and differs from the 5,000-job test above.

A repeat during other builds used a separate round with
`TracePhases=yes`. Samples came from the selecting scheduler pass,
retrieved after all 50,000 queries had finished. The results below are
from this repeat. Each condition has 64 probes.

| Measurement | Median idle | Median loaded | p95 idle | p95 loaded | Maximum loaded |
|---|---:|---:|---:|---:|---:|
| Dispatch, tracing off | 7.913 ms | 4.264 ms | 14.684 ms | 5.992 ms | 698.839 ms |
| Dispatch, tracing on | 8.391 ms | 4.444 ms | 13.404 ms | 5.167 ms | 61.002 ms |
| Scheduler pass, tracing on | 1 µs | 11 µs | 4 µs | 15 µs | 16 µs |

The two query rounds took 4.411 and 4.111 seconds. Scheduler time
increased under load even though median dispatch time decreased.
The large outlier and changing idle baseline make this a contention
check. It cannot establish a general speedup or zero interference.

The [format 4 trials](development-checks.md#concurrent-reads-and-cancellations)
repeat the workload with and without 5,000 unrelated held tasks and compare
the full scan with a bounded array lookup. They also measure the interval
from a winning report to receipt of the last cancellation order.

#### Reader handoff and reuse

A subsequent development run used the same 64-task array with eight
readers and 64 admission probes per condition. Both builds used optimized
test code, a four-CPU, 5 GiB lease and the same local node simulator.
The baseline already had the bounded array lookup. The second build
added a shared job directory, bounded reader completions and exact cache
reuse. The runs were sequential on a shared machine.

| Other held tasks | Phase tracing | 50,000 queries before | 50,000 queries after | Direct cache hits after | Median loaded dispatch before / after | Maximum loaded dispatch after |
|---:|---|---:|---:|---:|---:|---:|
| 0 | Off | 3.543 s | 2.839 s | 38,743 | 4.007 / 4.256 ms | 39.590 ms |
| 0 | On | 3.852 s | 3.690 s | 37,540 | 4.166 / 4.323 ms | 358.716 ms |
| 5,000 | Off | 3.563 s | 2.842 s | 38,268 | 4.138 / 4.270 ms | 35.625 ms |
| 5,000 | On | 3.790 s | 3.736 s | 37,043 | 4.188 / 4.305 ms | 203.628 ms |

The untraced query rounds finished about 20% sooner. Median loaded
dispatch increased slightly between runs. With tracing and 5,000
unrelated tasks the selecting pass took a median 3 µs at idle and
16 µs under load, with a loaded maximum of 25 µs. Dispatch includes
the commit and its sync. These observations show substantial reuse and
continued interference. They do not establish a latency limit.

Direct hits, counted as `query jobs cached`, require an already durable
view, a local brief request of at most 4 KiB, a response of at most
64 KiB and room within the first 16 queued answers of the turn. Larger
responses can still be reused on readers. An idle or changed clock
millisecond starts another view. Run both ignored cases in
[`query_storm`](../crates/ctld/tests/query_storm.rs) with one test thread
to collect another sample. See also the [process exit timings](agents.md#race-cancellation-latency).

### The scheduler on large clusters

No such cluster has run purr yet: this is the real scheduler in a benchmark, `purr-sim bench`, with
nodes that are all busy and 10,000 jobs waiting.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/scheduler-dark.svg">
  <img src="../.assets/scheduler-light.svg" width="100%" alt="Time of one pass over 10,000 waiting jobs against the number of nodes">
</picture>

| Milliseconds, 10,000 jobs waiting | 10 nodes | 100 | 1,000 | 10,000 |
|---|--:|--:|--:|--:|
| All alike, each a part of one node | 0.1 | 0.2 | 0.3 | 0.8 |
| All alike, each parts of 2 to 16 nodes | 0.5 | 1.7 | 2.9 | 6.2 |
| All alike, each 2 to 16 whole nodes | 0.4 | 1.5 | 12 | 140 |
| All different, each a part of one node | 0.5 | 0.7 | 1.2 | 3.3 |
| All different, each parts of 2 to 16 nodes | 1.5 | 3.0 | 7.7 | 42 |
| All different, each 2 to 16 whole nodes | 0.6 | 1.8 | 12 | 143 |

A pass over the whole queue is the worst case. Most events need much less: a new job at the end of
the queue continues the last pass, which takes a few microseconds, and a pass that takes long is
interrupted every few tens of milliseconds to answer commands. In the last hours before a
maintenance of all nodes, when every start has to be weighed against its beginning, a pass over
10,000 jobs takes up to 16 ms on 1,000 nodes and 180 ms on 10,000.

### GPUs in 0.1.0

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/gpu-dark.svg">
  <img src="../.assets/gpu-light.svg" width="100%" alt="A real GPU, second by second: its owner computes a third of the time, and a guest nearly all of the rest">
</picture>

A job holds nearly the whole card for six and a half minutes and computes for a third of them, as
notebooks and debugging sessions do. A second job in a spare partition asks for 40 % of the card's
memory, which it can only get because the first one's partition lends. It starts ten seconds after
the owner has fallen silent, and is stopped within a second when the owner is back.

| On an RTX PRO 6000 | |
|---|--:|
| Owner alone on the card | 2,959 kernels a second |
| Owner with two stopped guests beside it, which keep their memory | 2,937 kernels a second |
| A job that does not lend starts after guests were sent away for it | 0.2 s |

The second table is from [the test on a real card](../tests/README.md#gpus).

[Keeping GPUs busy](gpus.md) explains how to set this up.

### What it costs to have it

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/footprint-dark.svg">
  <img src="../.assets/footprint-light.svg" width="100%" alt="Memory, wakeups, daemons and lines of code of purr and Slurm">
</picture>

| | purr | Slurm |
|---|--:|--:|
| Memory, empty queue | **2.4 MB** | 7.5 MB |
| Memory, 10,000 jobs waiting | **23 MB** | 82 MB |
| Wakes up when idle, times a second | **0.1** | 131 |
| Daemons to run, with accounting | **1** | 5 |
| Installed | **5.9 MB** | 15.7 MB, and a database |
| Lines of code | **48,000** | 522,000 |

Memory and wakeups of Slurm are those of `slurmctld` and `slurmd`, without `munged`, and without `slurmdbd`
and its database, which it needs to keep accounts. Lines of code are those that are neither empty
nor comments nor tests; purr also does [less](compatibility.md#not-supported) than Slurm.

### After a crash

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/durability-dark.svg">
  <img src="../.assets/durability-light.svg" width="100%" alt="Of a hundred accepted jobs, how many are left when the controller is killed and started again">
</picture>

| `sbatch` has accepted | and `kill -9` comes | purr loses | Slurm loses |
|---|---|--:|--:|
| 100 jobs, one after another | at once | **0** | 99 |
| 1 job | at once | **0** | 1 |
| 120 jobs, ten a second | at once | **0** | 13 to 19 |
| 100 jobs, one after another | six seconds later | **0** | 0 |


Slurm saves its jobs every few seconds, and what was accepted since then is gone if `slurmctld` dies.
It then hands out the same job ids again. purr answers `sbatch` when the job is on disk; many
submissions at the same time share one sync, so eight clients at once still submit 7,600 held jobs a
second, or 4,900 while the jobs run as they come, where Slurm takes about 3,000 either way.

### Conditions

| | |
|---|---|
| Machine | AMD Ryzen 9 9950X3D (16 cores, 32 threads), of which each measurement had 4 cores and 8 threads; NVMe SSD; Linux 7.0 |
| GPU | NVIDIA RTX PRO 6000 Blackwell, driver 595 |
| Versions | purr 0.1.0, Slurm 25.11.2 as packaged by Ubuntu |
| Date | 26 December 2026 |
| Limits | Both ran without root and so without limits on what jobs use. With memory and CPU limits, `srun true` takes 0.3 ms longer with purr |

The machine was at work with other things meanwhile, which both systems met by turns.

**Not measured:** clusters of real machines, networks, jobs on many nodes, and Slurm in the hands of
somebody who has tuned it for years. If you have any of that, we would like to
[hear from you](https://github.com/BeeGass/purr/issues).

### Verification totals for 0.1.0

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/checks-dark.svg">
  <img src="../.assets/checks-light.svg" width="100%" alt="The original series recorded 518 theorems, about 40 million protocol states, 9 million random histories and 924 tests.">
</picture>

The original [counts](../bench/results/checks.tsv) include individual protocol
states. The [Format 7 report](correctness.md#format-7-results) counts TLA+
verdicts, each of which can involve many states.

## Format-6 measurements vs Slurm 25.11.2

This archive preserves the tables and figures collected on `dev` at Format-6 (base commit `0008cef`,
release `purr` SHA-256 `b70c0caf0e591c4f1efa763f7d704217e7bbb2ac321a8d9d49ebdfeab3f57798`)
inside 16-thread Slurm cgroup leases on Manifold (`AMD` / `Linux 7.0.0-48-generic`, `rustc 1.101.0`,
`slurm-wlm 25.11.2`), using [raw tables](../bench/results/format6) separate from the pinned
`0.1.0` tables above. Note that host load averaged `8.8–18.3` with swap active during the storm
runs (`storm-*.jsonl`).

### Single-node latency and throughput

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/format6/latency-dark.svg">
  <img src="../.assets/format6/latency-light.svg" width="100%" alt="Format-6 latency comparison against Slurm 25.11.2">
</picture>

| Metric (median ms, two rounds unless noted) | purr Format-6 | Slurm 25.11.2, tuned | Slurm 25.11.2, default |
|---|--:|--:|--:|
| `srun true` | **5.05–5.25** | 25.10–25.27 | 14.81–15.21 |
| `sbatch` sequential (held) | **0.78–0.85** | 1.45–1.48 | 1.46–1.53 |
| `sbatch` sequential (live) | **0.89–0.94** | 1.51–1.53 | 1.45–1.57 |
| `squeue -j` (10k queue) | **0.63–0.67** | 1.27–1.31 | 1.27–1.68 |
| `scontrol show job` (10k queue) | **0.70–0.78** | 1.25–1.30 | 1.27–1.49 |
| `squeue` all (10k queue) | **21.57–26.53** | 26.02–29.44 | 31.65–32.88 |
| `sinfo` (10k queue) | **0.59–0.62** | 1.15–1.15 | 1.15–1.32 |
| `scancel` pending (10k queue) | **0.74–0.79** | 1.10–1.10 | 1.16–1.20 |
| Start idle, quiet | **15.01–15.61** | 307.06–652.60 | 714.80–726.12 |
| Start idle, back-to-back | **4.11–4.98** | 423.95–934.81 | 2,940.19–2,982.01 |
| Start behind blocked job | **15.41–15.46** | 398.11–664.28 | 9,664.77–16,157.28 |
| Storm (16x5,000 jobs, 1 round): `sbatch` | **1.55** | 28.73 | n/a |
| Storm (16x5,000 jobs, 1 round): `srun` | **11.05** | 1,005.79 | n/a |
| Storm queries/s (16x5,000 jobs, 1 round) | **1,243** | 489 | n/a |

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/format6/throughput-dark.svg">
  <img src="../.assets/format6/throughput-light.svg" width="100%" alt="Format-6 1,000-job burst throughput against Slurm 25.11.2">
</picture>

| Burst (1 round; default Slurm uses 200 jobs) | purr Format-6 | Slurm 25.11.2, tuned | Slurm 25.11.2, default |
|---|--:|--:|--:|
| Separate `sbatch`, idle (jobs/s) | **512.9** (1.95 s) | 319.4 (3.13 s) | 5.6 (35.8 s / 200) |
| Job array, idle (jobs/s) | **505.4** (1.98 s) | 318.4 (3.14 s) | 5.6 (35.8 s / 200) |
| Separate `sbatch`, drain (jobs/s) | **529.4** (1.89 s) | 424.7 (2.35 s) | 5.9 (34.0 s / 200) |
| Job array, drain (jobs/s) | **528.6** (1.89 s) | 430.8 (2.32 s) | 6.1 (33.0 s / 200) |

Compared to `0.1.0`, `storm_queries` improved `+53%` (`790–832` to `1,243` q/s), `storm_sbatch`
improved from `5.59–6.62` ms to `1.55` ms, and `storm_srun` improved from `17.66–21.27` ms to
`11.05` ms. Conversely, `srun true` rose from `1.88–1.99` ms to `5.05–5.25` ms and burst throughput
fell from `0.32–0.42` s to `1.89–1.98` s under this loaded Linux 7.0 environment; attributing how
much is host contention vs Format-6 overhead requires an idle isolated rerun.

### Footprint, durability, and `query_storm`

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/format6/footprint-dark.svg">
  <img src="../.assets/format6/footprint-light.svg" width="100%" alt="Format-6 memory, wakeups, daemons, and LOC against Slurm 25.11.2">
</picture>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/format6/durability-dark.svg">
  <img src="../.assets/format6/durability-light.svg" width="100%" alt="Format-6 kill -9 crash durability against Slurm 25.11.2">
</picture>

| Footprint / Durability | purr Format-6 | Slurm 25.11.2, tuned | Slurm 25.11.2, default |
|---|--:|--:|--:|
| Memory, empty queue (MB) | 9.3–9.6 | **7.5–7.6** | 7.5–7.7 |
| Memory, 10,000 jobs waiting (MB) | **34.0–34.3** | 84.0–84.3 | 83.5–83.6 |
| Idle wakeups/s (empty / 10k queue) | **0.1 / 0.1** | 224.6–239.1 / 129.3–132.2 | 129.1–132.0 / 128.5–129.2 |
| CPU % at 10,000 jobs waiting | **0.00%** | 3.27–3.60% | 0.20% |
| Daemons (with accounting) | **1** | 5 (incl. `slurmdbd` + DB) | 5 |
| Release binary / installed (MB) | 16.3 (`purr` binary) | 15.7 (`0.1.0` package baseline) | 15.7 |
| Non-test, non-comment LOC (11 workspace crates) | **142,484** | 521,727 | 521,727 |
| `kill -9` lost jobs (all 16 trials: burst/single/paced/wait6s) | **0 (0 ID reuse)** | 99/100, 1/1, 13–14/120, 0/100 (ID reuse) | 99/100, 0–1/1, 13–17/120, 0/100 (ID reuse) |

Empty-queue memory rose from `2.4 MB` in `0.1.0` to `9.3–9.6 MB` (above Slurm's `7.5–7.7 MB`) and
the release binary grew from `5.9 MB` to `16.3 MB` alongside the Format-2..6 feature set; at
10,000 queued jobs, purr still uses `2.45x` less memory (`34` vs `84` MB) and `1,300x` fewer idle
wakeups. In the standalone [`query_storm`](../bench/results/format6/query-storm-analysis.md)
harness (8 readers, 50,000 64-task array queries), all four runs finished in `855–865 ms`
(`98.3–98.5%` cache hit rate) with loaded dispatch maxima of `1.406–3.687 ms` and selecting
scheduler passes of `3 µs` median / `5 µs` max.

### Scheduler scaling and verification totals (Format-6)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/format6/scheduler-dark.svg">
  <img src="../.assets/format6/scheduler-light.svg" width="100%" alt="Format-6 purr-sim scheduler scaling across 10 to 10,000 nodes">
</picture>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/format6/checks-dark.svg">
  <img src="../.assets/format6/checks-light.svg" width="100%" alt="Format-6 verification counts across Lean, TLA+, simulation, and Cargo tests">
</picture>

At 10,000 nodes and 10,000 pending jobs (`purr-sim bench`, [scheduler.tsv](../bench/results/format6/scheduler.tsv)):
- `many/1`: setup `0.013 s` (was `1.260 s` in `0.1.0`), submit `1.0 µs` (was `123.2 µs`, **123x faster**), full pass `4.164 ms` (`3.340 ms` in `0.1.0`), memory `18 MB` (was `259 MB`, **14x lower**).
- `many/2-16`: submit `1.4 µs` (was `159.5 µs`, **114x faster**), full pass `44.744 ms` (`41.979 ms` in `0.1.0`), memory `14 MB` (was `468 MB`, **33x lower**).
- `many/full`: submit `1.4 µs` (was `225.4 µs`, **161x faster**), full pass `142.339 ms` (`142.604 ms` in `0.1.0`), memory `15 MB` (was `419 MB`, **28x lower**).

See [Format-6 metadata](../bench/results/format6/metadata.json) and the consolidated
[Purr vs Slurm 25.11.2 scorecard](benchmarks/slurm-comparison.md) for the subsequent measurements and their limits.
