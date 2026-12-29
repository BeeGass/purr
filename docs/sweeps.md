# Pull-based arrays and parameter sweeps

Use `purr sweep` for independent tasks of uneven duration in one allocation. For example,
submit the following script with `sbatch` from a directory visible to the workers.

```sh
#!/bin/sh
#SBATCH --nodes=2
#SBATCH --ntasks=8
#SBATCH --time=1:00:00
purr sweep run --workers 8 --array 0-9999 --lease 2m --attempts 3 -- \
    sh -c 'exec ./evaluate "$PURR_SWEEP_TASK_ID"'
```

The command starts one `srun` step. A worker takes one element, runs the command,
reports its exit code and asks for another. Faster workers can finish more elements.
The allocation, its user, its scope and its ordinary job limits still apply.
The elements share one scheduler job ID, step output and working directory.
Use `sbatch --array` when each element must have its own scheduler record.

## Parameters and workers

`--array 2-8:3,20%2` selects 2, 5, 8 and 20 with at most two live leases.
Indices are sorted and duplicates are removed. Each command receives
`PURR_SWEEP_TASK_ID` and `PURR_SWEEP_GENERATION` (the first grant is 1).
Outside an enclosing array it also gets `SLURM_ARRAY_TASK_ID`.
The default number of workers is `SLURM_NTASKS`, or one when it is absent.

For parameters, use `--values FILE` in place of `--array`. Each UTF-8 line is a value,
including spaces and empty lines. Indices start at zero. The worker supplies the
value in `PURR_SWEEP_VALUE` without interpreting shell syntax. The file must be
a regular file accessible on all workers. The limit is 16 MiB, 64 KiB per value.
Keep secrets out of the command line and parameters.

```sh
purr sweep run --values models.txt --workers 4 --lease 5m -- \
    sh -c 'exec ./check-model "$PURR_SWEEP_VALUE"'
```

To choose step layout and binding yourself, start the queue separately. This example
runs inside a job that already holds at least four CPU slots.

```sh
purr sweep init --array 0-127 --lease 45s -- ./check || exit 1
srun -n4 --kill-on-bad-exit=0 --wait=0 purr sweep worker -- ./check
purr sweep status
```

Give `worker` the same command and arguments as `init`. Supply `--values FILE` to both
when using a file. A SHA-256 digest checks the argument boundaries and parameter
contents. The job owner remains responsible for the executable, environment and data
on the workers. Workers run a fresh process per command with no standard input.
Only one sweep can be initialized in an allocation. Repeating the same initialization
is harmless. A different definition is refused.

## Failure and recovery

The controller records a grant before returning it. It checks the user, scope,
job attempt, task, generation, worker identity, pull sequence and deadline.
Even an operator cannot complete work for another user. Each process has at most
one live lease. Retrying a pull returns the original grant and its remaining time.
A matching duplicate result is acknowledged without incrementing counts.
A contradictory duplicate is refused.

A lease is a **hard time limit** for one command, including communication.
Choose 1 second to 24 hours, default 60 seconds. The worker attempts to kill the
command's process group at the deadline. The controller rejects a completion at
or beyond that deadline, even before another worker claims the task. It collects
overdue leases on the next live request, including after a controller restart.
Lost elements return to the front of the queue with a higher generation. The
default limit is three grants per element, adjustable from 1 to 64. An ordinary
nonzero exit counts as a terminal failure. Only lost or expired work is retried.
If the entire worker step dies, `run` can start up to `--attempts` steps in total.
It stops when a step cannot obtain any new work. After expiry or completion the
supervisor closes a stuck worker step after two idle checks 500 ms apart. A replacement worker can join
an active allocation with `purr sweep worker`.

**Commands must tolerate repeated execution.** A lost worker or a disconnected node
can leave a process running. The controller can accept only one result. It cannot
undo external writes. Use idempotent operations or independently fence publication
with the job attempt, element ID and generation. No process-level isolation between
elements or transactional publication of command output is implied.

An automatic requeue of a live allocation preserves completed indices and invalidates
outstanding claims. The next attempt must run the same sweep definition. A cancellation
stops claims and completions. The controller retains only totals after a job ends,
until that job is purged. Explicitly restarting an already terminal job starts fresh.

## Inspecting results

`purr sweep status JOBID` prints one JSON object. Inside the allocation the ID can be
omitted. `ready`, `active`, `succeeded`, `failed`, `exhausted` and `unfinished` sum to
`total`. `issued` includes retry grants and `expired` counts lost grants. `closed` means
the allocation ended. `done` means each element has a terminal result, including
failures. `run` prints final counts after the workers' output and exits successfully
only if every element succeeded.

A sweep admits up to 100,000 elements before deduplication, 1,024 ranges and
8,192 worker identities per allocation attempt. Live sweeps are bounded at
200,000 elements per user and 1,000,000 for the controller.

## Checks and timing

The [Lean proof](../proof/PurrProofs/SweepLease.lean) proves the fence, strict expiry,
retry descent and terminal stability for a single element. Rust tests compare the
actual completion check with this model. The [TLA+ model](../proof/tla/SweepLease.tla)
checks two workers, delayed reports, restart, loss and three generations. It checks
eventual settlement or exhaustion under fair pulls and clock progress. A separate
10,000-element test checks redistribution and snapshot round trips.

The ignored test `compare_the_tail_on_two_workers` in
[`crates/purr/tests/cluster/sweep.rs`](../crates/purr/tests/cluster/sweep.rs)
runs two private node daemons on one machine and checks that both methods execute
the same eight inputs. Four 350 ms sleeps precede four 20 ms sleeps. Static
assignment gives each worker one contiguous half. Three trials, alternating order,
measured submission through completion in the Rust test profile.

| Method | Trial 1 | Trial 2 | Trial 3 |
|---|---:|---:|---:|
| Static | 1.452 s | 1.447 s | 1.467 s |
| Pull | 0.956 s | 0.865 s | 0.960 s |

This synthetic example measures the completion tail under a deliberately skewed
ordering. It makes no prediction for production workloads or networked hosts.
