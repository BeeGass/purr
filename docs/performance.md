# Performance

A scheduler should be something you do not notice. This page says how close purr comes, next to
Slurm 25.11.2 on the same machine, and where it does not.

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

**Slurm, default** is Slurm as it comes. **Slurm, tuned** looks for jobs to backfill every second
instead of every 30, does not batch submissions, and has an empty epilog so that it looks for the next
job when one ends. Few sites run it like that, but it is the fairer comparison.

## Waiting

| Median, in milliseconds | purr | Slurm, tuned | Slurm, default |
|---|--:|--:|--:|
| `sbatch` returns | **0.96** | 1.24 | 1.20 |
| `srun true` has run | **5.0** | 24.6 | 14.3 |
| The next job starts after one that has just ended | **4.1** | 427 | 2,980 |
| A small job starts beside a large one that waits | **15** | 444 | 24,000 |
| `squeue` with 10,000 jobs in the queue | **11** | 27 | 28 |
| `squeue -j` for one of them | **0.69** | 1.20 | 1.19 |
| `scontrol show job` for one of them | **0.80** | 1.21 | 1.19 |
| `scancel` of a waiting job | **0.79** | 1.04 | 1.01 |
| `squeue` with an empty queue | **0.65** | 1.00 | 1.00 |

Starting any program takes 0.2 ms here, so the quickest commands cannot get much quicker.

The large differences have one cause. Slurm looks for work when a timer says so. purr has no such
timer: a job starts when something changes that lets it start. The rest is the disk, and the cost of
starting a process.

A small job beside a large one takes longer than the next job in line because there is a pause before
each: an SSD that has been idle for a moment takes some 10 ms to wake up.

## Many short jobs

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/figures/throughput-dark.svg">
  <img src="../.assets/figures/throughput-light.svg" width="100%" alt="Jobs per second when a thousand jobs run a program that does nothing: purr 487, tuned Slurm 297, Slurm with its default settings 2.9">
</picture>

| Until the last of 1,000 jobs is over | purr | Slurm, tuned | Slurm, default |
|---|--:|--:|--:|
| An `sbatch` for each, eight at once | **2.1 s** | 3.4 s | 5.7 min |
| One job array | **2.0 s** | 3.3 s | 5.7 min |
| All of them queued behind a large job that ends | **2.0 s** | 2.5 s | 5.5 min |

For Slurm with its default settings the time was measured with 200 jobs and multiplied by five.
Thousands of tasks of a few milliseconds each are better off in one job with
[workers that fetch them](sweeps.md), whatever the scheduler.

## When everybody asks

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/figures/load-dark.svg">
  <img src="../.assets/figures/load-light.svg" width="100%" alt="How long sbatch and srun take while it is quiet, and while sixteen clients list a queue of 5,000 jobs without a pause. The table below has the numbers.">
</picture>

Sixteen clients list a queue of 5,000 jobs again and again, as fast as they can, and somebody wants
to work meanwhile:

| Median, in milliseconds | purr | Slurm, tuned |
|---|--:|--:|
| `sbatch`, nobody asks | **0.89** | 1.45 |
| `sbatch`, while everybody asks | **3.1** | 17 |
| `srun true`, nobody asks | **6.0** | 1,000 |
| `srun true`, while everybody asks | **17** | 1,000 |
| Lists of 5,000 jobs answered in a second | **1,300** | 340 |

