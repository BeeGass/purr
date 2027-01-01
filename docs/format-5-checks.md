# Format 5 verification

This page records local development checks on 27 December 2026.
The [requirements register](feature-coverage.md) keeps the 67 original
requests and the additional compatibility work together. The [earlier
measurements](development-checks.md) belong to different development
snapshots. Identify a build by its source manifest and executable digest.
The package version alone cannot identify this checkout.

## Findings that changed the implementation

| Failure sequence | Required behavior and regression |
|---|---|
| A job finishes, the controller drops it, and its original memory pool is renamed or reassigned. | Keep the exact spool epoch, attempt, host and profile after eviction. [The controller](../crates/core/src/equipment.rs) refuses removal or movement before durable clearance. Capacity can shrink without dropping existing debt. |
| The first clearance query reaches a busy node. Its job directory later disappears. | [The node register](../crates/node/src/equipment/clearance.rs) retains the release receipt. A two-second controller retry remains armed until a matching answer or disconnect. A changed epoch cannot clear the hold. |
| The first supervisor connection fails after hardware acquisition. | Treat it as an interrupted transaction. Settle the workload, recover the adapter, and check durable evidence even if the job directory has already been confirmed. Missing required evidence keeps the node unavailable. |
| A reset fails after a batch script has written output. | [Cleanup failure](../crates/core/src/machine/runs.rs) drains the node and blocks automatic replay. GPU, MIG and CXL guest scripts count executions. Losing the script host cannot be treated as another host's refusal to launch. |
| A stale operator request or healthy startup reply arrives during a newer fault. | A [restart](commands.md#controlled-node-restarts) uses a durable increasing ticket on the same boot, a strict deadline after sync, a changed kernel identity and current health checks. A newer drain takes precedence. |
| Deleting the network link leaves an authenticated TCP session open. | [The tenant gateway](tenant-isolation.md#linux-tenant-gateways) checks connections, filters packets, destroys accepted sessions and checks again before acknowledging withdrawal. |
| A thread retires during enumeration and a live child disappears from a partial process listing. | [The process collector](../crates/node/src/procfs.rs) detects incomplete or changed thread sets and reconstructs the parent table. It accepts non-UTF-8 process names. Five back-to-back runs exercised 1,500 walks under thread churn. Live process inspection remains a sample. |
| A pending signal reaches the supervisor before a new session or cgroup exists. | [Signal dispatch](../crates/node/src/shepherd/step.rs) uses the live child handle on a missed group delivery. A deterministic test covers both sides of session formation. The original startup regression passed 20 consecutive repeats. |
| A race scope changes during an asynchronous policy check. | Admission rechecks the authenticated owner's path, opening and exact rule. The [controller test](../crates/core/src/machine/tests/scopes/races.rs) also tries a different scope with identical limits. |
| A new saved record uses its predecessor's header or changes the identity of an existing federated request. | [Bundle readers](../crates/cli/src/rerun/saved.rs) distinguish five layouts. [Federated identities](../crates/net/src/federation.rs) preserve the old encoding only for an exact v4 round trip. Fixtures include bytes produced by the earlier writer. |
| An OCI path is mutable while historical measurements are reused. | Namespace sizing hints by bundle path and ID. [Automatic reduction](../crates/ctld/src/server/sizing.rs) leaves the original request intact for a mutable bundle. |

## Formal checks and regression coverage

The complete Lean build audited **2,669 theorems across 4,730 declarations**.
Eight directly changed modules were replayed with `leanchecker --fresh`.
The comparison script reported 53 core conformance tests, nine scheduler
regressions, five structured command checks, one reader barrier test and
three Linux filter tests. These are test functions, many of which enumerate
hundreds or thousands of inputs.

TLC returned **530 expected verdicts** across the full run and the
seven added [startup signal checks](../proof/tla/StartSignal.tla).
Together they cover all 515 configurations. There were 85 passing
configurations and 430 expected counterexamples, including 365 fault injections whose
corresponding unmodified controls passed. The remaining 15 results were
three groups of 300 real core traces accepted and twelve deliberately
faulty builds rejected. The principal controller configuration explored
7,763,312 distinct states. The backing model explored 12,998 states
for safety and 8,630 for recovery. These are distinct searches with
different bounds. Their counts are not a percentage of program coverage.

[Lean](../proof/README.md) checks the executable mathematical specifications.
The audit permits only propositional extensionality, classical choice and
quotient soundness. The tests send concrete inputs to the compiled model
and compare Rust decisions. The network comparison runs the actual generated
instructions in a small interpreter, including byte order. The guest separately
exercises the Linux verifier and attachment path.

[TLA+](../proof/tla/README.md) checks bounded protocol models under the
fairness, storage and timing assumptions of each configuration. A reachability
check deliberately asserts that the desired state cannot occur and must
produce its counterexample. A mutation is accepted only when it breaks the
named property and the identical control without the fault passes.
The [backing](../proof/tla/Attachment.tla), [restart](../proof/tla/Reboot.tla)
and [batch retry](../proof/tla/AttemptEnd.tla) models track different failure
boundaries. None certifies a driver, durable storage, a network provider or
the entire compiled scheduler.

The optimized simulator ran 50,000 fault histories from seed `202612270`
with 235,971,099 simulated actions, plus the two regression seeds `13752`
and `202650013`. A separate run of 3,000 histories of 2,000 steps each
exercised 3,913,914 requests and 64,961 controller restarts. Both runs
finished without an invariant failure. The simulator uses modeled
peer and device behavior.

## What the guests actually execute

[The VM suites](../tests/README.md#virtual-machines) use disposable Linux
kernels. They run real unprivileged tasks, cgroup v2 controllers, network
namespaces, connection filters, mutual TLS, a rootless OCI runtime and
process cleanup. A separate policy guest exercises the Wasm worker and
socket policy. The reboot test uses a recorder and alternate boot IDs.
The mail provider writes local receipts. The GPU and CXL tests use simulated
device responses, memory and control files. The CXL guest also checks
the deployed cgroup memory limit. Physical memory movement is separate.

The [older-client tests](installation.md#older-local-clients) use v1–v4
executables for supported local operations. The store exercises read,
append and recovery with historical data. New node admission and new work
over authenticated or cross-site protocols require current participants.
Do not open the only copy of an existing store with a development build.

The [Linux children interface](https://man7.org/linux/man-pages/man5/proc_tid_children.5.html)
can omit live children during concurrent exits. The parent-table fallback
helps when the thread walk is incomplete. A kernel cgroup remains necessary
where complete process containment is required. Neither walk is an atomic
snapshot of a changing process tree.

### Commands and recovery

* [The array workflow](../crates/purr/tests/cluster/single.rs) submitted
  `#SBATCH --array=1-100%10`. Ten live tasks held the throttle across a
  controller restart. The test checked all 100 element identities, node
  and task variables, two rank environments, `afterok`, `afterany`,
  `singleton` and terminal accounting.
* [The rolling cancellation test](../crates/purr/tests/cancel_tree.rs)
  launched on a complete v4 cluster. The controller and three node daemons
  were replaced while the original supervisors stayed alive. The current
  controller cancelled the job and returned all three nodes to idle.
* [The two-owner test](../crates/purr/tests/cluster/service_lending.rs)
  observed a real process on each side of a daemon restart. The scripted
  98,303 MiB card had 96 shares. Four shares allow 4,095 MiB. A sample
  at 4,096 MiB ended only the excess owner with exit `0:125`. The other
  job recorded its own 3,000 MiB peak. [The opt-in CUDA comparison](../tests/README.md#gpus)
  was compiled but has not been run on physical hardware.
* The three-node MPI container tests passed 32 checks with MPICH and
  Open MPI. The optimized binary also completed barriers on 2, 16 and
  64 logical nodes. On 64 local daemons the median of five measured
  fences was 10.708 ms. All processes shared one machine.

## Local measurements

These trials ran on one shared Linux machine under bounded allocations.
Other compilation and verification work could run concurrently. Timings
are observations under those conditions. Fewer microseconds in a single
phase can coexist with a slower request overall.

### Scheduling 10,000 jobs on 10,000 simulated nodes

The [48 raw observations](../bench/results/development-v5-scheduler.tsv)
compare optimized simulators pinned to the same hardware thread. Four
observations per build alternate in order A, B, B, A, B, A, A, B, where
A is the 0.1.0 baseline and B is format 5. The table uses medians.
Each submission figure averages 200 further admissions. Full pass time
is the middle of three passes per observation. RSS deltas have whole-MiB
resolution before aggregation. The `few` case repeats request shapes
and `many` varies them.

| Shapes | Width | Submit µs A | Submit µs B | Full pass ms A | Full pass ms B | RSS MiB A | RSS MiB B |
|---|---|---:|---:|---:|---:|---:|---:|
| few | 1 | 0.35 | 0.5 | 0.9965 | 1.2445 | 1 | 3 |
| few | 2-16 | 0.5 | 0.6 | 7.314 | 6.9715 | 2 | 2 |
| few | full | 0.4 | 0.5 | 153.5365 | 158.314 | 0 | 0 |
| many | 1 | 139.3 | 1.7 | 3.6765 | 5.077 | 319 | 22.5 |
| many | 2-16 | 180.85 | 1.8 | 44.836 | 49.532 | 465.5 | 12 |
| many | full | 251.55 | 1.7 | 166.4035 | 152.513 | 411 | 12 |

With many one-node shapes, submission fell from 139.3 to 1.7 µs and
RSS growth from 319 to 22.5 MiB, while the full pass rose from 3.68 to
5.08 ms. Four of six median full-pass times rose. The broadest many-shape
case improved. Neither the test nor a placement theorem demonstrates a
global optimum for all workloads.

### Readers and cancellation

[Each query round](../bench/results/development-v5-queries.tsv) completed
50,000 requests with eight readers and a 64-task result. Each timing
distribution covers 64 probes. The scheduler is measured only when phase
tracing is on. Dispatch includes waiting for a durable reply and transport.

| Other held tasks | Tracing | Round seconds | Direct hits | Loaded dispatch p50 / p95 / max in ms | Scheduler p50 idle / loaded in µs |
|---:|---|---:|---:|---:|---:|
| 0 | Off | 2.868 | 38,069 | 4.515 / 4.862 / 4.991 | Unmeasured |
| 0 | On | 3.055 | 36,802 | 4.123 / 4.606 / 5.043 | 2 / 18 |
| 5,000 | Off | 2.937 | 38,176 | 4.183 / 4.816 / 5.226 | Unmeasured |
| 5,000 | On | 5.194 | 36,306 | 4.433 / 36.257 / 196.700 | 3 / 20 |

The [race test](../bench/results/development-v5-races.tsv) rotated the
winner across 16 live processes on four private node daemons. It measured
time from the observed winner exit to the **last** of 15 loser exits.
The 16 rounds without reader clients had median 7.295 ms, reported p95
12.053 ms and maximum 15.601 ms. The 16 rounds with readers had median
7.535 ms, reported p95 11.561 ms and maximum 14.883 ms. The program uses
the eighth and fifteenth sorted samples as its two reported quantiles.
The readers received 2,480 job, 19,110 node and 33,100 statistics replies.
The [separate fault trials](agents.md#race-cancellation-latency) include
recovery and delayed sync.

The [worker sample](../bench/results/development-v5-worker.tsv) times
twelve cold starts and twelve calls to a resident CPU program including
its reset handshake. The medians were 34.140 ms cold and 0.2875 ms warm.
It does not measure hardware cleanup. The isolated
tenant guest additionally tested fresh credentials and writable views
after a killed worker.

## Performance and deployment limits

See [50,000-query trials](benchmarks/archive.md#reader-handoff-and-reuse),
[process exit timing](agents.md#race-cancellation-latency) and
[pool timing](pools.md). Scheduling and query traffic still share resources.
Durability can delay the first order. A disconnected node cannot provide a
fixed process-exit deadline. A fast reset of an application-owned arena
provides no evidence about unmeasured device or host mappings.

The [remaining checks](feature-coverage.md#follow-up-on-the-seven-format-4-gaps)
include broader command parity, scheduling under load, physical clearance and
cancellation latency under faults. Keep those obligations separate from
[workstation activation](development-checks.md#before-a-workstation-change).
The production scheduler and documentation transition are independent of
building or testing the source.
