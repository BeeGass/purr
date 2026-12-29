# Performance

The tables and figures here describe 0.1.0. See [development checks](development-checks.md)
for the later paired scheduler comparison.

Everything on this page was measured on one machine with [scripts](../bench/README.md) that anybody
can run: a private Slurm and purr by turns, each with one node, two rounds of everything. The
[tables](../bench/results) behind the figures are in the repository.

- [Waiting](#waiting)
- [Many short jobs](#many-short-jobs)
- [While everybody asks](#while-everybody-asks)
- [The scheduler on large clusters](#the-scheduler-on-large-clusters)
- [GPUs](#gpus)
- [What it costs to have it](#what-it-costs-to-have-it)
- [After a crash](#after-a-crash)
- [Conditions](#conditions), and what was not measured

**Slurm, default** is Slurm 25.11 as it comes. **Slurm, tuned** looks for jobs to backfill every
second instead of every 30, does not batch submissions, and has an epilog so that it looks for the
next job when one ends.

## Waiting

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/latency-dark.svg">
  <img src="assets/latency-light.svg" width="100%" alt="How long six common things take with purr, with Slurm tuned for quick starts and with Slurm as it comes">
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

## Many short jobs

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/throughput-dark.svg">
  <img src="assets/throughput-light.svg" width="100%" alt="Jobs per second when a thousand jobs run a program that does nothing">
</picture>

| Until the last of 1,000 jobs is over | purr | Slurm, tuned | Slurm, default |
|---|--:|--:|--:|
| An `sbatch` for each, eight at once | **0.42 s** | 4.2 s | 5.7 min |
| One job array | **0.32 s** | 4.3 s | 5.7 min |
| All of them queued behind a large job that ends | **0.33 s** | 3.4 s | 5.5 min |

For Slurm with its default settings, the time was measured with 200 jobs and multiplied by five.

## While everybody asks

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

### Concurrent array queries in development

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

### Reader handoff and reuse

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

## The scheduler on large clusters

No such cluster has run purr yet: this is the real scheduler in a benchmark, `purr-sim bench`, with
nodes that are all busy and 10,000 jobs waiting.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/scheduler-dark.svg">
  <img src="assets/scheduler-light.svg" width="100%" alt="Time of one pass over 10,000 waiting jobs against the number of nodes">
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

## GPUs

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/gpu-dark.svg">
  <img src="assets/gpu-light.svg" width="100%" alt="A real GPU, second by second: its owner computes a third of the time, and a guest nearly all of the rest">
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

## What it costs to have it

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/footprint-dark.svg">
  <img src="assets/footprint-light.svg" width="100%" alt="Memory, wakeups, daemons and lines of code of purr and Slurm">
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

## After a crash

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/durability-dark.svg">
  <img src="assets/durability-light.svg" width="100%" alt="Of a hundred accepted jobs, how many are left when the controller is killed and started again">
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

## Conditions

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
