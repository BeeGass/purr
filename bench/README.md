# Benchmarks

The numbers and figures in the [documentation](../docs/performance.md) come from here.
`compare.sh` runs a private, unprivileged Slurm and purr by turns on one machine, each with one
node, its own ports and its own directories. It never touches an installed cluster: every command
is refused if it would not reach the private one.

Use Linux with Bash 5.1 or newer, `jq`, GNU coreutils and Python 3.11 or newer for the gate.
Comparisons with Slurm need its real 25.11 commands in `/usr/bin`, daemons in
`/usr/sbin` and a running `munged`. A dedicated container works. On an existing
Purr installation, check that these paths do not point back to Purr. Use a
scheduled allocation for builds and measurements, keep the host otherwise quiet
and match the container CPU set and memory limit to the allocation.

For a quick offline check with synthetic clients and no cluster, run
`python3 -B bench/test_gate.py`. This also runs in `just verify 0`.

Use `just controllers quick` for the [offline advice experiment](controllers/README.md).
Its [results](../docs/controller-experiments.md) come from replay and
numerical tests. A replay cannot qualify a binary against live Slurm.

## Test against stock and tuned Slurm

On a Linux host with Docker and Cargo, run `just bench-slurm` from a clean
checkout. It builds the release binary and compares **disk mode** with stock
and tuned Slurm 25.11.2. The first run builds the [Ubuntu image](slurm/Dockerfile).
The [launcher](slurm/run.sh) uses private state, a fresh MUNGE key and no
host scheduler sockets. It prints the new results directory under `bench/out/`.
Allow at least two CPUs, 8 GiB for the container plus build headroom, and
several hours for the full suite. Reserve the host for the run. Set
`BENCH_BASE` to a directory on the drive to test. Repeat the suite separately
on every storage setup you care about.

```bash
just bench-slurm                       # all nine scenarios
just bench-slurm srun_true             # just the launch and empty-queue tests
bench/gate.sh /path/to/results --qualify full
bench/gate.sh /path/to/results --qualify srun_true
```

The [Slurm performance workflow](../.github/workflows/slurm-performance.yml)
runs automatically on pull requests to `dev` and `main` that touch the
scheduler, controller, store, node, daemon startup or benchmarks, as well
as the workspace manifest, lockfile or workflow itself. It also supports
manual runs. A new revision cancels the stale run for that PR.
It builds one checksummed candidate and runs each scenario on its own hosted
runner. Each runner measures all three systems in rotation. A failure in one
scenario leaves the others running. Download its artifact for the JSONL
measurements, completion receipts, log and verdict. Use the named scenario
when checking a shard. The full local check requires a common machine and
build across scenarios. Combining different GitHub runners cannot meet
that requirement.

### What fails

* **Exit 1** means at least one measured loss. The gate compares every
  round separately with each Slurm profile. More completed jobs or queries
  per second is better. Smaller durations and resource costs are better.
  Ties pass. A faster median cannot offset a slower maximum, higher CPU
  usage or one slower query. No tolerance or majority vote applies.
* **Exit 2** means the comparison could not be established. A missing
  baseline, changed binary, incomplete workload, invalid counter, failed
  command, absent receipt, lost Purr job or reused job number rejects the
  evidence. Check the scenario log first. In a multi-scenario run invalid
  evidence takes precedence over a measured loss.
* **Exit 0** from qualification means no measured loss on those workloads.
  Each of the three systems runs first, second and last once. The test
  checks the planned workload sizes, profiles and builds independently
  of the shell launcher. A one-round smoke test or an alternate durability
  mode cannot qualify.

For each latency series the gate compares every sorted sample with the
sample of the same rank in the paired round. It also checks the minimum,
mean, median, p90, p99 and maximum. The report shows the rank with the
largest candidate-minus-baseline gap. Several rows can describe the same
observation. On a short series p99 can be the maximum. A one-microsecond
loss still fails the run. Use the raw samples and repeat on an idle machine
to investigate noise before attributing a difference to the scheduler.

The tests include admission, completion, task starts, query throughput,
reported scheduling cycle times, recovery, PSS, process count, CPU time
as a percentage of one core and voluntary context switches per second.
The latter are not hardware wakeups. A scheduling cycle can cover different
amounts of work on the two systems. Direct execution of `true` is a host
control. The GPU timeline, simulations and multi-node studies need separate
experiments. This single-node suite makes no claims about those systems.

