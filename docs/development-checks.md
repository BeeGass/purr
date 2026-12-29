# Development checks

Use the [requirements register](feature-coverage.md) for the status of individual
features. This page records local observations for the integrated development tree
on 27 December 2026. Publication and workstation activation are separate decisions.

The [format 5 assessment](format-5-checks.md) supersedes the current-status
claims below. Keep the older timings tied to their source generation.

## Format 4 verification

The [remaining work](feature-coverage.md#follow-up-on-the-seven-format-4-gaps)
includes site integration, command compatibility and performance requirements.
The older format 3 measurements follow the current results for comparison.
The two development snapshots share the package version string. Identify a
candidate by its digest and keep their writable state directories separate.

### Scheduler cost

The [48 raw measurements](../bench/results/development-v4-scheduler.tsv)
compare release `1488387` with the new format 4 simulator, each optimized
and pinned to the same hardware thread. The input has 10,000 busy simulated
nodes and 10,000 queued jobs. Four runs per binary used the order release,
development, development, release, development, release, release,
development. Each cell is the median of four observations. Submission cost
uses 200 additional submissions per observation. Full pass cost uses the
middle of three passes. The RSS increase is sampled in whole MiB, so a
zero can hide a small increase.

| Request mix | Width | Submit µs, release | Submit µs, development | Full pass ms, release | Full pass ms, development | RSS increase MiB, release | RSS increase MiB, development |
|---|---|---:|---:|---:|---:|---:|---:|
| Repeated | 1 node | 0.30 | 0.40 | 0.879 | 1.008 | 1 | 3 |
| Repeated | Parts of 2–16 nodes | 0.40 | 0.50 | 6.376 | 6.033 | 2 | 2 |
| Repeated | 2–16 whole nodes | 0.40 | 0.40 | 138.103 | 134.777 | 0 | 0 |
| Distinct | 1 node | 120.05 | 1.55 | 3.147 | 3.977 | 319 | 21 |
| Distinct | Parts of 2–16 nodes | 158.75 | 1.80 | 40.917 | 42.155 | 470 | 11 |
| Distinct | 2–16 whole nodes | 227.15 | 2.25 | 138.114 | 135.066 | 420.5 | 11 |

With many distinct shapes, the largest reduction in absolute submission time
was for whole nodes, from 227.15 to 2.25 µs. The scheduler shares immutable
candidates for matching unfiltered CPU and memory shapes. It still checks live
reservations. Some costs increased. The distinct single-node full pass took
3.977 ms, up from 3.147 ms. For repeated single-node requests, submission
rose from 0.30 to 0.40 µs. These are synthetic scheduling costs on one host.
They exclude network transport, job launch and disk commits.

### Concurrent reads and cancellations

The [query workload](../crates/ctld/tests/query_storm.rs) used eight readers.
Each round checked 50,000 replies to a 64-task array query. Every round also
issued 64 durable launch probes before reading and 64 under load. The
[raw timings](../bench/results/development-v4-queries.tsv) include dispatch
and the selecting scheduler pass separately. The four trials used the earlier
full scan, the indexed reader twice, then the full scan again. Both used the
same test program and the same Slurm allocation. Other jobs used the host.

| Reader | Tracing | Other held tasks | Round 1 | Round 2 |
|---|---|---:|---:|---:|
| Full scan | Off | 0 | 6.209 s | 3.259 s |
| Indexed | Off | 0 | 3.213 s | 3.218 s |
| Full scan | Off | 5,000 | 4.653 s | 3.449 s |
| Indexed | Off | 5,000 | 3.276 s | 3.674 s |
| Full scan | On | 5,000 | 7.140 s | 3.747 s |
| Indexed | On | 5,000 | 3.546 s | 3.455 s |

Rows for the same tracing mode, background population and run share one
query duration. The schedule rows are present only with tracing enabled.
There are 16 rounds and 800,000 checked queries. A known single array now
costs at most the smaller of its assigned extent and a full scan, apart
from a minimum threshold of 64 IDs. A very sparse extent, missing metadata
or a multi-selector query uses the original scan. Disconnected clients
release unclaimed work. Workers may finish work already taken. The
[tests](../crates/ctld/src/reader.rs) compare serialized answers for
sparse and partially purged arrays, filters and visibility boundaries.

The untraced trials with 5,000 unrelated tasks overlap. For the indexed reader
with tracing, the median scheduler pass rose from 1 to 5 µs under pressure in
both trials with 5,000 unrelated tasks. One untraced dispatch reached
473.671 ms. These observations leave zero interference unestablished.

In the [race trials](../bench/results/development-v4-races.tsv) a single
node received all 15 orders before acknowledging any loser. Each trial
rotated the winner across all 16 positions. In the two indexed runs the
medians from reporting success to receiving the final order were 4.909 and
4.937 ms. The respective maxima were 17.269 and 35.751 ms. The
[earlier 837.127 ms observation](agents.md#winning-on-a-measured-outcome)
still matters. Process exit, delayed delivery and restart have no measured
deadline here. The stopped-child regression also checks that cancelling 32
pending losers produces exactly one history entry each with no repeated
stop notifications.

### Controller and storage measurements

The [optimized controller trial](../crates/purr/tests/measure.rs) used a
private controller, a 4,240-byte shared environment and no executing nodes.
Idle resident memory was 8,512 KB. At 20,016 pending jobs it was 70,828 KB.
A single client submitted 255 jobs/s and 32 clients submitted 4,090 jobs/s.
The median single-job lookup over an open connection was 1.157 ms alone
and 1.170 ms during full listings. The corresponding p99 values were
1.243 and 1.770 ms. Whole listings took a median 48.469 ms over 103 samples.

The [storage trial](../crates/store/tests/store/bench.rs) used a private
temporary directory on the local cache volume. Waiting for each individual
event to become durable yielded 260 commits/s. Batched or asynchronous
throughput should be compared separately. The million-record synthetic
history used 242 MiB with a 2 MiB index and opened in 222 ms. For 100,000
jobs, replaying the 29 MiB journal took 107 ms, while loading a 41 MiB
snapshot took 207 ms. This particular snapshot cost more time to load.

### Proofs, simulation and integration

The locked, offline Linux workspace run exercised 51 test programs with
strict Clippy and all targets. Standard Rust harnesses reported 1,761 passed,
zero failed and 23 ignored. Two command harnesses reported another 94 and 10
passes. The node harness reported 157 passes. Its host run included 37
explicit early returns for prerequisites, including the real GPU test. These
counts describe test runners. They do not imply 2,022 distinct qualified
behaviors. Optional suites and measurements below overlap those checks.

The default VM runner uses the workspace test profile. Its node harness
reported 157 passes, and the system, SSH, service, five-host and pool
suites reported 47, 20, 19, 34 and 10 passes respectively. The reboot test
waits for the actual non-requeueable process before rebooting its guest.
One earlier run that waited only for allocation observed `FAILED` instead
of `NODE_FAIL`. The synchronized check passed on the test and optimized
builds. This covers loss of a running task. Loss during launch remains a
separate timing case. The optimized binary also passed the rank shell,
hybrid device, resource accounting and worker pool guest scripts.

| Area | Observed result | Limits |
|---|---|---|
| [Lean](../proof/README.md) | 2,548 theorems in 4,517 declarations. The audit allowed only `propext`, `Classical.choice` and `Quot.sound`. 47 core comparison tests, nine retained scheduler regressions and five structured-command tests passed. | Theorems cover the stated models. The Rust comparisons use finite inputs. Kernel replay was repeated for changed modules. |
| [TLA+](../proof/tla/README.md) | All 382 configuration verdicts matched. Of these, 71 expected success and 311 expected a specific counterexample, including reachability witnesses. The 267 mutation controls also passed. Three sets of 300 core traces were accepted and 12 faulty variants rejected. | The quick run, nine longer configurations and six reader lifetime checks together account for 397 verdicts. Bounds and fairness assumptions are local to each model. |
| Fault simulation | Both retained seeds `13752` and `202650013` passed. 50,000 histories from `202612270` covered 235,971,005 actions, 213,240 budgeted starts, 7,075 budget rebindings and 1,335,283 launches. | The controller runs inside the simulator. Disk, nodes, networks and time are simulated. |
| Request fuzzing | A separate 3,000 histories of 2,000 steps each from `202612270` covered 3,913,914 requests, 287,369 admissions and 64,961 restarts. | These inputs include invalid and extreme requests. No completeness claim follows. |
| Historical clients and state | Three previous local clients issued live requests. A version 1 session and batch job survived controller upgrade. A forbidden legacy rename preserved the session. An older supervisor accepted a new compatible step. | [Local compatibility](installation.md#older-local-clients) is deliberately limited. Intermediate development layouts can differ under the same number. |
| Optional integrations | 32 MPI checks with MPICH and Open MPI in a private three-node container cluster. Standalone Lua and Wasm helpers, scope denial, policy reload and clean versus dirty Git reuse were exercised separately. | One physical host. Physical RDMA, GPU collectives, external peer identities and native macOS and Windows execution remain unqualified. |
| Device placement | Direct and nested two-package CPU tasks, reversed synthetic GPU ordinals, managed leases, mixed CUDA and ROCm masks and kernel device filters in disposable guests. | A simulated driver cannot establish throughput, physical memory reclamation or tenant isolation on a board. |

### Other measured workloads

Two test-profile runs used private daemons on one machine. Each worker trial
issued 12 requests per mode and included the reset handshake. The uneven
sweep assigned eight tasks to two workers. The launch trial used 64 local
daemons. The scope trial created 1,000 scopes and 5,000 jobs.

| Workload | During integration | Final repeat |
|---|---:|---:|
| Fresh CPU worker, median | 14,544 µs | 24,761 µs |
| Trusted resident worker, median | 184.5 µs | 201.5 µs |
| Fixed sweep, three runs | 1.457, 1.457, 1.463 s | 1.460, 1.463, 1.464 s |
| Pull sweep, three runs | 0.876, 0.870, 0.872 s | 0.950, 0.881, 0.837 s |
| Launch without MPI, median | 58.433 ms | 59.791 ms |
| Launch with PMI-2, median | 59.780 ms | 63.901 ms |
| Serial connection, enter scope, ping and close | 40.099 µs | 38.124 µs |
| 2,000 submissions, eight clients | 4.021 s | 3.027 s |

In the repeat, resident memory was 39,188 KB before the connection test,
39,268 KB after 60,000 connections and 45,576 KB after the submissions.
This does not simulate thousands of simultaneous users. The measurements
also vary with load on the host. The worker trial measures one trusted
CPU process and cannot establish GPU cleanup or isolation between users.

## Scheduler measurements for format 3

[Raw observations](../bench/results/development-scheduler.tsv) compare the
scheduler in release `1488387` with this tree. Both used optimized builds,
the same computer, one pinned hardware thread, the same deterministic requests,
10,000 simulated nodes and 10,000 pending jobs. The public [performance page](performance.md)
retains the earlier release measurements.

Each cell below is the median of four runs of that build. A run measures 200
additional submissions and takes the middle of three full passes. The memory
column measures the increase in process resident memory during queue construction.
The benchmark records it in whole MiB. A zero means it detected no increase at
that resolution. The build order was release, development, development, release,
development, release, release, development.

| Request mix | Width | Submit µs, release | Submit µs, development | Full pass ms, release | Full pass ms, development | RSS increase MiB, release | RSS increase MiB, development |
|---|---|---:|---:|---:|---:|---:|---:|
| Repeated | 1 node | 0.30 | 0.40 | 0.856 | 0.900 | 1 | 2 |
| Repeated | Parts of 2–16 nodes | 0.40 | 0.55 | 6.237 | 6.148 | 2 | 2 |
| Repeated | 2–16 whole nodes | 0.40 | 0.50 | 143.484 | 134.343 | 0 | 0 |
| Distinct | 1 node | 124.05 | 1.30 | 3.243 | 3.600 | 319 | 18 |
| Distinct | Parts of 2–16 nodes | 166.10 | 1.55 | 43.441 | 45.085 | 448 | 10 |
| Distinct | 2–16 whole nodes | 230.70 | 1.40 | 144.878 | 135.214 | 418 | 10 |

For unfiltered CPU and memory requests, equal-capacity nodes can share one
immutable candidate list. The scheduler checks a representative empty node,
derives how many such nodes are necessary, and still checks the live resource
calendar. Fixed per-node memory also permits a direct calculation of CPU task
slots. Other requests retain the general search.

Distinct submissions cost much less here. Repeated submissions were already
cheap in the release and cost 0.10–0.15 µs more in these runs. Full passes
improved on whole-node workloads and took longer on some partial-node workloads.
Four repetitions cannot characterize tail latency. The benchmark bypasses
command parsing, RPCs, durable commits, plugins, GPU measurements and the
optional controller policy for choosing preemption victims. A site with mixed
hardware or topology restrictions may see different results.

To repeat the scheduler portion, run the following in each source tree with
the same compiler and CPU allocation. Where a workload manager is active,
run the build and benchmark inside the allocation.

```sh
cargo build --release --locked -p purr-sim
"${CARGO_TARGET_DIR:-target}/release/purr-sim" bench --nodes 10000 --pending 10000 --cap 30
```

## Correctness and compatibility for format 3

| Area | What was exercised | Boundary |
|---|---|---|
| [Lean](../proof/README.md) | The axiom audit counted 1,878 theorems in 3,425 declarations. Eleven Rust comparison cases and nine retained counterexamples passed. | Theorems apply to their stated abstractions. The programs are compared on finite inputs. |
| [TLA+](../proof/tla/README.md) | Controller faults, early release, cancellation, preemption, checkpoint freshness, journal replay, budget conservation and undo expiry. Faulty variants need the expected counterexample and a passing control. | Each model has finite bounds. Real controller traces exercise the core protocol. Separate models have separate assumptions. |
| Controller simulation | Seeds `13752` and `202650013` exercise accounting at the instant a place is granted. The 50,000 histories starting at `202612270` covered 236,073,121 actions including 213,409 starts subject to budgets and 7,252 changes to live claims. | These histories exercise the controller in one process with simulated peers and clocks. The measurements and tests were run during integration. |
| MPI | 32 checks using MPICH and Open MPI in a private three-node container cluster, including aborts, failures, cancellation, repeated steps and cleanup. The larger rank test used 64 node processes. | All containers and processes shared one physical machine. A physical network, cross-node GPU collectives and other MPI providers need separate checks. |
| Storage and upgrades | The v1 and accounting v2 fixtures, snapshots, torn writes, exact event replay, mixed versions with a live session and a new step on a retained supervisor. | The v3 writer requires a fresh test directory or a backed-up store. Development snapshots sharing a format number are not interchangeable. |
| Authorization and isolation | Narrow tokens, repeated scope names, controller restart, operator and coordinator access, joined-step memory limits, private temporary storage, forced cleanup and SSH adoption. | Tests in disposable VMs and isolated clusters do not qualify the production driver or host configuration. |
| Other platforms | Clippy on both Apple client architectures and the Windows launcher target. Launcher unit tests ran on Linux. | Native macOS and Windows runtime testing of the combined tree remains open. |

## Before a workstation change

Verify the selected **binary digest**, configuration and restore path independently.
Test ordinary free capacity, borrowing reserved capacity, memory thresholds,
device fencing, idle reclaim and rapid increases in owner demand as separate cases.
Include an exclusive job and a disconnect between samples. Record device identity,
driver, physical measurements, grace intervals, the job's final state and the
original scheduler's recovery path. Keep the existing scheduler and operational
instructions in place until the owner authorizes a switch.
