# Correctness

A scheduler that is wrong now and then is worse than a slow one: it hands out a GPU twice, or
loses a night's work. So the parts of purr that must not be wrong are checked in several ways that
fail differently.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/checks-dark.svg">
  <img src="assets/checks-light.svg" alt="How it is checked, in numbers">
</picture>

| What | How | Covers | Does not cover |
|---|---|---|---|
| **The scheduler** | [Proofs in Lean](../proof/README.md), and a test that the proven model and the Rust code decide the same | Nothing is oversubscribed; whoever starts early does not delay the first in line; shortcuts change nothing | Spare partitions and reservations |
| **The protocol** between controller, nodes and clients | [Models in TLA+](../proof/tla/README.md), with crashes, lost messages, reboots and disks that forget; and traces of the real controller | No job runs twice at once, unless its node was cut off and given up; none is lost; a cancelled one stays cancelled | Clusters larger than a few nodes and jobs |
| **The whole controller** | A [simulator](#the-simulator) that plays random histories of whole clusters through the real code | Everything that people and nodes can do, at every moment | The operating system |
| **Its input** | Hostile requests and files that no command would send | It neither crashes nor stops answering | |
| **The daemons** | Tests with real processes, sockets and disks, and with a `kill -9` at any moment | Launching, output, limits, recovery | |
| **What needs root** | [Virtual machines](../tests/README.md) with a real kernel and systemd: one machine, and five hosts in two clusters that lose their network and their power | Limits, users, devices, installation | More than a handful of nodes; upgrades from one version to the next, which are tried by hand |
| **GPUs** | A [script](../tests/README.md#gpus) for a real card | Guests that stop for owners, memory that is lent and given back | MIG; cards of AMD and Intel |

## What the development checks establish

The [Lean decision proofs](../proof/README.md#decisions-checked-separately)
cover whole-MiB shard arithmetic, checkpoint freshness across attempts,
minimum victim count for exhaustive placement tables, event cursors, undo
windows, [soak quorum](soak.md), budget floors, uniform partitions and flexible grants. Corresponding
[TLA+ models](../proof/tla/README.md#resource-and-recovery-models) explore
concurrent returns, crash recovery, cancellation, and stale observations.
These results apply to the stated models. Actual process cleanup, hardware
telemetry and end-to-end response time require separate tests.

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

Every push runs 50,000 others, and all but the largest TLA+ models; those are checked once a week.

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
just model                # the TLA+ models, their mutants, and traces of the real controller; 15 minutes
just simulate             # random histories with failures
just vm                   # tests that need root, in a virtual machine
```

## What this does not mean

purr is young. It has run on one workstation, in virtual machines and in the simulator, not on a
large cluster. Proofs are about models, models leave things out, and the late reviews of this code
found real mistakes that all of the above had missed. They were fixed and got tests. If you find
another one, [please say so](https://github.com/BeeGass/purr/issues).
