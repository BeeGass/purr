# The protocol in TLA+

Models of how the controller, the nodes, the clients and the log behave under
crashes, lost messages, requeues and faults, checked with TLC, and a check that
the real controller (`crates/core`) behaves as the model says.

```
just model                   # or proof/tla/check.sh: everything, some 15 minutes on 8 CPUs
proof/tla/check.sh quick    # without the largest: what every change has to pass on GitHub
proof/tla/check.sh NAME     # one configuration, NAME.cfg
```

Each line of output names a configuration, the verdict it must give and the one
it gave; for a mutant also the verdict of the same bounds without the mutation.
The logs of the last run are put into `logs/`. Needs Java and `tla2tools.jar`
(`TLA2TOOLS`), and cargo for the traces.

| File | What it is |
|---|---|
| `Core.tla` | The controller as a function: inputs to events and effects, `State::apply`, recovery. Operators carry the names of the Rust functions |
| `Purr.tla` | The world around it, the invariants and the liveness properties |
| `Trace.tla` | Follows recorded runs of the real controller |
| `tools/` | `tracegen`, which drives `Core` with random faults, and `trace.sh` |
| `Purr*.cfg` | One per configuration; the first line says what it must give |

## What is modelled

The controller is volatile state plus a log. An input gives a batch of events
and effects; a batch reaches the disk at some later step and only then are its
effects carried out, in order, up to `MaxPend` batches waiting. A crash keeps
what is on disk and any number of the whole batches still waiting.

Each node has one connection to the controller. It delivers in order; a break
loses what the controller had not read, while the node may still read what was
on the way to it until it notices. A node daemon keeps a spool, which survives
the daemon and can be lost (a new epoch); shepherds outlive the daemon and die
with a reboot. Clients submit, cancel, requeue, suspend, vanish and reattach;
operators drain, take down and resume nodes.

A node does not wait for its disk before it starts a run. A crash of the daemon
loses nothing, but a reboot may lose any of the records and exit records written
shortly before, so the controller takes a new boot time for lost records: a run
of that node that the node does not list, running or finished, is lost and never
launched again under the same attempt. That includes a run whose order to launch
had not arrived, which is accepted.

A client's job is of one of three kinds, as in the core. An `salloc` allocation
ends when the command gives it back (`Relinquish`) or when the controller loses
the client, including a client that does not come back after a restart. The
nodes of a running `srun` watch its client themselves and report it gone, and a
restarted controller arms no timer for it. A tied batch job, one of `purr agent run`, ends
with its client too; one that is queued again after it had ended is tied to
nobody.

Processes that end by themselves succeed or fail. When the controller ends a run
because its client has gone, a node reports the client gone only if it had
something left to end; a run that was over keeps the job's own result, and a
lost node, which cannot say, counts as gone. Only a cancellation (or the end of
a scope, the same to the model) replaces the cause of a run that is ending
already, because a node acts on the first order to end a run and its report
answers that one. A client that goes while its run is ending for something else
is remembered in memory only: once the run is over, a job that would be queued
again is cancelled instead. A restart forgets it, and the grace for clients
after the restart ends the job.

A guest may be told to leave at any time, or be sent away by a node. Only the
node that speaks for the job (the script's, or any node of a client's job) says
that it left, and only if something was left to end. The first report of a node
that sent a guest away makes the controller tell the others to leave the same
way, so that the script's node says whether the script was over first.

Left out of the controller: the scheduler's choice (any waiting job may start
wherever it fits, any guest may be told to leave), priorities, dependencies,
holds, arrays, partitions, reconfiguration, time, memory and GPU limits and
their changes (a run that hits one ends like any other), the ending of jobs with
idle GPUs, reservations, grace times and warning signals, exit codes beyond
success and failure, unkillable processes, signals, purging, `PrologSlurmctld`
holding back launches, steps and the client's own connection to the node, and
everything between hosts but the loss of messages.

## What the other parts must do

The model assumes the following of `ctld`, `store` and `node`. Each is also a
mutation that TLC must reject, so the list is not folklore.

