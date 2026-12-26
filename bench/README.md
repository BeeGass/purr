# Benchmarks

The numbers and figures in the [documentation](../docs/performance.md) come from here.
`compare.sh` runs a private, unprivileged Slurm and purr by turns on one machine, each with one
node, its own ports and its own directories. It never touches an installed cluster: every command
is refused if it would not reach the private one.

```bash
cargo build --release -p purr
bench/compare.sh srun_true sbatch_submit deep_queue backfill_latency crash_durability footprint
SCENARIO_TIMEOUT=600 bench/compare.sh storm
SYSTEMS="tuned purr" bench/compare.sh burst
COUNT=200 SCENARIO_TIMEOUT=600 SYSTEMS=slurm bench/compare.sh burst
```

It needs an installed Slurm 25.11 with a running `munged`, `jq`, and nobody else on the machine if
the numbers are to mean anything. If the machine has a scheduler already, run it within one of its
jobs: it uses the CPUs that it is given.

| Script | What it measures |
|---|---|
| `srun_true.sh` | `srun true` on an idle cluster, one after another |
| `sbatch_submit.sh` | How long `sbatch` takes, alone and with eight at once |
| `deep_queue.sh` | Commands while 10,000 jobs wait |
| `backfill_latency.sh` | When a small job starts, with and without a blocked large one ahead of it |
| `burst.sh` | 1,000 jobs that run `true`, until the last one is over |
| `storm.sh` | `sbatch` and `srun` while 16 clients list 5,000 jobs without a pause |
| `crash_durability.sh` | How many accepted jobs are missing after `kill -9` of the controller |
| `footprint.sh` | Memory, wakeups and CPU time of the daemons, with an empty queue and a long one |
| `gpu_timeline.sh` | A real GPU, second by second, with a job that rests now and then and a guest beside it |

**Slurm, tuned** looks for jobs to backfill every second instead of every 30, does not batch
submissions, and has an empty epilog, because without one it does not look for the next job when
one ends. The epilog costs some 10 ms for each job. Neither system limits what jobs use, since that
would take root for Slurm.

Results go to `bench/out`. `BENCH_BASE` names another file system for the state of both systems,
`PURR` another binary, and `BENCH_NODE_CPUS` and `BENCH_NODE_MEM` how many CPUs and MB of memory the
node has. A scenario ends after `SCENARIO_TIMEOUT` seconds, 240 if it is not set; Slurm with its
default settings needs more for `storm`, and for `burst` too unless `COUNT` is lowered.

## From results to figures

```bash
cargo run --release -p purr-sim -- bench --nodes 10,30,100,300,1000,3000,10000 --pending 10000 \
    > bench/out/scheduler.txt
bench/collect.sh bench/out                                # writes the tables in results/
bench/gpu_timeline.sh target/release/purr > bench/results/gpu.tsv
just figures                                              # draws docs/assets/*.svg
```

[`results/`](results) has the tables behind the published figures. Two of them are not measured by
a script: `size.tsv` counts lines of code (without comments, blank lines and tests; for Slurm the C
files and headers of its repository), and `checks.tsv` what is said about the
[checks](../docs/correctness.md).