## Run a custom comparison

The commands below run inside an isolated environment with both schedulers
installed. Use a fresh results directory and the same workload for all
profiles. These exploratory comparisons have the same strict scoring but
can use a different selection of systems, counts and scenarios.

```bash
set -euo pipefail
cargo build --release --locked -p purr --bin purr
export PURR="${CARGO_TARGET_DIR:-target}/release/purr"
export RESULTS_DIR="$(mktemp -d)"
export BENCH_SEED=1 SCENARIO_TIMEOUT=1800 COUNT=200
export SYSTEMS="slurm tuned purr"
export GATE_ROUNDS=3 GATE_BASELINES="slurm tuned"
export GATE_SCENARIOS="srun_true sbatch_submit deep_queue burst"
bench/compare.sh -r "$GATE_ROUNDS" srun_true sbatch_submit deep_queue burst
bench/gate.sh "$RESULTS_DIR" purr | tee "$RESULTS_DIR/report.tsv"
```

For a focused test of one workload, including a released Purr binary as the
reference, set `PURR_REFERENCE` to the extracted release executable first.
This example also works on a host without Slurm. Use separate directories per
drive and record its model and mount options alongside the results.

```bash
export RESULTS_DIR="$(mktemp -d)"
export SYSTEMS="reference purr purr-crash purr-fast"
export GATE_BASELINES=reference GATE_SCENARIOS=array_boundary GATE_ROUNDS=4
export ARRAY_SIZES="255 256 257 1000"
bench/compare.sh -r "$GATE_ROUNDS" array_boundary
status=0
for mode in purr purr-crash purr-fast; do
    bench/gate.sh "$RESULTS_DIR" "$mode" || status=$?
done
test "$status" = 0
```

For a one-round smoke test use `-r 1` and `GATE_ROUNDS=1` with
`--validate-only`. Preserve the JSONL files, diagnostic output and `.ok`
receipts. Each scenario records its run ID, planned system order, slot, round,
workload, seed, affinity, kernel, storage identity, node limits, adapter,
version, commit mode and SHA-256 hashes of the client, controller and worker.
Set `BENCH_REVISION` explicitly for mounted sources without Git metadata.
The default is the checked-out revision where available. Binary hashes
distinguish local builds with identical version strings. The seed rotates the
starting system by one each round and repeats backfill jitter within each pair.
Use a multiple of the number of systems to balance every starting position.

### Read the measurements

After each timed submission phase the harness counts distinct job IDs on
the controller, including finished jobs. The parallel held phase includes
the earlier held jobs. Live submission rates measure admissions. Use the
burst scenario to measure completed work. Each array uses one submission
call. The crash test times the first successful queue listing after a
restart request, checks that it agrees with the fully started controller
and verifies each acknowledged job and the next job number.

`--validate-only` explicitly skips the speed verdict. It is useful for a
smoke test. Qualification rejects that option. A scoped comparison covers
only the systems and scenarios in its report. An early acknowledgement
under a weaker power-loss contract is a separate trade-off.

The array boundary scenario timestamps each task with Bash's first script
command. It reports time from submission to acknowledgement, earliest observed
task, and last observed completion, plus the cost of a `sinfo` request issued
immediately after acknowledgement. The timestamps include interpreter startup.
Completion includes marker writes, the probe and queue polling at 10 ms intervals.
Use the original `burst` scenario for uninstrumented `true` jobs.

| Script | What it measures |
|---|---|
| `srun_true.sh` | `srun true` on an idle cluster, one after another |
| `sbatch_submit.sh` | How long `sbatch` takes, alone and with eight at once |
| `deep_queue.sh` | Commands while 10,000 jobs wait |
| `backfill_latency.sh` | When a small job starts, with and without a blocked large one ahead of it |
| `burst.sh` | `COUNT` jobs (default 1,000) that run `true`, until the last one is over |
| `array_boundary.sh` | Admission, first observed task, query latency and completion around 256 tasks |
| `storm.sh` | `sbatch` and `srun` while 16 clients list 5,000 held jobs, plus foreground progress behind 5,000 eligible jobs |
| `crash_durability.sh` | How many accepted jobs are missing after `kill -9` of the controller |
| `footprint.sh` | Memory, voluntary context switches and CPU time of the daemons, with an empty queue and a long one |
| `gpu_timeline.sh` | A real GPU, second by second, with a job that rests now and then and a guest beside it |