| Assumption | Without it (mutant) |
|---|---|
| Effects leave only when their events are durable | a node runs a job the log does not hold; an acknowledged job or end is lost (`early_release_*`) |
| ... and in batch order, also batches without events | an end is acknowledged before it is durable (`confirm_jumps_queue`) |
| A batch is appended whole or not at all | a job holds nothing, is not over and never will be (`torn_batches`) |
| History is derived from the log again on recovery, keyed by (job, attempt) | a crash between sync and effect loses the record (`history_from_effects`) |
| The daemon never reads an old connection after saying hello on a new one | a launch order is carried out twice (`keep_old_connection`) |
| A hello lists as running every recorded run without an exit record | a cancelled run is started after its cores were given away (`hello_omits_unstarted`) |
| A restarted daemon reports a record without a process as lost | a run is started twice, never ends, or is recorded as completed (`restart_*`) |
| A node reports a new boot time after a reboot, and the controller heeds it | a run whose record went with the reboot is launched again (`ignore_reboot`) |
| A daemon with an empty spool kills leftover job cgroups before its hello | two attempts at once (`spool_loss_keeps_processes`) |
| A run is forgotten only on `Confirm` | a result is lost (`forgets_on_send`) |
| A node ends a run of `srun` and reports it when `srun` goes or does not come | after a controller restart an abandoned run is never ended (`no_client_watch`) |
| A node told to end a run for a gone client says so only if something was left to end | a job whose processes ran to their end is recorded as cancelled (`node_blames_when_over`) |

Also assumed, without a mutant: `ctld` sends to the connection of the last
released `Accept`, reports `NodeLost` for every node connection that ends (also
one whose `Accept` it has not carried out) after the messages read from it, and
hands a node's hellos to the core in the order the node sent them; a node told
to make room says that the guest left only where it speaks for the job and only
if something was left to end.

As read in the code when this was written: `store` writes each commit group as
one checksummed frame and cuts off a torn one, and writes history records in the
same frame as their events; `ctld` releases batches in order once durable,
answers queries only from durable state, reports `NodeLost` as above and sends a
launch it held for a prolog only if the run still wants it; `node` records
before it starts, ignores a second launch, lists unreported records as running,
reports a dead shepherd as lost, forgets only on `Confirm`, and if it finds its
spool empty ends what an earlier daemon with this spool left running in a scope.
One point is not met: a daemon that systemd does not run has no scope for its
jobs, and one whose `SlurmdSpoolDir` was changed does not know of the old one. If
the spool is lost in the first case, or in the second while jobs run, they are
requeued while they still run.

## What is checked

Safety, in every passing configuration unless said otherwise:

| Invariant | Meaning |
|---|---|
| `NoFatal` | no event the controller emits contradicts its state |
| `RunsOnlyIfLogged` | a node acts on a run only if the durable log holds its start |
| `AckedSubmitDurable` | a job id a client was told is durable |
| `AckedEndStable` | an acknowledged end (reply or accounting record) is durable and changes only by a requeue someone asked for |
| `OneAttempt` | at most one attempt of a job executes at a time |
| `NeverOverbooked` / `NotOversubscribed` | the controller never books a node twice, and a new run starts on a node only when the old one is gone from it |
| `LaunchedOnce` | no order to launch is carried out twice |
| `OneRecord` | every attempt that ended has exactly one history record |
| `NoReportLost` | a node forgets a run only when its end there is durable |
| `NoZombie` | a job that is neither waiting nor over holds something |
| `NoRestartAfterCancel` | a job whose cancellation was accepted is not run again |
| `NoRestartAfterClientGone` | a tied job whose client went during a run is not queued again (a restart may forget that it went, and the grace then ends the job) |
| `ScriptNotRerun` | a batch script that finished by itself is not run again: not for what happened to a node afterwards, and not because another node sent the job away first |
| `CompletedIsReal` | a job is recorded as `COMPLETED` only if what speaks for it ran to a successful end: the script, every task of an `srun`, the allocation of an `salloc` unless its command gave it back |
| `NotBlamedWhenOver` | a job whose processes all ended by themselves, on nodes that could still say so, is never recorded as cancelled because of its client, unless a node failed the run and nobody waits for another attempt |
| `BlameFounded` | a job is recorded as cancelled because of its client only if a node ended it for that reason or to make room, was lost or never had it, or it was to be queued again and its client had gone |
| `UnrunHasNoResult` | a run that was ended for its client keeps a result only if it ran on all of its nodes |
| `OwnResultKept` | a result that is kept is the job's own, `COMPLETED` or `FAILED` |

Liveness, under weak fairness on every step that is not a fault, a request or a
new submission, with finitely many of those:

| Property | Meaning |
|---|---|
| `EveryJobEnds` | every job a client was told about ends or is cancelled |
| `CancelledEnds`, `CancelledGone` | a cancelled job ends, and its run disappears from its nodes |
| `ClientGoneEnds` | an interactive or tied job whose client is gone ends |
| `Agreement` | in the end the nodes run what the controller thinks they run, stopped or not |

