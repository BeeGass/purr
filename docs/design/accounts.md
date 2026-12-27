# Accounts, limits and fair share

- [What is kept](#what-is-kept): the tree, QOS and usage
- [What a job gets](#what-a-job-gets)
- [Limits](#limits) and the pass of the scheduler
- [Usage and fair share](#usage-and-fair-share)
- [Priority](#priority)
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
- **QOS** with priority, flags, limits, `UsageFactor`, and what preemption will need: `Preempt`,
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

## When nothing changes

A cluster without accounts and without enforcement fills in nothing, keeps no tallies, and its
jobs carry no profile. The cost at submission is one test.

## How it is checked

The simulator plays a third of its histories with accounts: a random tree, QOS and limits that
change while jobs come and go. It holds them to four promises, computed from the jobs alone: a job
starts within every limit on it, is queued within every limit on submission, waits for a limit only
while it would break it, and what the controller counts for each group is what the jobs come to.
