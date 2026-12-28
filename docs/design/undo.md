# Taking a cancellation back

The fastest way to lose a day of work is `scancel` with the wrong id. `purr undo` takes a
cancellation back. This page is about the rules that follow from that.

## What comes back

| The job was | and it comes back |
|---|---|
| waiting | waiting, with its id, priority, submit and eligible time, held if it was held |
| running, and is over | queued as its next attempt, as after `scontrol requeue` |
| running, and still ending | running, and to be queued again once it is gone |
| cancelled because a job it waited for was (`--kill-on-invalid-dep`) | with the one it waited for |

Only batch jobs come back: what ran under `srun` or `salloc` went with the command. A job that
ran comes back only if it may be started again (`--no-requeue` and `JobRequeue=0` say it may
not). A tied job comes back untied, as when it is queued again after it had ended: whoever
waited for it has had an answer. One whose client left while it was still ending stays
cancelled.

A user takes back their own cancellations. What somebody else cancelled is for an operator, so
that an administrator who stops a job is not overruled by its owner.

## When not

A cancellation that was not somebody's decision is not taken back: a job ended with its client,
or with its scope. Nor is one that no longer fits what happened since:

- another job was submitted with its key, and has it now,
- its scope is over, or has reached a limit that bringing it back would pass,
- a job that it waits for did not succeed, and is not brought back with it.

## How long

By default the controller allows undo while it retains the job. It keeps cancelled jobs for
at least a minute after they finish, even when `MinJobAge` is shorter.

`UndoWindow=30s` in `purr.conf` gives both owners and operators a hard cutoff. If the controller
cancels a job at 12:00:00 and cleanup finishes at 12:00:25, `scancel --undo 4711` can still
succeed at 12:00:29.999. At 12:00:30 it is too late, even if the job remains visible. A second
cancel of the same stopping run does not move the cutoff. `UndoWindow=0` turns undo off.

The current setting applies to each job at the time of the request. A window longer than
`MinJobAge` keeps eligible jobs in memory through that window. Increasing the window cannot
recover purged jobs. A dependent whose own cancellation has expired stays cancelled when you
restore its parent. The same checks apply to `purr undo` and the dashboard.

The controller remembers your last cancellation only until it restarts. After that, name the
jobs explicitly. Restarting does not renew their windows.

## In the log

For a pending job the controller records the cancellation in `Finished`. For a running job
it uses the time of `Ending` and preserves it separately in the snapshot after `Finished`.
The controller removes that timestamp on undo, requeue or purge. If an old snapshot contains
only the cleanup time of a cancelled run, a configured window prevents undo because its age
cannot be established.

Taking a cancellation back is an event of its own, `Undone`, with the run it concerns. State and
recovery apply it like any other. For one that was still ending it turns the cause of the ending
into a requeue: the nodes were told to end the run and go on doing so, and the controller queues
the job again when the last of them has. So nothing changes between controller and nodes.

In accounting a job that had run keeps the record of the cancelled attempt, and the next attempt
has one of its own, as after a requeue. Of a job that had not run there is one record, of what
became of it in the end, which stands in the place of that of the cancellation.

## Checked

Controller tests exercise the exact cutoff, cleanup on both sides of a restart, snapshot
recovery, long and disabled windows, administrative holds, queue order and dependent expiry.

The simulator undoes cancellations at random in its histories, of jobs that wait, run or end,
with keys, scopes, dependencies and tied clients, and checks the same promises as without: among
them that a key names one job, that every attempt that ended has one record, and that a tied job
does not stay when nobody waits for it. The general controller model describes a
cancellation that stands. The [window model](../../proof/tla/Undo.tla) checks the
cutoff under cleanup, repeated cancellation and restart. The [time proof](../../proof/PurrProofs/Undo.lean)
establishes that an expired window cannot reopen as the clock advances.
