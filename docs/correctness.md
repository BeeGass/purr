# Correctness

How do we know a job keeps its place in the queue, or that the controller
remembers a submission after a crash? The scheduling proofs, protocol models
and tests with real processes answer different parts of those questions.

## Format 7 results

These numbers come from the [Revision 13 metadata](../bench/results/format7/metadata.json)
and [run record](../bench/results/format7/verified-all-axes-r13.json) (building on the
[Revision 12 gate](../bench/results/format7/unconditional-gate.json)) on one Linux x86-64
workstation. The [comparison with Slurm 25.11.2](benchmarks/slurm-comparison.md)
describes the environment and the measurements.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/format7/checks-dark.svg">
  <img src="../.assets/format7/checks-light.svg" width="100%" alt="Format 7 results for Lean (5,298 theorems), TLA+ (615 checks), Rust tests (2,404 passed), command comparisons (208 cases) and MPI (92 checks). The table below gives the counts and scope.">
</picture>

| Check | Recorded result | What was counted |
|---|---|---|
| [Lean audit](../proof/AuditRunner.lean) | 5,298 theorem declarations among 10,363 declarations | The audit walks the imported proof and optimization modules. The allowed axioms are `propext`, `Classical.choice` and `Quot.sound`. |
| [TLA+](../proof/tla/README.md) | 615 expected verdicts, 0 mismatches | The quick suite and traces of the Rust core include checks that must find a counterexample. The weekly run also includes the slow configurations. |
| [Workspace tests and simulation](../bench/results/format7/unconditional-gate.json) | 2,404 tests passed, 0 failed, 29 ignored | Revision 12 separately completed 50,000 fault seeds and 5,000 fuzz seeds. The PMI shim and Python SDK have separate test commands. |
| [CLI comparison](../bench/results/format7/slurm-diff-175.json) | 208 cases across 13 commands | 185 matched exactly and 23 had documented differences. Every result was classified. [Compatibility](compatibility.md) describes the differences. |
| [MPI](../bench/results/format7/mpi-3distro-real.json) | 92 of 92 checks passed | Multi-container jobs on Debian 12 (29), Ubuntu 26.04 (29) and Rocky Linux 9 (34). |
| [Main](../bench/results/format7/vm-main-r12.json) and [optional](../bench/results/format7/vm-optional-r12.json) VM suites | 17 main and 5 optional suites passed | The guests exercise kernel and systemd behaviour, including cgroups, SSH adoption, reboot recovery and rootless OCI. Some device tests use simulated drivers. |
| [Physical GPU](../bench/results/format7/physical-gpu-rtx6000.json) | 4 checks passed on one RTX PRO 6000 Blackwell | Shard memory enforcement, idle reclamation, cooperative lending and NVML energy accounting. Exclusive whole-card accounting records zero when other processes share the GPU, while revision 13 adds conservation-bounded, stranger-discounted proportional shard accounting (`Tenants::shared_deltas`). |