Each invariant and property is violated by at least one mutant.

## Bounds

At most two jobs and two nodes, one run per node unless said, attempts bounded by
the fault budgets. Every configuration is separate, so each names the faults it
combines. No symmetry is used. `check.sh` runs eight at a time on eight threads;
the largest configurations take about twelve minutes there and everything about
fifteen. GitHub checks everything once a week, and on every change what is not
marked as slow.

| Configuration | Jobs / nodes | Faults and requests | Distinct states |
|---|---|---|---|
| `Purr` | 2 / 2 | controller crash, broken connection, 2 batches in flight | 7,763,312 |
| `Purr_node` | 2 / 2 | daemon crash, reboot, spool loss | 5,292,883 |
| `Purr_requests` | 2 / 1 | cancel, requeue, operator, broken connection, failed launch | 8,449,208 |
| `Purr_client` | 2 / 1, one `salloc` | client vanishes or gives the allocation back, one failing run, controller crash, broken connection | 494,510 |
| `Purr_srun` | 1 / 2, an `srun` on both | `srun` goes, one failing run, controller crash, cancel | 2,632,305 |
| `Purr_wide` | 1 / 2, a batch job on both | controller crash, reboot | 2,335,084 |
| `Purr_wide_two` | 2 / 2, one job on both | reboot | 129,502 |
| `Purr_reboot` | 1 / 1, a batch job, `ReturnToService=2` | 2 reboots, one failing run, controller crash, broken connection | 1,132,617 |
| `Purr_reboot_client` | 1 / 1, an `srun`, the same | 2 reboots, one failing run, `srun` goes, controller crash | 219,657 |
| `Purr_suspend` | 1 / 1 | 2 suspend or resume, crash, broken connection | 11,432 |
| `Purr_guest` | 1 / 2, a guest on both | 2 evictions, failed launch, cancel | 1,732,754 |
| `Purr_guest_reboot` | 1 / 2, a guest on both | eviction, reboot, cancel | 1,415,449 |
| `Purr_tied` | 1 / 2, a tied job on both | client vanishes, controller crash | 517,670 |
| `Purr_tied_requeue` | 1 / 2, a tied guest on both | client vanishes, user requeue, eviction, failed launch | 5,159,697 |
| `Purr_cutoff` | 2 / 2, live nodes may be declared down | broken connection, daemon crash (all but `OneAttempt`) | 1,504,358 |
| `Purr_cutoff_single` | 2 / 1, same | broken connection, daemon crash (with `OneAttempt`) | 26,815 |
| `Purr_live` | 2 / 1 | crash, broken connection, cancel | 139,626 |
| `Purr_live_node` | 1 / 2 | daemon crash, reboot, spool loss | 351,581 |
| `Purr_live_client` | 2 / 1 with 2 slots, one `salloc` that never ends by itself | client vanishes, crash, broken connection | 370,517 |
| `Purr_live_srun` | the same with an `srun` | the same | 245,721 |
| `Purr_live_tied` | the same with a tied batch job | the same | 388,944 |
| `Purr_live_suspend` | 1 / 1, job never ends by itself | suspend, resume, cancel, crash, broken connection | 19,121 |
| `Purr_live_guest` | 1 / 1, a guest | 3 evictions, crash, cancel | 54,667 |

The exhaustive bounds are small. `Purr_random` adds 40,000 random walks of
the whole model with five jobs (an `salloc`, an `srun` on two nodes, a batch job
on two nodes, one `--no-requeue`, a tied one; two of them guests), two nodes and
every fault at once (about 5 million states).

`OneAttempt` does not hold when a node that is only cut off is declared down and
its job is started elsewhere (`mutant_false_down`): the design says so. On one
node it does hold (`Purr_cutoff_single`), because the node gets no new work
until the runs the controller gave up are gone.

## Traces of the real controller

`tools/tracegen` runs `Core` in an environment that follows the rules of the
model's nodes, network, clients and faults, including crashes of the controller,
and writes every step. `Trace.tla` requires each step to be a step of the model
that produces exactly the events and effects the core produced, with the same
scheduling decisions, and checks the invariants along the way. Each run has a
batch job, an `salloc`, a batch job on both nodes, an `srun` on both, an `srun`
on one and a tied batch job on both. A reboot in a trace loses random records and
exit records; nodes send jobs away by themselves. 300 traces of up to 150 steps
each are checked under `ReturnToService` 0, 1 and 2 (the last with a
`--no-requeue` job). Half of them never declare a live node down and must also
satisfy `OneAttempt`.

