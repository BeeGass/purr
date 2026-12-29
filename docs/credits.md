# Scheduling credits

```bash
sbatch --quote --json -c4 -t10 --wrap='./train'
sbatch --quote --json --spot -c4 -t10 --wrap='./train'
sbatch --spot --max-credits=2400 -c4 -t10 --wrap='./train'
```

The first two commands ask when the job could run and what it would cost.
They use no job ID or credits. The third submits only if its reservation
fits the ceiling and the user still has enough credits. These credits are
internal scheduling units. No payment, purchase or account transfer occurs.

## Enable pricing

Add one line to `purr.conf` and reconfigure.

```text
Credits=100000 CpuRate=2 GpuRate=24 CheapHoursUTC=1-6 CheapPercent=50
```

Each authenticated user ID has an allowance of 100,000 credits over the
life of this cluster state. The allowance is shared by all of that user's
sessions, accounts, partitions and scopes. Raising it adds headroom for
each user. Lowering it keeps outstanding holds and final debits. Restart,
history expiry and a configuration reload never reset those amounts.
Fair share, QOS, capacity and scope limits still apply independently.

`CpuRate` and `GpuRate` are positive integer credits per requested hardware
thread and whole GPU per second. The cheaper period starts at 01:00 UTC and
ends just before 06:00 UTC. `22-6` spans midnight. Hours start at 0 through
23 and end at 0 through 24. Equal endpoints and `0-24` are invalid. Set
`CheapPercent` from 1 through 99. `scontrol show config` shows the terms.

The site chooses whether to price allocations. Without a `Credits` line,
ordinary jobs and estimates have no credit fields. A request for spot service
or a credit ceiling at such a site is refused.

## Choosing a price

The rate is fixed when the submission is accepted, using the later of the
controller's clock and `--begin`. `--spot` consents to moving that earliest
start to the next cheap window when necessary. A spot job can still start
later and keeps its discount. The option does not grant priority or change
the site's preemption rules. Moving the start earlier than the agreed time or
extending the time limit beyond the reservation is refused.

Pricing uses the request quantities of the [scope estimator](design/agent-mode.md),
including proportional GPU shares in millionths. Physical CPU rounding by the
allocator does not add a surcharge. The rate is the sum of CPU and GPU charges
times the applicable percentage, rounded up to an integer once. A priced job
needs a finite time limit. The reservation per attempt is the rate times the
limit in seconds rounded up. The example above costs 8 credits per second at
the normal rate or 4 at the cheap rate. Ten minutes at the cheap rate reserves
2,400 credits. A 15.5-second allocation spends 64 and returns 2,336.

`sbatch`, `srun` on a new allocation, `salloc`, `purr run`, `purr batch` and
`purr agent run` accept `--spot` and `--max-credits=N`. Use `--quote --json`
on `sbatch` or `--test-only` on `purr agent run`. In addition to `start`,
`wait_s` and `cost`, the JSON has a `credits` object.

| Field | Meaning |
|---|---|
| `rate_per_second`, `percent` | Rate per task and percentage of the ordinary tariff |
| `eligible` | Earliest permitted start as Unix seconds |
| `per_task`, `tasks`, `reservation` | Maximum debit per task, number of tasks and total required now |
| `available` | Uncommitted credits before submission, omitted for a scope token |

Queue times are estimates. A quote reserves nothing. A competing submission
or a new price window can change what is affordable. The controller recomputes
the terms at submission and checks the entire array in one operation. An
insufficient balance or ceiling returns `INSUFFICIENT_CREDITS`. Repeating an
accepted idempotency key does not charge for another submission.

## Settlement and retries

A pending cancellation releases the full amount. A running job keeps the
reservation through cleanup until the last node reports. The debit is the
agreed rate times active allocation seconds rounded up, capped by the hold.
Suspension time is excluded. The rest returns to the user. Look at
`scontrol show job ID` or `sacct -X --json -j ID` for the rate, original
reservation and, after completion, `spent` and `refund` for the attempt.

`--max-credits` limits each reservation, including all tasks when first
submitting an array. Retries can spend additional credits. Each retry and
undo must fund another attempt at the locked price. The controller checks
again after the last report of a stopping job. A change between priced and
unpriced operation requires a fresh submission for another attempt.
`purr rerun` uses current prices even for a saved job.

## Verification

The [controller tests](../crates/core/src/machine/tests/credits.rs) replay
accepted events. The [daemon tests](../crates/purr/tests/credits.rs) race
four clients for one reservation, restart the controller and compare a
refund in history with the next quote. [Lean](../proof/PurrProofs/Credits.lean)
covers natural-number admission and settlement. [TLA+](../proof/tla/Credits.tla)
checks the bounded two-client protocol. Both models abstract away job placement
and operating-system timing.
