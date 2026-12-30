# Saving work before preemption

A job can be asked to return its allocation for a higher-priority job. The
controller can also ask a stalled job to save or reclaim GPUs that have been
idle too long. Each feature is opt-in. The spare queue and GPU lending have
their own [resource rules](design/spare-capacity.md).

When GPU memory runs short, the node notifies the controller and signals
the cooperative guest locally without waiting for a reply. The controller
opens the same save window for the current attempt on all its nodes.
If the local signal arrives first, `purr checkpoint` retries a job-state
refusal up to six times with 630 ms of total backoff. Each request is for
the original attempt. This does not extend the grace period. Failure to
confirm a checkpoint still leaves the job held. During a freeze,
`purr status` shows `guest_frozen`, the number of reporting nodes and
the duration of completed pauses in milliseconds.

## Checkpoint defragmentation

An administrator can enable `Partition=main Compact=yes` in `purr.conf`.
The partition must be an ordinary owner partition. A batch user can run
`sbatch --movable -c2 train.sh` to consent to a checkpoint move.
This includes the save-and-yield contract below. The script must use
storage readable from its new node. Its own checkpoint format remains
the application's responsibility.

For example, two four-CPU nodes each have two occupied CPUs. A waiting
four-CPU job needs the first node. If the two-CPU job on that node is
movable, first test the wide job and the move to the other node on a
copy of the resource ledger. If either placement fails, leave both jobs
alone. If both succeed, request the save. A confirmed save alone cannot
start the wide job. The source must finish cleanup first. An unconfirmed
yield places the source on hold and retains the previous checkpoint.

Only the blocked head of the ordinary queue can trigger a move. Eligible
movers are unreserved single-node jobs in that partition with no higher
priority, past the exemption time. The search minimizes the number moved
for at most seven candidates. For eight through 256, it requires a set
from which it cannot remove any one job. A larger pool is skipped.
Preference among candidates favors lower priority, less progress toward
the next save, and less elapsed active time. This bounds search work and
can miss opportunities. Other configured preemption policies still apply.

The destination is a forecast. Its availability is checked again by the
normal scheduler. The next attempt avoids the old node until one minute
past the forecast handoff. After that it may use any compatible node.
The `moving` event and job's `relocation` fields record the decision.
Compare the actual allocation with the forecast when measuring benefit.
The [Lean model](../proof/PurrProofs/Relocation.lean) proves the scalar
two-node capacity calculation and cutoff. [TLA+](../proof/tla/Relocation.tla)
checks lost acknowledgements, competing destination use and restart.

## Writing a restartable job

Submit a requeueable **batch script** with `--save-and-yield`. The script must
save to a location that will still be accessible on a different node. Keep it
outside private temporary directories and disposable working directories.
This example assumes the application provides `solver`, whose save command
returns a checkpoint ID only after the snapshot is durable.

```sh
#!/bin/sh
#SBATCH --requeue
#SBATCH --save-and-yield
#SBATCH --stall-after=00:10:00

save() {
    checkpoint=$(solver save) || exit 1
    purr checkpoint "$checkpoint" || exit 1
    exit 0
}
trap save TERM
if [ -n "${PURR_RESUME_FROM:-}" ]; then
    solver restore "$PURR_RESUME_FROM" || exit 1
fi
step=0
while solver advance; do
    step=$((step + 1))
    purr progress "$step" || exit 1
done
```

A job owner or operator can request a save with `purr yield JOBID`. The default
signal is SIGTERM. If the job asks for a different warning signal, install a
handler for that signal. A shell can defer a trap while waiting on a foreground
command. For long iterations, use a process that handles the signal directly.
Allow time for the save, acknowledgement, and clean exit before the supervisor
kills remaining processes.

The controller identifies reports by job and attempt. The commands in the
script read `SLURM_JOB_ID` and `SLURM_RESTART_COUNT`. A checkpoint ID is
nonblank, at most 1,024 UTF-8 bytes and contains no control characters. It
is visible to readers of the job record. Keep credentials out of it. Repeating
the same acknowledgement during the save is harmless. A different ID, a stale
attempt or a report outside that interval is refused. The controller checks
ownership and scope. It trusts the application to have saved the right bytes.

| What happened | Result |
|---|---|
| Save acknowledged and all nodes report the yield | The next eligible attempt receives `PURR_RESUME_FROM`. |
| The job did not confirm a fresh save | A repeatable batch job is held. Inspect the saved state before using `scontrol release JOBID`. A previous checkpoint may be the last one available. |
| An idle GPU triggered the yield | Even a successful save leaves the job held, so it cannot immediately retake the idle card. |
| The job was cancelled while saving | It stays cancelled, including if the controller already has a checkpoint. |
| The script finished before the yield reached it | Its natural completion result stands. |
| A node was lost while saving | A missing acknowledgement cannot enable a restart. Confirmed retries remain subject to the node-failure limit. |