The query test keeps the two effects separate. A half-node blocker leaves
room for a short command. With 5,000 held jobs, each profile runs 60
submission and launch pairs before and during query traffic. On fresh
state the same 5,000 jobs compete for the whole node. A foreground command
must make progress both with and without readers. The runner checks the
pending cohort, blocker and query workers in both cases.

For the active queue, a command still pending after 120 seconds is recorded
as a lower bound only when the controller confirms the job ID and reason.
The report marks that bound with `>=` and leaves the exact difference blank
(`-`). The pending command loses to a completed one. Two pending commands,
a missing job, a failed client or a missing measurement make comparison
impossible and return 2. The published 0.2.2 load figures used an eligible
backlog throughout. They are a separate experiment.

**Slurm, tuned** looks for jobs to backfill every second instead of every 30, does not batch
submissions, and has an empty epilog, because without one it does not look for the next job when
one ends. The epilog costs some 10 ms for each job. Neither system limits what jobs use, since that
would take root for Slurm.

Results go to `bench/out`. `BENCH_BASE` names another file system for the state of both systems,
`PURR` another binary, and `BENCH_NODE_CPUS` and `BENCH_NODE_MEM` how many CPUs and MB of memory the
node has. A scenario ends after `SCENARIO_TIMEOUT` seconds, 240 by default.
Set a longer timeout for stock Slurm and use the same workload size for each system.

## Redraw the published figures

Run `just figures` from the repository root. It writes every picture of the documentation twice, for
light and for dark pages, and measures nothing. CI draws them too and fails if one differs.

| In `.assets` | What | Drawn from |
|---|---|---|
| `figures/` | The [current measurements](../docs/performance.md) | [`results/0.2.2`](results/0.2.2); the 64 nodes and the shards from [`results/format7`](results/format7), the lent card from [`results/gpu.tsv`](results/gpu.tsv) |
| `diagrams/` | How things work | The SVG files in [`plots/diagrams`](plots/diagrams), which are drawn by hand |
| `terminal/` | Sessions in a terminal | The recordings in [`plots/terminal`](plots/terminal) |
| `*.svg` | The figures of [0.1.0](../docs/benchmarks/archive.md) | [`results/*.tsv`](results) |
| `format6/` | A development build | No longer redrawn |

To see what your own run of the benchmarks looks like:

```bash
bench/collect.sh bench/out my-results      # tables from what compare.sh has left
cargo run --locked --manifest-path bench/plots/Cargo.toml -- my-results my-figures
```

## Measure a new release

```bash
export RESULTS_DIR="$PWD/bench/out" SCENARIO_TIMEOUT=10800 COUNT=200 SYSTEMS="slurm tuned purr"
export BENCH_EXTRA_CONF=MinJobAge=10800
bench/compare.sh -r 3 srun_true sbatch_submit deep_queue footprint crash_durability backfill_latency burst storm array_boundary
GATE_ROUNDS=3 GATE_BASELINES="slurm tuned" bench/gate.sh "$RESULTS_DIR" purr
for disk in xfs btrfs tmpfs; do            # directories on file systems of these kinds
    RESULTS_DIR=bench/out/disk-$disk BENCH_BASE=/some/$disk SYSTEMS="tuned purr" \
        bench/compare.sh -r 3 srun_true sbatch_submit
done
cargo run --release -p purr-sim -- bench --nodes 10,30,100,300,1000,3000,10000 --pending 10000 \
    > bench/out/scheduler.txt
bench/collect.sh bench/out bench/results/X.Y.Z
```

Use the released program, with `PURR=` in front of its path. Two tables are not measured by a script:
`size.tsv` counts lines of code (without comments, blank lines and tests; for Slurm the C files and
headers of its repository), and `checks.tsv` has the totals of CI for the
[checks](../docs/correctness.md). Then point `CURRENT` in
[`plots/src/main.rs`](plots/src/main.rs) at the new directory.
[`conditions.json`](results/0.2.2/conditions.json) says what was measured, where and when.
