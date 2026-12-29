# Agent mode

People submit a few dozen jobs a day and read what a command prints. Programs that write code
submit thousands of short ones, try again when an answer is late, forget what they started, and
have to parse whatever comes back. This document describes what purr offers such programs.

## Beside Slurm, not instead of it

Agent mode belongs to the environment of a process, not to the cluster. `PURR_SCOPE` says to
which group of jobs a process belongs, and `PURR_AGENT` makes the commands answer for programs.
Everywhere else every command behaves as Slurm's does, and nobody can tell whether others use it.

Jobs inherit the first of the two but not the second: what a script in a job calls answers as in
Slurm, and works within the scope.

```
$ eval "$(purr agent start fix-issue-7 --gpu-hours 4 --jobs 50 --lease 2m)"
$ purr agent run --cpus-per-task 8 --time 5m --key test-$(git rev-parse HEAD) -- cargo test
{"schema":"purr/1","job":4711,"state":"COMPLETED","exit":{"code":0,"signal":0},...}
```

## Scopes

A **scope** is a named group of jobs of one user, with common limits and a common end. Scopes
nest: `fix-issue-7/reviewer/bench` is inside `fix-issue-7/reviewer`, and what is said about a scope
holds for everything below it. A job is submitted to at most one scope, which is part of its
record for good.