The controller charges the attempt before checking the cost of another one.
A retry must fit the remaining scope budgets and retain an eligible association.
An administrator hold stays in place even if a missing checkpoint would otherwise
create a user hold. The supervisor keeps the original grace interval on a repeated
launch, including when that interval was zero.

`purr status JOBID` includes `progress.steps`, `progress.at_ms` and, when time
has advanced, `progress.milli_steps_per_second`. Counts start afresh per
attempt. A decrease is refused. With periodic application saves, send
`purr progress 40 --checkpoint-every 50` to declare that the next boundary
is ten iterations away. The positive interval is retained for that attempt
and cannot change once declared. The status and event feed expose
`steps_to_checkpoint`. Only `purr checkpoint ID` can confirm a requested save.
Sending the same value twice leaves the
deadline unchanged. The controller excludes explicit suspension and the union
of reported GPU freezes across a cooperative guest's nodes. `--stall-after`
requires a finite interval of at least one
second and `--save-and-yield`. It starts at launch, even before the first
report. Pick an interval longer than setup, compilation, or a legitimate pause
for I/O. Slow kernels and unreported local process pauses can count toward a stall.

The job record also exposes `checkpoint`, `stalled_attempt`,
`gpu_reclaimed_attempt` and `preemption` when applicable. The last field names
the victim attempt, the waiting job and its attempt, and the chosen mode.

## Site policy

By default ordinary jobs cannot displace one another. For partition-based
preemption, a configuration with two partitions on the same nodes can use

```ini
PreemptType=preempt/partition_prio
PreemptMode=REQUEUE
PreemptExemptTime=00:05:00
PartitionName=normal Nodes=n[1-4] Default=YES PriorityTier=1 GraceTime=45
PartitionName=urgent Nodes=n[1-4] PriorityTier=2 PreemptMode=OFF
```

Restrict access to the higher tier through the site's account or group policy.
Only a strictly higher tier can displace a lower tier. `GraceTime` here is in
seconds and applies to the victim. The per-partition grace in `purr.conf`
remains separate for spare jobs.

For QOS policy, enable `AccountingStorageEnforce=qos` and
`PreemptType=preempt/qos`. Provide an authorized QOS for each user, set the
incoming QOS's `Preempt` list, and configure priorities so the incoming job
outranks the victim. The controller checks the victim's QOS for its action,
exemption and grace. `WITHIN` allows a strictly higher priority in the same
QOS. The cluster mode supplies the default action. CPU-only `SUSPEND` and `GANG`
modes are supported with `SchedulerTimeSlice > 0` (jobs holding GPUs, MPS,
device leases, or backing locks remain protected from suspension).

`CANCEL` ends the displaced job as `PREEMPTED` without automatic restart.
`REQUEUE` can restart a repeatable batch job. Interactive and non-repeatable
jobs cannot restart this way. The grace interval travels with the allocation.
For cooperative ordinary jobs with no configured grace, the controller uses
the sharing grace or `KillWait`. Changing policy while nodes are releasing a
victim does not change an already recorded decision.

## What the scheduler optimizes

After normal placement and backfill, the first ordinary queue entry must be
waiting for resources or licences. The controller excludes guests, suspended
jobs, protected tiers, currently exempt jobs and jobs with a named reservation.
It waits for outstanding releases before beginning another displacement on
the same resources. It trials releases on a copy of the actual scheduler.
The incoming job must be able to start in the chosen partition, including
its topology, resource, licence and accounting requirements. The live ledger
continues to charge every node until it reports completion or is declared lost.

For **one to seven** eligible victims the scheduler tries smaller sets first
and stops at a feasible minimum-cardinality set. Ties use increasing bit masks
over the order of tier, priority, fraction of the current checkpoint interval
completed, reported steps, elapsed time and job ID. An undeclared interval
has fraction zero. Nearer checkpoints get more protection within a tier and
priority, independently of the number of previous intervals.
For **eight to 256** victims it tries the entire set, removes dispensable jobs,
then rechecks that removing any one survivor would prevent the start. If
that check fails, or more than 256 jobs are eligible, it leaves them running.
Ordinary scheduling continues. The trial establishes feasibility at decision
time. Later cancellation, changes to availability or a new higher-priority
job can change who starts next.

The [Lean model](../proof/PurrProofs/Preemption.lean) proves the minimum
over an exhaustive feasibility table. The [TLA+ model](../proof/tla/Preempt.tla)
explores eligibility, disruption, restarts and delayed returns on one bounded
node. Neither establishes a fleet-wide optimum for throughput or useful work.
An iteration count is self-reported and different applications may use
different units. See [feature coverage](feature-coverage.md) for open work.
