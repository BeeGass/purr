# Measuring controller advice

[Findings and trade-offs](../../docs/controller-experiments.md) ·
[Recorded study](../results/controller-study/) · [Live Slurm checks](../README.md)

This is a standalone Rust package. It depends on the project's scheduler
and simulator. The installed controller has no dependency on the experiment.
No command here submits the simulated jobs to a cluster. On Manifold the
benchmark process itself runs inside a Purr allocation.

## Six-policy follow-up

`just controllers` runs the default [six-policy experiment](../../docs/controller-confirmation.md).
It uses 50 fresh seeds from 1001 through 1050, 256 jobs on 32 slots and
six scenarios. The gated scheduler feature adds two nontransferable wide
reservations only when a replay explicitly selects them. The threaded
worker uses Guarded EKF. The iterated smoother remains a reference only.
The command writes a new directory under `bench/out/` and reports its path.

`just controller-gate` recomputes the operational decision on the
[archived campaign](../results/controller-study/confirmation/). Expect
**exit 1** because the candidates missed rollout criteria. Exit 2 from
`promotion.py` means unusable evidence. The archive check in CI compares
the regenerated decision with the recorded rejection. It cannot authorize
deployment. The separate Slurm workflow continues to fail on any observed
loss against either Slurm profile.

For a fresh historical check, first prepare the two [Frontier archives](#frontier-data)
and their day extracts. In an allocation, use an absolute path for
`data` and keep the 2024 and 2025 ZIPs there.

```bash
python3 -B bench/controllers/warm.py "$data" --reference "$data/frontier"
FRONTIER_WARM="$data/warm" TRACE_WORKERS=4 just controllers
```

Without `FRONTIER_WARM`, the command runs the synthetic workload and
calibration only. A successful partial run gives no promotion verdict.
Each warm replay starts with the preceding Sunday. Only Monday arrivals
contribute to the reported waits. The runner checks the original day
digests and rejects a modified or incomplete warm-up boundary.

For controlled CPU and file-I/O observations, use Linux with pressure
stall information under `/proc/pressure`. Run the following inside the
allocation after building the standalone binary. Use the paths defined
in the reference commands below.

```bash
"$bin" capture > "$out/probes.csv"
"$bin" score-sensors "$out/probes.csv" > "$out/measured.csv"
"$bin" actor > "$out/guarded-worker.csv"
```

The promotion procedure keeps live workload evidence open. Do not
substitute the short controlled runs for a longitudinal shadow trial.

## Original exploration

From the repository root, use the pinned Rust toolchain, Bash, Python
3.11 or later, and `just`. The first build needs the crates in this
package's separate lockfile. The full run does not need Slurm or a GPU.

```bash
just controllers quick
just controllers full
```

The script creates a private, unique directory under `bench/out/`. The
full run uses 19 policies, 19 workload seeds (101–119), 11 scenarios and
256 jobs on 32 slots per case. The short run checks all policies on 48
jobs with one seed and makes no statistical inference. Both test a real
advice worker and run separate estimator and timing experiments.

For individual commands, run the following inside your allocation.

```bash
set -euo pipefail
cargo build --release --locked --manifest-path bench/controllers/Cargo.toml
bin="${CARGO_TARGET_DIR:-bench/controllers/target}/release/purr-controllers"
out=$(mktemp -d)
"$bin" suite 19 256 32 101 > "$out/queue.csv"
"$bin" reference 19 256 32 101 > "$out/reference.csv"
"$bin" calibrate 8 192 > "$out/calibration.csv"
"$bin" micro > "$out/cost.csv"
"$bin" reference-actor > "$out/actor.csv"
python3 -IB bench/controllers/report.py --first-seed 101 --seeds 19 "$out"
python3 -B bench/controllers/check.py "$out"
python3 -IB bench/controllers/figure.py "$out/paired.csv" "$out/figures"
```

`bash bench/controllers/check.sh` verifies the published observations
without repeating the measurements. It recomputes the paired comparisons
and both figures. The Rust tests also compare individual launch decisions
with the independent event driver, check analytical Jacobians against
finite differences, compare a smoother step with a dense solve and reject
stale or inconsistent inputs. Cost columns include elapsed wall time and
will vary. The seed, schedule, replay checksum and outcome metrics should
repeat on the same platform and toolchain.

For the saved campaign, `queue.csv` has one record per scenario, policy
and seed. `reference.csv` contains independent timer-based and timer-free
replays for the seven fault-free cases. `paired.csv` compares complete
matched blocks. Positive `delta` means a larger value than the stated
baseline. Check `better` before interpreting its sign. Time columns and
the variation of control commands depend on the measurement path. Lower
command variation alone cannot establish a better queue policy.

## What the policy can know

[The driver](src/replay.rs) owns the realized duration. With the single
exception of the labelled oracle, [the advisor](src/advice.rs) receives
only submitted requests, completed outcomes and current observations.
Arrivals and completions occur at their exact integer seconds. The next
dispatch sees simultaneous completions before a capacity loss. The
driver checks exclusive occupancy, placement widths, job conservation
and the equality between elapsed busy slot-seconds and useful work plus
failed attempts. Initial and final partial intervals count exactly.

The mixed sweep scales **interarrival gaps only** to 50%, 85%, 100% and
120% offered work. The amount of useful work stays fixed. `knee` names
the 100% stress point. It is not an estimate of the true saturation
point. The `accurate` control sets every requested limit to its realized
duration. `burst` groups arrivals. `drift` changes the latent duration of
each family halfway through the sequence. The other cases replay the
mixed inputs with one disturbance. The driver drains every job. There is
no feedback from users resubmitting work faster.

Each model sees homogeneous whole slots. No GPU, fabric, memory-pressure
or power telemetry was collected. The GP features with unavailable inputs
are constant. The synthetic replay emits noisy progress and throughput.
The independent calibration task uses a different generating process.
Real traces supply no invented progress. With no sensors, policies that
differ only in online filtering can tie.

* [Runtime prior](src/gp.rs) uses at most 32 completions per signature
  and 128 signatures in queue replay. The standalone calibration uses up
  to 64 points. Cached Cholesky solves allow the global prior to change
  without silently reusing an obsolete fitted mean. For elapsed time
  `e`, quantile `q` and survival function `S`, solve
  `S(total) = (1 - q) S(e)`. Clip at the hard limit.
* [Nonlinear filtering](src/filter.rs) uses intrinsic log duration, log
  curve steepness and contention. The iterated filter relinearizes at
  each accepted step. The rolling smoother updates its starting prior
  only with the outgoing sample. A higher iteration count can cost more
  than it helps. The intrinsic-label ablation uses a bounded, uncertainty-
  weighted correction to the completion label.
* [Feedback](src/control.rs) integrates healthy capacity over a 600 s
  horizon. Bursts are separated from ordinary arrivals. The 10-step
  Riccati design precomputes gains for an assumed response and projects
  commands onto amplitude and slew bounds. The assumed dynamics have
  not been identified on a production cluster. This is a projected
  control law, not an exact constrained optimum. Its targets affect
  priority preferences only.
* [Threaded publication](src/actor.rs) uses a single pending frame and
  nonblocking submission. Invalid input and dropped frames invalidate
  the current generation. The timing experiment exercises real threads.
  Deterministic replay instead calls the advisor synchronously at logical
  ticks so that OS timing cannot change scheduling decisions.

## Replay a numeric trace

Use exactly this header and six unsigned decimal integer fields. Times are
seconds. Submissions start at zero in ascending order. Width is in slots.
Use an opaque numeric class for the signature and a group from 0 through
3. Include only jobs with a known positive duration at most the limit.

```csv
submit_s,nodes,limit_s,actual_s,signature,group
0,4,1800,610,101,0
12,2,900,240,102,1
```

```bash
"$bin" trace jobs.csv 32 > "$out/trace.csv"
```

Each trace gets normal operation, a simulated restart and temporary
capacity loss. The trace starts empty. Timings and signatures can be
sensitive even without user names. Keep original traces private.

## Frontier data

Get the [two JSSPP archives](https://www.jsspp.org/workload/index.php?page=frontier25)
as `frontier-2024.zip` and `frontier-2025.zip` in a new private directory.
The preparation script checks file digests, record counts, time order and
exact field layout before writing any output. Run the commands inside a
scheduled allocation. Full-day runs can take much longer than the synthetic
campaign. The default loop runs them serially.

```bash
set -euo pipefail
data=/absolute/path/to/private-directory
python3 -IB bench/controllers/frontier.py "$data"
mkdir "$data/prefix-results" "$data/day-results"
for file in "$data"/frontier/20*.csv; do
    key=${file##*/}
    "$bin" trace "$file" 9856 > "$data/prefix-results/$key"
    "$bin" trace "$data/frontier/days/$key" 9856 > "$data/day-results/$key"
done
python3 -IB bench/controllers/panels.py "$data/frontier/audit.json" \
    "$data/prefix-results" "$data/day-results" > "$data/frontier.csv"
```

The [OLCF hardware description](https://docs.olcf.ornl.gov/systems/frontier_user_guide.html)
gives the nominal 9,856 nodes. The archive's allocation counters can be
processor counts. The loader reads the explicit whole-node width from
`frontier:excl:Nx112`. It uses [SWF status 1](https://www.cs.huji.ac.il/labs/parallel/workload/swf.html)
as a completion proxy, drops invalid or out-of-limit rows, preserves
within-window gaps and sizes, and derives a signature from width and
requested duration. Its four group bins do not reproduce billing accounts.
The eight days are the first Mondays strictly after each quarter starts.
The shorter samples overlap their corresponding days, so never pool them
as 16 independent traces. No run reconstructs actual maintenance, initial
occupancy, partitions, GPUs or Frontier's original scheduling decisions.

### Attribution

Ketan Maheshwari, Dalibor Klusáček, Frédéric Suter and Wesley Brewer,
*Workload Traces from the Frontier Exascale Supercomputer*, JSSPP 2026,
LNCS 16980. We acknowledge the Oak Ridge Leadership Computing Facility
and ORNL staff for providing the traces, and the e-INFRA CZ resources
(project 90254) used in preparation. The Frontier-2024-2025 dataset arose
under UT-Battelle, LLC's DOE contract DE-AC05-00OR22725. Retain the
archives' LICENSE.txt acknowledgments when using the data.
