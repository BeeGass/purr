# Correctness

A scheduler that loses a job, or gives the same GPU to two, is worse than none. So purr is checked in
several ways that fail differently: proofs for the rules, models for the protocol, a simulator for the
program, and real kernels, GPUs and MPI libraries for the rest.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/figures/checks-dark.svg">
  <img src="../.assets/figures/checks-light.svg" width="100%" alt="0.2.2 verification included 5,386 Lean theorems, 287 million states in 661 TLA+ checks, 2,595 workspace tests on each Linux architecture, 50,000 fault histories per dev PR and 208 command comparisons with Slurm.">
</picture>

| Question | How it is answered | With 0.2.2 |
|---|---|---|
| Are the scheduling rules sound? | [Proofs in Lean](../proof/README.md), compared with the Rust code on generated histories | 5,386 theorems among 10,607 declarations, from three standard axioms only |
| Do controller and nodes agree, whatever gets lost? | [Models in TLA+](../proof/tla/README.md), and traces of the real state machine | 661 checks, 287 million states. 550 of the checks have to find a violation, [see below](#tests-that-test-the-tests) |
| Does the program survive what happens to it? | [A simulator](#the-simulator) that injects faults | 50,000 fault histories per dev PR, a million nightly |
| Do the parts and the commands work? | Rust tests including private clusters | 2,595 workspace passes on each Linux architecture and 1,662 passes in the selected macOS suites |
| Do the commands do what Slurm's do? | [The same command lines for both](../bench/results/format7/slurm-diff-175.json) | 208 cases: 185 alike, 23 [different on purpose](compatibility.md) |
| Does it hold on a real kernel? | [Virtual machines](../tests/README.md) with root: control groups, device access, ssh, reboots, containers | 22 suites, [17](../bench/results/format7/vm-main-r12.json) and [5](../bench/results/format7/vm-optional-r12.json) |
| Do MPI programs start? | [Open MPI, MPICH and MVAPICH2](../bench/results/format7/mpi-3distro-real.json) on three distributions | 92 checks |
| Are GPU limits kept? | [One real card](../bench/results/format7/physical-gpu-rtx6000.json), an RTX PRO 6000 | Memory limits, lending, idle jobs and energy |

The first four rows are from the [checks](https://github.com/BeeGass/purr/actions/runs/53128876452) and
the [full run of the models](https://github.com/BeeGass/purr/actions/runs/53111643423) for 0.2.2. The
others take hardware or hours, and were recorded with a build of December 2026.

The [Linux x86-64](https://github.com/BeeGass/purr/actions/runs/53128876452/job/164520656808)
and [Linux Arm64](https://github.com/BeeGass/purr/actions/runs/53128876452/job/164520656791)
workspace totals each include 2,313 standard test passes and 95 launch, 10 query
and 177 node tests with custom runners. The separate PMI test is excluded.
[macOS](https://github.com/BeeGass/purr/actions/runs/53128876452/job/164520656780)
ran a different selection with 1,561 standard passes, 91 launch and 10 query passes.
These are recorded 0.2.2 results. A later checkout needs its own verification.

- [What the checks establish](#what-the-development-checks-establish)
- [Tests that test the tests](#tests-that-test-the-tests)
- [The simulator](#the-simulator)
- [Four mistakes, and how they were found](#accounting-regressions-after-v021)
- [Running the checks](#running-the-checks)
- [What this does not mean](#what-this-does-not-mean)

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
3,000 fuzz seeds across four parallel jobs for each `dev` PR and push. An exact
promotion reuses the verified `dev` results. Its subsequent `main` push runs
100,000 fault seeds and 6,000 fuzz seeds across eight jobs. See [the fallback
rules](API_AND_VERIFICATION.md#how-push-ci-works). The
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

## Accounting regressions after v0.2.1

These are corrected in 0.2.2. Each has a test for the right result and one that the earlier rule fails.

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