The [run record](../bench/results/format7/unconditional-gate.json) includes the
Lean audit and TLA+ summaries alongside the test results. For a new checkout,
[run the relevant checks](#running-the-checks) to establish its own results.

## Accounting regressions after v0.2.1

The results above describe the recorded run. Version 0.2.2 includes the
following corrections. The regression tests exercise the intended result
and the earlier rule that gave the wrong answer.

| Case | Failure and correction | How to check it |
|---|---|---|
| Guest job, seed `70047331` | A yield acknowledgement arrived before another node's timeout and the script's exit code 2. The old controller recorded `FAILED`. Acknowledging a controller order no longer masks a natural timeout. | Try all six orders. The final state must be `TIMEOUT` on attempt zero, with one history record. |
| Interactive client | A node can report a lost client on its own, or acknowledge an order from the controller. Treating both as acknowledgements can turn a cancellation into a timeout. | Deliver client loss and a peer timeout in either order, with and without a prior controller order. An unsolicited client loss that arrives first stays `CANCELLED`. |
| Placement, seed `75003619` | The simulator overlooked a two-node preference. One two-thread core on each node can cost four CPUs against a group cap of three. The ordinary placement needed only two CPUs but was unavailable. | Calculate a separate bound for each feasible alternative. Compare the larger total with the group cap and the per-node charge with the node cap. The scheduler still checks each actual allocation. |
| Array accounting | The first poll can share the submission millisecond. A query ending at that instant excludes the new task. | Move only the selection endpoint forward one second. Verify a missing row, a row with zero credit and a task that has earned a full second separately. |

Run `just prove` to build and audit Lean and compare the executable model with
Rust. Run `just model` for the full TLA+ suite. To replay the two fault histories
from a release build of the current source, run the following commands.

```bash
cargo build --locked --release -p purr-sim
target/release/purr-sim faults --seed 70047331 --trace
target/release/purr-sim faults --seed 75003619 --trace
```

The four small TLA+ models explore the stated event orders and resource bounds.
The Lean proofs cover the arithmetic and report rules under their stated
assumptions. The Rust comparisons connect those models to the implementation.
None of these checks establishes that every possible cluster history is safe.

## What the development checks establish

The [scheduling model](../proof/README.md#what-the-model-covers) proves that
allocations respect capacity and that backfill preserves the first eligible
job's promised start under [specific assumptions](../proof/README.md#no-starvation).
The [Rust comparison](../crates/core/tests/lean_conformance.rs) checks the
decisions of both implementations on generated histories. Separate models
cover [guest eviction](../proof/PurrProofs/Hospitality.lean) and
[reservation intervals](../proof/PurrProofs/Reservations.lean). Combining
all these policies in a live cluster is outside the scheduling proof.

The [Lean decision proofs](../proof/README.md#decisions-checked-separately)
cover whole-MiB shard arithmetic, checkpoint freshness across attempts,
minimum victim count for exhaustive placement tables, event cursors, undo
windows, [soak quorum](soak.md), budget floors, uniform partitions and flexible grants. Corresponding
[TLA+ models](../proof/tla/README.md#resource-and-recovery-models) explore
concurrent returns, crash recovery, cancellation, and stale observations.
These results apply to the stated models. Actual process cleanup, hardware
telemetry and end-to-end response time require separate tests.

For example, the [failover model](../proof/tla/DaemonHaCliFailover.tla)
explores replication, promotion and client reads with three peers and one
possible crash. Its acknowledgement rule requires a quorum. The daemon's
default asynchronous path acknowledges a local commit.
The [daemon test](../crates/purr/tests/daemon_cli_ha_e2e.rs) starts two real
controllers. With separate stores it waits for the key and log to match
before killing the primary, then lists the held jobs through the standby.
A crash before that copy finishes can leave the standby behind. See
[the failover sequence](design/format-7.md#what-survives-a-controller-failure).

The [quorum scan model](../proof/tla/QuorumScan.tla) asks a different
question. Can an incomplete scan confirm a write? An earlier implementation
reported success when the directory could not be opened. A regression moves
the directory while the writer still holds the WAL open, tries an empty
replacement and a stale copy, then restores the original. Only the successful
retry can confirm the new bytes. The [Lean proof](../proof/PurrProofs/QuorumScan.lean)
shows which generations a sequence of valid and invalid scans can confirm.
It assumes that the filesystem and replication layer report transfer results
accurately. The Rust tests check those observations in a local fixture.

## Tests that test the tests

A check that never fails proves little. So bugs are planted, one at a time, and a check that does
not notice is improved. The TLA+ suite includes variants with one mistake each, and every one
of them has to break a property ([why each assumption is needed](../proof/tla/README.md)). The
comparison with the Lean model keeps the counterexamples that once were bugs. The simulator was
tried with bugs in the real code.

## The simulator

`purr-sim` runs small clusters in one thread, with a clock of its own. Users submit, cancel, hold and
change jobs; nodes crash, restart, fall silent and come back; messages are delayed and connections
break; the controller is killed and loses what was not on disk; administrators change the
configuration. All of it goes through the real controller, much faster than it would happen.

At every step the simulator compares the state with books of its own: who holds what, who was
promised what, what every node really runs. Whatever breaks is reported with a seed that repeats
it.

```bash
just simulate             # 200,000 random histories, and 10,000 hostile ones
```

The [CI workflow](../.github/workflows/ci.yml) runs 50,000 fault seeds and
3,000 fuzz seeds across four parallel jobs per run. The
[nightly workflow](../.github/workflows/nightly-assurance.yml) divides
1,000,000 fault seeds and 50,000 fuzz seeds across eight jobs by default.
Each range has a reproducible start and count. CI also runs the quick
TLA+ suite. The [Models workflow](../.github/workflows/models.yml)
runs the full suite weekly and on request.

### When a job is charged

An owner that is waiting for a guest to leave has already been granted its resources.
It counts against its group's limits even before the launch. The [simulator](../crates/sim/src/world/check/limits/grants.rs)
reconstructs the order of new grants, tests each against the applicable account and
QOS limits, then matches the eventual start to its checked grant. On a controller
restart the pending reservation disappears and a new grant must be checked.

This distinction matters when a later job uses an overriding QOS. Seeds
`13752` and `202650013` reproduce the old checker's error. It assessed the first
job again at launch and counted the second job against a limit that applied to
the earlier decision. The regression cases check both orders and refuse an
unobserved grant, a different attempt or allocation and a missing time cut.

## Running the checks

```bash
just ci                   # formatting, lints, tests
just prove                # the Lean proofs, their axioms, and the comparison with the Rust code
just model                # the full TLA+ suite, mutants and traces of the Rust core
just simulate             # random histories with failures
just vm                   # tests that need root, in a virtual machine
```

## What this does not mean

The [64-node experiment](../bench/results/format7/cluster-64node-vs-slurm.tsv)
ran 64 node daemons on one host. Physical network partitions, multi-host
InfiniBand performance, real MIG reconfiguration and CXL hotplug need their
own hardware tests. The [feature register](feature-coverage.md) tracks the
remaining work. If you find an unexpected result, please
[report it](https://github.com/BeeGass/purr/issues) with the command,
configuration and, for simulation failures, the seed.