With 5,000 jobs in its queue, tuned Slurm starts `srun` at the next turn of its timer, which is one
second. purr answers lists from [a copy of its state](design/architecture.md#reading-snapshots), so
that readers do not hold up the scheduler.

## Your disk decides

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/figures/storage-dark.svg">
  <img src="../.assets/figures/storage-light.svg" width="100%" alt="sbatch and srun true with the state in memory, on XFS and on Btrfs. purr gets slower with the disk; Slurm does not, because it does not wait for it.">
</picture>

purr answers `sbatch` when the job is on disk. That is a promise, and it has a price that depends on
where `StateSaveLocation` and `SlurmdSpoolDir` are:

| Median, in milliseconds | purr | Slurm, tuned |
|---|--:|--:|
| `sbatch`, in memory (`tmpfs`) | **0.72** | 1.19 |
| `sbatch`, XFS on NVMe | **0.96** | 1.24 |
| `sbatch`, Btrfs on NVMe | 4.7 | **1.26** |
| `srun true`, in memory | **1.7** | 24.4 |
| `srun true`, XFS on NVMe | **5.0** | 24.6 |
| `srun true`, Btrfs on NVMe | **18** | 24.7 |

On Btrfs a small synced write costs several milliseconds. If you have the choice, put the state on XFS
or ext4; the files are small. Slurm is as fast on any of them, because it does not wait. What that
means is the next section.

## After a crash

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/figures/durability-dark.svg">
  <img src="../.assets/figures/durability-light.svg" width="100%" alt="Of a hundred accepted jobs, a hundred are left with purr and one with Slurm when the controller is killed and started again">
</picture>

| `sbatch` has accepted | and `kill -9` comes | purr loses | Slurm loses |
|---|---|--:|--:|
| 100 jobs, one after another | at once | **0** | 99 |
| 1 job | at once | **0** | 1 |
| 120 jobs, ten a second | at once | **0** | 14 to 18 |
| 100 jobs, one after another | six seconds later | **0** | 0 |

Slurm saves its jobs every few seconds. What it accepted since then is gone if `slurmctld` dies, and it
hands out the same job ids again. Each row was tried three to nine times with either system. These
trials kill a process; they do not cut the power or break the disk. Against a lost disk there is a
[standby controller](design/format-7.md#what-survives-a-controller-failure).

## What it costs to have it

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/figures/footprint-dark.svg">
  <img src="../.assets/figures/footprint-light.svg" width="100%" alt="Memory with an empty queue and with 10,000 jobs, wakeups when idle, and daemons to run, for purr and for Slurm. The table below has the numbers.">
</picture>

| | purr | Slurm, tuned |
|---|--:|--:|
| Memory, empty queue | **7 MB** | 13 MB |
| Memory, 10,000 jobs waiting | **31 MB** | 86 MB |
| Wakes up when idle, times a second | **0.1** | 134 |
| Daemons to run, with accounting | **1** | 5 |
| Installed | 18 MB | **16 MB**, and a database |
| Lines of code, without comments and tests | **195,000** | 522,000 |

Memory and wakeups are those of the controller and of one node's daemon together: one process for
purr, `slurmctld` and `slurmd` for Slurm, without `munged`, `slurmdbd` and its database. Started as
`purr-daemon`, which has no commands in it, purr takes 6 MB and 30 MB.

## Large clusters

No large cluster of real machines has run purr yet. There are two ways to learn something without one.

**64 nodes on one machine.** Real daemons, real TCP connections, but no network between them:

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/figures/cluster-dark.svg">
  <img src="../.assets/figures/cluster-light.svg" width="100%" alt="With 64 node daemons on one machine purr launches 64 ranks 28 times as fast as Slurm, answers 2.9 times as many queue queries, needs 2.3 times less memory, and is 1.3 to 1.5 times as fast at two-node jobs, sending a file and starting the cluster.">
</picture>

This was measured with a build shortly before 0.2.2. When the first controller was killed, the standby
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

- **On Btrfs**, `sbatch` takes 4.7 ms and Slurm's 1.3 ms. Eight clients at once submit 870 jobs a
  second, and 3,600 with Slurm. On XFS it is 4,800 against 3,700.
- **Against its own first version.** 0.1.0 needed 2.0 ms for `srun true` and 0.42 s for the thousand
  jobs in the same setup. Since then a node also syncs what it knows about each job, five small files,
  so that a crash cannot leave one of them empty. `StateSaveLocation` and `SlurmdSpoolDir` on a quick
  file system matter for that reason.
- **The slowest of many steps on a GPU.** With a build of December 2026 one step in twenty took 404 ms,
  and 334 ms with Slurm; the medians were the same. 0.2.2 keeps its GPU meter running between steps to
  avoid that, which has not been measured on a real card yet.
- **Size on disk.** Two programs and two libraries for MPI take 18 MB.

## How it was measured

| | |
|---|---|
| Versions | The released `purr-0.2.2-linux-x86_64`, and Slurm 25.11.2 as Ubuntu 26.04 packages it |
| Machine | AMD Ryzen 9 9950X3D, of which each measurement had 4 cores and 8 threads; 1 January 2027 |
| State | On XFS on an NVMe SSD for both, unless it says otherwise |
| Rounds | Three, the systems by turns, each with a fresh state; two for the start times beside a large job. A figure shows the mean of the medians. The rounds differ by a few per cent |
| Setup | One container for both, without limits on what jobs use, since those take root |
| GPU, 64 nodes | Measured earlier on the same machine, as their sections say |

The [tables behind the figures](../bench/results/0.2.2) are in the repository, and CI checks that the
figures agree with them. To measure on your machine, you need an installed Slurm and nobody else on it:

```bash
cargo build --release -p purr
bench/compare.sh srun_true sbatch_submit deep_queue burst
```

[Benchmarks](../bench/README.md) explains the scripts. We would like to
[hear what you find](https://github.com/BeeGass/purr/issues), most of all from clusters of real machines
and from people who have tuned Slurm for years.

Older numbers are in the [archive](benchmarks/archive.md): 0.1.0, and the development of its
successors. The [comparison of the development builds](benchmarks/slurm-comparison.md) covers MPI,
failover and 208 commands compared one by one.