| Limit | Meaning |
|---|---|
| `--gpu-hours`, `--cpu-hours` | A budget. A job counts with its time limit until it is over, and then with the time it took. A share of a GPU counts as that part of it. A job that would not fit into what is left is refused |
| `--jobs N` | At most N jobs that are not over yet |
| `--rate N` | At most N submissions within a minute |
| `--stop-after N` | After N failures in a row of the same command with the same exit status, nothing in the scope starts any more, and nothing can be submitted, until `purr agent resume`. What runs goes on |
| `--lease T` | The scope ends when nobody has been there for this long |
| `--first-wins` | The first job of the scope itself that succeeds ends the scope |
| [`--win-if NAME.OP.VALUE[:...]`](../agents.md#winning-on-a-measured-outcome) | The first successful job of the scope itself whose final outcomes meet every condition ends it |
| `--partition A,B` | Its jobs can only use these partitions |

A job has to respect the limits of its scope and of every scope around it.

The controller checks a race after the last node report and the final state of an attempt.
It uses the order in which it processes completions. A held, requeued, failed or cancelled
job cannot win. Conditions use the `afterif` language. Missing or nonfinite measurements
never qualify. An owner can update an active job's outcomes in its own scope, subject to
the normal token restrictions. Authority to administer other users' jobs gives no right
to write their race results. Measurements are supplied by the job user.

**When a scope ends**, because it was stopped, its lease ran out or it was won, all of its jobs
are cancelled, waiting and running, and nothing more can be submitted to it. It can still be
looked at, with the reason, for as long as finished jobs (`MinJobAge`), and is then forgotten.
Until then its name cannot be used again. A scope without a lease ends a day after its last job.

**Being there** means a connection to the controller from inside the scope or a scope below it. Every
command counts while it runs, so an agent that waits in `purr agent run` is there. But a job
does not keep alive what it belongs to: a command that runs inside a job does not count for the
scope of that job and those around it. `purr agent start --while PID` leaves a process behind
that is there for as long as that other process lives. The controller does not record who is there;
after it starts, every lease begins anew.

**What this is not.** A scope keeps programs from doing harm by accident. It is no wall between
processes of the same user: any of them can leave out the variable, and a job has all rights of its
user.

## The same key, the same job

`--key K` on `sbatch` and `purr agent run` names what is being submitted. If the user has
submitted a job with this key before, nothing is submitted, and the answer is that job, whether it
waits, runs, succeeded or failed. So a submission can be repeated when the answer was lost, and
fifty agents in local scopes can wait for one job. A [narrow token](access.md#narrow-tokens)
can only reuse a job within its own scope or a child. A job that was
cancelled or lost with its node has no result and gives up its key: whoever tries again gets a new
one. As long as the job is in memory (`MinJobAge`), a key that comes back with another script,
command, directory or request for resources is refused. A key is remembered for as long as records
are kept (`KeepHistory`), but no more than 65,536 of all users together: if that is not enough,
whoever has the most of them loses the oldest.

## Computed keys

[`--cache`](../agents.md#sharing-a-successful-check) is opt-in for pure checks. It uses a
separate index from `--key`. The submitter hashes a version tag, source selection, serialized
request, command script and sorted exported environment with length prefixes and SHA-256.
The request includes the source digest, digest of the external context, arguments, resources
and requested tail size. Source paths in byte order, regular file contents, lengths and
executable bits identify what the batch host copies. A Git source includes its commit.
The context and command-line environment values stay out of the recorded submission line.
Digests are visible labels. They offer no secrecy for low-entropy inputs. Treat arguments,
output, labels and the usual stored job environment as job data.

The controller indexes the latest retained job by user, exact scope and `purr.cache.v1`
label. A match still has to pass scope, credentials and admission checks. The script and
environment blob IDs, effective request and time limit have to agree. Outcomes reported by
the batch host are results and stay on the returned record. The controller refuses request
edits and manual requeue of these jobs. It rebuilds the index on restart from retained jobs
and drops entries as jobs leave memory. Active callers share the usual tied job lifetime.
Only successful, unexpired records can answer after a job ends. History alone cannot.

## One call

`purr agent run` takes the options of `sbatch`, submits a script or the command after `--`, waits
and prints one JSON object: the final state, the exit status, times, what was used, and the end of the
output (`--tail`, 8 KiB unless said otherwise, at most 64 KiB). Its own exit status is that of the
job. The end of the output is kept with the record of the job, so it does not matter where the
command runs or whether somebody else submitted the job.

The job ends when nobody waits for it any more. With `--wait T` the command gives up after this
time and says so; the job is then cancelled unless others wait for it.

## Answers

Where `PURR_AGENT` is set, commands print JSON on standard output, one object per line, and nothing on
standard error. Nothing asks for confirmation. Commands whose options name a format (`-o`,
`--parsable`, `scontrol show hostnames`) print that, as do those few that have no object
(`scontrol show config`, `purr check`), and `srun` prints what its program does.
Whoever pays for every word it reads should not have to read `null`: members without a value are
left out. (Slurm's own `--json` writes several kilobytes for each job. It still does if that option
is given.)

| Command | One line for each |
|---|---|
| `sbatch` | submission: `job`, `tasks`, and `known` if the key was known |
| `sbatch --test-only` | request: `start`, `wait_s`, `partition`, `nodes`, `cost`, `left` |
| `squeue`, `sacct`, `scontrol show job`, `purr agent run` | job, see below |
| `sinfo`, `scontrol show node` | node: `node`, `state`, `reason`, `partitions`, CPUs, memory and GPUs, in all and free |
| `purr agent show` | scope: `scope`, limits, `spent`, `promised`, `left`, `jobs`, `in_a_row`, `expires`, `ended` |
| `scancel`, `scontrol hold`, `release`, `requeue`, `update` | job that something went wrong with; one line `{"ok":true}` if nothing did |

A job:

```
{"schema":"purr/1","job":4711,"name":"test","state":"FAILED","reason":"NonZeroExitCode",
 "scope":"fix-issue-7/tester","key":"test-1f3a","labels":{"commit":"1f3a…"},"partition":"main",
 "nodes":"n1","cpus":8,"mem_mib":16384,"gpus":0.25,"submit":1798263583,"wait_s":0.02,"elapsed_s":3.2,
 "limit_s":300,"exit":{"code":101,"signal":0},
 "used":{"cpu_s":21.4,"mem_mib":1830,"gpu_s":1.1,"gpu_mem_mib":900,"gpu_mhz":2310,"gpu_slowed_s":0},
 "output":{"file":"/srv/users/alice/slurm-4711.out","bytes":53211,"tail":"…"},
 "machines":[{"cpu":"AMD EPYC 9654","gpus":["NVIDIA H100"],"driver":"580.95","kernel":"6.8.0"}]}
```

If something goes wrong, there is one line with the member `error`, and the exit status is not zero:

```
{"schema":"purr/1","error":{"code":"MEMORY","message":"Memory specification can not be satisfied",
 "detail":"200000 MB per node requested, the largest node has 48000 MB","try":{"--mem":"48000M"}}}
```

`code` is one word that never changes its meaning; new ones may be added. `try` names options with
which the same request would be accepted, if there is an obvious one, and `retry_after_s` says that
waiting helps.

## What a record says

With each job of a scope: the scope, the key, the command, and labels (`--label NAME=VALUE`). In
agent mode the label `commit` is set to the commit that is checked out in the working directory.
For every job: what the nodes were at that moment (processor, GPU, driver, kernel), for how long its
GPUs were slowed down by heat or a power limit, and at which clock they ran. Two measurements can be
compared if these agree.

## Writing without consequences

`--throwaway` gives a job a view of its working directory on top of the real one. What it writes there
counts as its memory, nobody else sees it, and it is gone when the job ends. Fifty candidates can be
built in the same checkout at the same time.

There are no pools of prepared environments. They make up for slow starts, and a job starts in
some 15 ms.

## For administrators

`Partition=agents RequireScope=yes` in `purr.conf` accepts only jobs that belong to a scope.

## How it is built

**State.** `State.scopes` maps user and path to a scope: its limits, what it has spent, the last
failure and how often it came back, and whether it is over. Parents are found by shortening the path,
everything below a scope by the prefix. `State.keys` maps user and key to a job. Both change only
through events (`ScopeOpened`, `ScopeEnded`, `ScopeResumed`, `ScopeSpent`, `ScopesForgotten`, and those of
jobs), so they survive a restart like jobs do.

The race rule lives in the limits of `ScopeOpened`. Its first two postcard tags retain the
old boolean encoding. The third carries the bounded list of outcome conditions. Recovery
decodes the old boolean in versions 1 and 2 explicitly. A recorded `ScopeEnded` with
`End::Won` carries the sole winner across controller restarts.

**The state machine** (`machine/scopes.rs`) checks submissions, counts failures when a job is over,
ends scopes, and watches the leases with one timer. What the jobs of a scope that are not over yet
may cost is added up when it is needed.

What it allows is checked with random histories against books that are kept separately
(`machine/tests/scope_histories.rs`), and in the simulator.

**Connections.** After its greeting a client can send `ClientMsg::Enter` with a scope. From then on it
sees and touches only jobs in there, whatever rights its user has, and what it submits belongs
there. It can only go further in, never out.

**The node** reads the end of the output when a job is over and sends it with its report, tells its
hardware when it registers, and sets up the view for `--throwaway`.