To show that the check has teeth, the same is done with copies of the core that
have one fault each, and every one must be rejected: no `Confirm`, a lost spool
or a reboot not noticed, strays ignored, four of the fixes below taken out, and
the rules for gone clients undone in four places (a job cancelled although it was
over, a client's going forgotten during an ending run, an exit code dropped, a
run that never arrived recorded as `COMPLETED`). All of it is built from one copy
of the core, taken when the check starts.

The daemons in the traces are the driver's, not `node`: what the check tests is
the controller. The driver's cluster has no spare partition, so the controller
never tells a guest to leave on its own; only nodes send jobs away. The driver's
environment is also written separately from the model's, so a disagreement can be
the driver's: one rejection was (the core keeps the timer of a lost link that has
since come back, which decides the order in which two silent nodes are failed).

## Faults found in the core

Fixed. Each has a test in `crates/core/src/machine/tests` that failed before
the fix and a mutant here that shows it.

1. **A cancel could be dropped.** `scancel` of a job being requeued, or being
   ended because its node was set down, answered success and did nothing; the
   job ran again. Found by reading the code and confirmed by TLC.
   (`cancel_lost`; `Request::Cancel` in `requests.rs`, `State::apply` accepts a
   cancellation over another cause.) The simulator later found the same for a
   run that a node had sent away or failed to launch (`cancel_lost_yielded`,
   `cancel_lost_badnode`).
2. **A lost suspend, resume or time limit was never sent again.** A connection
   that broke at the wrong moment left a resumed job stopped for ever, or a
   suspended one running. (`orders_not_resent`; `reconcile` now says again how
   each run should be.)
3. **A late report could queue a job again.** A two-node job whose script had
   finished successfully ran again if the other node was lost while being
   cleaned up; and a `--no-requeue` job ran again after its accepted cancel
   when a launch failure arrived after the node had been set down. The second
   was found by the trace check. (`completed_requeued`,
   `late_failure_restarts_cancelled`; `State::node_done` no longer lets `Lost`
   or `BadNode` reports change why a run that is already ending ends.)
4. **A job that never ran could be recorded as `COMPLETED`.** An `srun` (or
   `salloc`) whose launch order was lost with the connection, and whose client
   then went, was concluded by `reconcile` with a report `Ended`: exit code 0,
   `COMPLETED`, and `afterok` dependencies satisfied; `ctld` did the same for a
   launch it still held for `PrologSlurmctld`. (`unrun_completes`; both now use
   `Report::never_ran`, which says `ClientGone`.)
5. **A finished script ran again when another node sent the job away first.**
   If the report of a node that sent a guest away by itself came before the
   report that the script had ended, the run was ended as done, the script did
   not count as over and the job was queued again (a tied job whose client had
   gone was recorded as `CANCELLED` instead). The other nodes are now told to
   leave too, and the script's node says whether it was over. Found by the trace
   check. (`sent_away_ends_done`; `node_done` in `runs.rs`.)
6. **A cancel could be lost to a failed launch.** A `--no-requeue` guest
   cancelled while it was on its way out was not marked cancelled, because it
   would not have been queued again; a launch failure reported afterwards queues
   a job whatever it asked for, and it ran again. Found by the random walks.
   (`cancel_misses_launch`; `requeues` in `runs.rs`.)
7. **A tied job's successful script could be recorded as `CANCELLED`.** With the
   client gone and two nodes, the result depended on which node reported first.
   (`sibling_blames_script`; `State::node_done`.)

A returning node given new work before the runs the controller had given up were
gone from it was fixed in the core (`Link::strays`) while this model was being
written; `no_hold` shows why it is needed. Two more in the eviction of guests,
found by reading and confirmed with scratch tests, were fixed in the core
meanwhile: an evicted guest was recorded as `COMPLETED` if its node never got it,
or was lost before reporting (`unrun_guest_completes`, `yield_lost_too_late`).
The held launches that `ctld` sent after their runs were over are dropped now, a
job that is suspended while its launch is held stands still when it starts, and a
node whose spool was cleared ends what it still runs before it registers.

## Not checked

The scheduler's choices (that is the Lean model's part), anything listed as left
out above, more than two jobs and nodes exhaustively, liveness under unbounded
faults, byzantine peers, damaged disks, clocks, and the wire format.
