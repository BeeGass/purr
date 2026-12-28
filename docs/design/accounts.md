# Accounts, limits and fair share

- [What is kept](#what-is-kept): the tree, QOS and usage
- [What a job gets](#what-a-job-gets)
- [Limits](#limits) and the pass of the scheduler
- [Usage and fair share](#usage-and-fair-share)
- [Priority](#priority)
- [Limits on earning age](#limits-on-earning-age)
- [When nothing changes](#when-nothing-changes)

Slurm keeps accounts in slurmdbd and a SQL database, and slurmctld holds a copy of it. In purr
the accounts are part of the state of the controller: changes are events in the same log, there
is no second daemon and no database, and a change is in effect when `sacctmgr` returns. Every
cluster keeps its own; `sacctmgr dump` and `load` carry them from one to another, and from a
site's slurmdbd.

## What is kept

- **Accounts** and **users** by name, with the default account and admin level of a user and the
  coordinators of an account.
- **Associations**: the tree. An account association (account) hangs below that of its parent; a
  user association (account, user, and optionally a partition) below that of its account. The
  root account is association 1. Each holds shares (a number or `parent`), limits, a default QOS
  and the QOS that may be used (inherited, replaced, or added to and taken from, as in Slurm).
- **QOS** with priority, flags, limits, `UsageFactor`, and [preemption policy](../preemption.md) with `Preempt`,
  `PreemptMode`, `PreemptExemptTime` and `GraceTime`. `Accounts::may_preempt(a, b)` answers
  whether a job of QOS `a` may displace one of QOS `b`.
- **Usage** of every association and QOS: billing seconds, seconds of each kind of resource and
  wall time, each as an integer with the time it is true for.

The database always has the root account, its user `root` and the QOS `normal`. As long as
nothing else is in it and `AccountingStorageEnforce` is not set, accounting is off and purr
behaves as without it.

A change is an event that carries the new record (or says which is gone), not the request, so a
replay does not judge anything again. The checks and messages of `sacctmgr` are made by the
state machine before it writes the event.

## What a job gets

At submission the job's account (given, or the user's default), association (for each partition:
the one of the partition if there is one) and QOS (given; else the association's default; else
the only one allowed; else `normal`) are decided and recorded in the job. With
`AccountingStorageEnforce=associations` a job without an association is refused, and with `qos`
a QOS that the association does not allow.

## Limits

The order of precedence is that of Slurm (resource_limits.html): partition QOS, job QOS (the
two swapped with `OverPartQOS`), the user association, the account associations upwards, root. A
limit set in a QOS takes the place of the same limit of the associations; group limits of
associations apply at every level that has one, other limits at the nearest one. A partition's
own limits still hold unless the QOS has `PartitionTimeLimit`, `PartitionMaxNodes` or
`PartitionMinNodes`.

What depends only on the job itself (its size and time against `MaxTRESPerJob`, `MaxWall`,
`MinTRES` and the like, and whether it may use the account, QOS and partition) is checked when
the job is queued; a job that breaks one is accepted and waits with that reason, or is refused
under `DenyOnLimit`.

While it waits, a job that may run in several partitions counts against limits on submitted jobs
in the first one. Changing a reservation can change that partition. From its start the job counts
in the partition it runs in. An owner waiting for guests to leave already counts against resource
limits for its chosen place. A job keeps counting in its associations and QOS when its partition
leaves the configuration.

Removing an association cancels its waiting jobs. A finished job cannot be requeued after its
association is gone. Giving a new association the same name does not restore the old one.

What depends on other jobs is checked in the pass of the scheduler. The core turns each job's
chain into a **profile**: the tallies that its running counts in (associations, QOS, QOS per
user and per account) and the caps that hold for it (tally, what is counted, most). Profiles are
shared by all jobs with the same chain. The scheduler keeps the tallies beside the resources of
the nodes. A job that a cap stops is not planned and holds nobody up: the reason names the cap,
and the next job is looked at. Within a pass tallies only grow, so a job of a profile and shape
that was stopped once is stopped for the rest of it. A cap can only stop being hit when a job ends,
the accounts change, or time passes: group minutes decay, and `GrpTRESRunMins` shrinks as jobs
run on. For the last two the pass works out when the first stopped job would fit and sets one
timer for that; nothing polls.

Without `safe`, a running job whose group has used up its `GrpTRESMins` or `GrpWall` is ended
(state `TIMEOUT`, as in Slurm), at the moment the limit is reached, which is computed and not
looked for. With `safe`, a job only starts if it can finish within what is left.

`GrpSubmitJobs` and `MaxSubmitJobs` are checked at submission and always refuse, as in Slurm.

## Usage and fair share

When an account is moved below another one, what it has used moves with it, from the accounts
above it before to those above it now, as in Slurm.

Usage is a sum of what jobs held for as long as they ran, decayed with
`PriorityDecayHalfLife`. A stored value is true for the time written beside it; its value later
is computed when it is asked for, so it does not depend on how often anybody looks. Running
jobs add what they have held since their start, decayed the same way; when an attempt ends the
core records what it used in an event, with the half-life in force, so that a replay computes
the same numbers. All of it is integer arithmetic (a table of 2^(-1/2^k) in fixed point).

The factors of fair share are those of the fair tree (fair_tree.html), or of the classic formula
with `PriorityFlags=NO_FAIR_TREE`. They are floating point, computed every
`PriorityCalcPeriod` and when the accounts change, and only reach the state through priorities
that events record.

## Priority

With weights for fair share, QOS, associations or resources, priority is Slurm's sum of
weighted factors. It is recorded with the job. Every `PriorityCalcPeriod` it is computed again
for the waiting jobs, the changes go into one event, and the queue of the scheduler is ordered
once.

## Limits on earning age

With `AccountingStorageEnforce=limits` or `safe`, the controller enforces
the [accrual limits](https://slurm.schedmd.com/sacctmgr.html) set on
associations and job QOS. A limit of zero freezes age for every matching
pending job. A job can still start as soon as its resources and ordinary
admission limits permit. A slot contributes to the age factor only, and
`PriorityWeightAge` sets that factor's weight in scheduling.

| Limit | Jobs counted together |
|---|---|
| Association `GrpJobsAccrue` | This association and its descendants |
| Association `MaxJobsAccrue` | Each user association, inheriting the nearest configured maximum |
| QOS `GrpJobsAccrue` | Jobs assigned this QOS |
| QOS `MaxJobsAccruePU` | Each UID in the QOS |
| QOS `MaxJobsAccruePA` | Each account in the QOS |

As for submitted jobs, a waiting job uses the first eligible partition
for resolving its user association. Only the job's own QOS contributes
accrual limits. A partition QOS that is not also the job QOS contributes
none. A QOS group setting overrides the corresponding association group
setting, and a per-user QOS setting replaces the inherited user maximum.
Otherwise every ancestor's group maximum applies. The counters include
all accruing jobs in each group, including jobs whose applicable limit
comes from a different level. For the general hierarchy see
[resource limits](https://slurm.schedmd.com/resource_limits.html).

On a change the controller considers existing holders first. Within each
class, earlier eligibility, submission time and job ID break ties. A job
takes a slot from all its groups together or none. A later user can
therefore gain age when an earlier user's own allowance is exhausted.
Array elements are individual jobs. Holds, unresolved dependencies,
future start times, stopped scopes and partition time or size exclusions
pause the clock. A manually fixed priority does not need a slot.
[`PriorityFlags=ACCRUE_ALWAYS`](https://slurm.schedmd.com/priority_multifactor.html)
overrides both the limits and these exclusions, using submission time.

A pause adds the interval just completed to banked time. Resuming opens
a new interval at the current time. A pending cancellation can be undone
without losing previous credit or counting time outside the queue. A
requeue starts a new attempt with no credit. The priority is refreshed as
clocks change, so the new attempt cannot inherit the old score. Normal
priority updates between transitions follow `PriorityCalcPeriod`.

Account changes and reloads reconcile the pending attempts. Lowering a
limit can pause a clock, preserving the credit earned so far. Removing it
cannot add age retroactively. Changes to the clocks are journaled in
batches, with the attempt number, and recovered with the jobs. Without
an active policy or old intervals to preserve, the normal eligibility
path creates no clocks or extra journal entries. Enabling the policy
adds a pass over pending jobs at transitions, including a sort, with no
per-second journal writes for an unchanged interval.

Use these commands to inspect the decision.

```sh
squeue -r -O JobID,EligibleTime,AccrueTime,AccruedSeconds
scontrol show job 123
scontrol show assoc_mgr flags=Assoc,QOS
sprio -o '%i %A %Y'
sacct -X -j 123 -o JobID,Eligible,AccrueTime,AccruedSeconds
```

`EligibleTime` indicates eligibility. `AccrueTime` is the start of the
current earning interval, or the last such start when a job started
while earning age. It is unknown while the clock is paused.
`AccruedSeconds` includes previous intervals and stops growing at launch.
`sprio` displays the weighted age. In `assoc_mgr` the number in parentheses
is the current count, so `GrpJobsAccrue=3(2)` means two of three.

## When nothing changes

A cluster without accounts and without enforcement fills in nothing, keeps no tallies, and its
jobs carry no profile. The cost at submission is one test.

## How it is checked

The simulator plays a third of its histories with accounts: a random tree, QOS and limits that
change while jobs come and go. It holds them to four promises, computed from the jobs alone: a job
starts within every limit on it, is queued within every limit on submission, waits for a limit only
while it would break it, and what the controller counts for each group is what the jobs come to.
