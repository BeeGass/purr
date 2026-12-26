# Performance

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
Queries are answered from a snapshot on another thread in purr, so they never hold up scheduling.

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
