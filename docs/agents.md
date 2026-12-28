# Coding agents on purr

For whoever lets programs that write code use a cluster: what to tell them, and what purr
does for them. The reasons are in [the design](design/agent-mode.md). Nothing here changes how
purr behaves for anybody else.

## What to put into an agent's instructions

> Run everything expensive (builds, tests, benchmarks, training) on the cluster:
> `purr agent run --cpus-per-task N --mem SIZE --time T -- COMMAND`. It waits for the job and
> prints one JSON object with its state, what it used and the end of its output; the exit status
> is that of the command. Ask for what the work needs: a job that exceeds `--mem` or `--time` is
> killed. If there is an `error`, go by its `code`, and use the options under `try` if there are
> any. Add `--key NAME`, naming the work, so that asking again waits for the same job.

This is for programs that read JSON. One that reads what people read is better off with the
[plain commands](commands.md#purr-run-and-purr-batch), where one sentence is enough: "Run everything
expensive with `purr run --cpus N --mem SIZE --time T -- COMMAND`." Neither has to know Slurm.

On a cluster with a `slurm.conf`, limits are enforced as far as its `cgroup.conf` says so; see
[Configuration](configuration.md#examples).

## The loop

Use `purr agent run --test-only` to ask about a job before committing.
On a [cluster with credit prices](credits.md), the reply includes a credit
rate and the full reservation. The quote leaves the balance unchanged.

```
eval "$(purr agent start fix-issue-7 --gpu-hours 4 --jobs 20 --lease 5m --while $$)"
purr agent run -c 8 --mem 16G --time 10m -- cargo test
purr agent show
purr agent stop
```

`start` opens a **scope**, a named group of jobs with common limits, and prints two variables.
`PURR_SCOPE` puts everything that follows into the scope, and keeps it there: its commands see
and touch only the scope's jobs. `PURR_AGENT` makes the commands answer in JSON. A `start`
within a scope opens one inside it (`fix-issue-7/reviewer`), whose jobs count against both; give
each sub-agent its own.

Limits of `start`: `--gpu-hours` and `--cpu-hours` (a job counts with its time limit until it is
over, then with what it took), `--jobs` not over yet, `--rate` submissions a minute,
`--stop-after N` failures of the same command with the same exit status in a row (then nothing
starts until `purr agent resume NAME`, from outside the scope), `--partition`.

`--lease T` ends the scope, and cancels its jobs, when nobody has been there for that long: a
command that runs or waits counts, `--while PID` stays for as long as that process lives. Without
a lease a scope lives on until it is stopped, or a day after its last job.

## Asking again

With a [narrow token](design/access.md#narrow-tokens), use a key unique to the scope.
The controller refuses a key held outside that scope or whose job has left memory.

`--key K` names a submission: as long as the key is remembered, the same user gets the same job
for it, whatever has become of it, and fifty agents that ask wait for one job. A job that ended
without a result of its own (cancelled, node failure) gives its key up, so asking again after a
timeout runs it anew. The key must name everything that matters. A commit id does so only if the
checkout is clean; `{ git rev-parse HEAD; git diff HEAD; } | sha256sum` also covers changes to
tracked files.

## Sharing a successful check

For a command whose only result is its exit status, output and recorded outcomes, let
`purr agent run` compute a key. For example, when the compiler and its dependencies are
pinned in the indicated image, run either of these from a directory shared with the batch host.

```sh
purr agent run --cache git --cache-context rust-image-23 --export=NIL,PATH,HOME \
    --cpus-per-task 4 --time 5m -- cargo test --locked --offline
purr agent run --cache dir:fixtures --cache-context checker-8 --export=NIL,PATH \
    -- ./check cases.txt
```

- `git` requires a clean checkout at its root, including no untracked non-ignored files.
  The input is the commit and the checked-out bytes of tracked files. Ignored build products
  and Git metadata stay out. Sparse or unchecked entries, submodules and links are refused.
- `dir:PATH` takes the contents of a relative directory as a standalone input, including
  hidden files and empty directories. Choose a directory free of `.git` and `.purr`.
  Both modes need at least one regular file and reject links and special files.
- `--cache-context` is required. Change this ID whenever the external toolchain, data,
  machine requirements, dependencies or other inputs outside the copy change. The command
  must give the same result regardless of its job number, temporary path, clock and node.
  The key includes arguments, resource request, working directory, labels and the exported
  environment. The default passes almost everything through, so a changing variable can
  prevent sharing. Use `--export=NIL,PATH,...` to select a stable environment.

The batch host needs a matching `purr` on `PATH` and, for `git`, access to the same checkout
and Git. It rechecks the bytes while making a private temporary copy. Missing or changed
input fails the job before the command can run. Relative paths start inside that copy.
The copy is discarded after normal execution. This is ordinary execution as the job user,
with access to absolute paths, the network and the rest of the machine. Keep side effects,
publishing, secrets and required output files out of cached checks. There is no artifact
restore. A forced termination may leave a private temporary directory.

Only a single command after `--` with the default streams is supported. Leave off `--key`,
arrays, redirection, scheduling dependencies, hold, deferred start, requeue, login environment,
`--test-only`, `--bundle`, `--throwaway` and custom `commit` or `purr.cache.*` labels.
Each JSON answer includes `content_key` and `shared`. The first caller gets `shared:false`.
Another caller with the same user and exact scope can join the job or get its successful
record, including its tail and outcomes, with `shared:true`. Completed results expire after
one hour or when the job leaves controller memory, whichever comes first. A later request
after failure or cancellation starts afresh. Each caller keeps its own `--wait` deadline.

## Preserving an experiment

Use `purr agent run --bundle --bundle-code src --bundle-input data -- ./src/check`
to keep a private copy of explicitly selected inputs. The controller records
the effective program and argument digest and a non-secret identifier of
the scope generation. [Job bundles](job-bundles.md) describes the manifest,
the difference between a commit and captured working files, and replay
after edits. `--cache` and pinned bundles are separate submission options.

## Several candidates at once

```
purr agent start race --first-wins --lease 5m --json
for patch in a b c; do
    purr agent run --scope race --throwaway --time 10m -- ./try.sh $patch > $patch.json &
done
wait
```

The first job of `race` that succeeds ends it, which cancels the others; their objects carry the
error `SCOPE_ENDED`. `--throwaway` gives each job its own view of the working directory: what it
writes there is gone when it ends, so candidates can be built in one checkout side by side. Files
named with `-o`, `-e` and `-i` are written for real. A directory with another filesystem mounted
below it is refused, since the view could not show it, and programs that are setuid and device
files do nothing in the view. A node daemon that does not run as root needs unprivileged user
namespaces for that, which Ubuntu 24.04 and later forbid by default.

A job submitted in agent mode carries the label `commit`, the commit that was checked out where
it was submitted. Its record also says what the nodes were and how their GPUs ran, so two
measurements can be compared.

### Winning on a measured outcome

Use `--win-if` to keep trying until one successful candidate meets a target. For example,
each `check.sh` can run the tests, measure latency, and record
`purr outcome tests=pass latency_ms="$measured"` before exiting successfully.

```sh
purr agent start search --win-if tests.eq.pass:latency_ms.lt.15 --lease 5m --json
for candidate in a b c; do
    purr agent run --scope search --time 10m -- ./check.sh "$candidate" > "$candidate.json" &
done
wait
purr agent show search
```

The first successful job **in this scope itself** whose final [outcomes](commands.md#purr-outcome)
pass every condition wins. A live update alone never decides the race. The batch host also
reads `$PURR_OUTCOME` at the end. A later value replaces an earlier one. A failed attempt,
a missing measurement or an outcome from a child scope cannot win. Jobs that succeed without
qualifying still count as successful jobs. When the controller records a winner, it cancels
the remaining jobs in this scope and below it. If none wins, the scope stays open until it
ends normally or you stop it.

Specify up to 32 conditions, joined with `:` or given as repeated `--win-if` options.
The comparisons `lt`, `le`, `gt` and `ge` need finite numbers. `eq` and `ne` also compare
words. A numeric target always requires a finite numeric result, including with `ne`.
Time or latency must be reported by the program in the agreed units. A race makes no
guarantee about how soon a losing process exits after cancellation.

In a [local controller test](../crates/ctld/tests/race_dispatch.rs),
16 matched runs each had 16 active candidates. The winner's position
rotated through all 16. From sending a qualifying final report to receipt
of the last of 15 cancellation orders on one simulated node, the median
was 4.052 ms and the maximum was 12.239 ms. A repeat with other work
on the machine gave a 4.074 ms median and an 837.127 ms maximum. These
observations do not support a fixed latency guarantee. The controller sent all the
orders before any loser reported an exit. This measures control traffic
including the durable decision. Signal delivery, process teardown and
resource release happen separately.

`--win-if` implies `--first-wins`. Reopening the same live race requires the same rule.
Only the job's owner can write an outcome through the client while the job is active.
Initial `outcome.*` labels are refused for these races. `purr agent show` lists the rule
as `limits.win_if` and the winning job as `ended.job` with `ended.why` equal to `WON`.

### Submit a batch candidate

Create the race **once** with `purr agent start`. Submit each candidate to
that existing race from the same parent scope. For a race won by the first
successful exit, use `--cancel-losers-on=pass`.

```sh
purr agent start patches --first-wins --jobs 16 --lease 5m --json
sbatch --race-group=patches --cancel-losers-on=pass check.sh patch-a
sbatch --race-group=patches --cancel-losers-on=pass check.sh patch-b
```

For a measured target, repeat the same conditions in the same order.

```sh
rule=tests.eq.pass:latency_ms.lt.15
purr agent start speed --win-if="$rule" --lease 5m --json
sbatch --race-group=speed --cancel-losers-on="$rule" bench.sh variant-a
sbatch --race-group=speed --cancel-losers-on="$rule" bench.sh variant-b
```

`--race-group` names a path below `PURR_SCOPE`, just like `--scope`. Give
both flags once on the command line. Scripts cannot opt into cancellation
through `#SBATCH` directives. The two flags are also available to
`purr agent run`. They check the authenticated user's exact group and rule
before submission, including `--test-only`. The controller compares the
authenticated owner's path, opening time and rule again in the admission
turn, after any policy wait. A missing, ended or mismatched
group is refused. Submitting never creates, reopens or changes a group.
All existing limits and ancestor policies apply. A winner can end the
race before the next submission reaches the controller.

This form is local to one cluster. It excludes `--scope`, `--clusters`,
delegated identity, `--key`, `--cache`, services, heterogeneous groups
and federated dispatch. A disconnected submission is never resent on a
new connection without rechecking the race. Check `purr agent show NAME`
and the queue before retrying a submission whose result is uncertain.

### Race cancellation latency

The winning decision, attempt history and orders to stop the remaining
attempts share a durable commit. The controller can begin that commit
before planning later starts. It checks the durable ticket before sending
orders and flushes the affected node sockets ahead of watcher replies.
A disconnected node learns about an outstanding stop when it reconnects.
Resources remain held until the controller records each node's report
or declares the node lost.

The [process test](../crates/purr/tests/cluster/race_latency.rs) ran
16 candidates across four isolated node daemons on one Linux host.
Each run rotated the winner. All processes had to start before the gate
opened. The winning script wrote a qualifying final metric and exited.
The other scripts ran `sleep`. The test used kernel PID file descriptors
to observe the interval between the winner exiting and the last of the
15 losers exiting. It separately verified the terminal job states and
resource release. Each row contains 16 races.

| Concurrent activity | Median | p95 | Maximum |
|---|---:|---:|---:|
| No added readers | 5.877 ms | 6.271 ms | 13.878 ms |
| Job, node and statistics readers | 5.995 ms | 7.247 ms | 11.982 ms |

The readers received 3,020 job, 35,480 node and 67,359 statistics replies
during the loaded test. The median and p95 above are the eighth and
fifteenth sorted samples. Timestamps are when the observer woke, so
multiple exits can be seen together. In a separate four-candidate case
the controller crashed and restarted before the gate opened. The last
loser exited 386.837 ms after the observed winner exit.

A [writer stall test](../crates/ctld/src/server/latency.rs) paused the
actual writer at notification of the preceding commit. During a 100.149 ms
pause, neither the cancellation nor any of 48 pending read replies was
visible. The simulated node received its order 12.675 ms after the writer
was released, including the test's one-millisecond observation loop.
This injects writer backlog without changing disk durability. Another
[restart test](../crates/ctld/tests/race_dispatch.rs) discarded an order
before processing it and verified redelivery for that same losing attempt.
Network delays, storage stalls, signal handlers and the configured kill
grace can all lengthen the interval. The process tests exercise cooperative
CPU workloads on one host. They do not bound arbitrary job teardown.

## What a program reads

The leading option in `purr --json COMMAND ...` gives every command the
[versioned JSON Lines interface](command-json.md), including its controller
responses and separate application streams. Links accept `--purr-json`.
The existing agent output described below remains available unchanged.

With `PURR_AGENT`, `sbatch`, `squeue`, `sacct`, `sinfo`, `scontrol`, `scancel` and the plain commands print
one JSON object a line and nothing on standard error. Options that name a format (`-o`,
`--parsable`, `--json`) print what Slurm prints, and so do `scontrol show config` and what else has no
object of its own. `srun`, `salloc`, `purr run` and `purr logs` show what the job prints, as ever. Jobs get
`PURR_SCOPE` but not `PURR_AGENT`, so scripts that parse Slurm's output keep working.

The `reason` of a job is one word, the one that Slurm has for it. `detail` stands beside it if
there is more to say, such as `UnavailableNodes:n[1-3]`: somebody has to look after these nodes.
What went wrong with a command is in `error`, whose `code` says what to do:

| `code` | What to do |
|---|---|
| `MEMORY`, `NODE_CONFIG`, `NODE_COUNT`, `GRES`, `TIME_LIMIT` | Ask for less, see `try` |
| `INVALID_PARTITION`, `PARTITION_ACCESS`, `PARTITION_UNAVAILABLE` | Take another partition, see `try` |
| `FEATURE`, `DEPENDENCY`, `ARRAY`, `INVALID`, `UNSUPPORTED` | The request says something that cannot be: `detail` says what |
| `ACCESS_DENIED`, `INVALID_JOB_ID` | Not yours, or not there |
| `RESERVATION`, `RESERVATION_ACCESS` | Name a reservation you may use (`scontrol show reservation`), or none |
| `BUDGET_EXHAUSTED` | Ask for a shorter `--time`, or stop |
| `RATE_LIMITED`, `SCOPE_JOBS` | Wait (`retry_after_s`), or for a job to end |
| `SCOPE_STOPPED` | The same thing failed too often: change it, and report it |
| `SCOPE_ENDED`, `SCOPE_UNKNOWN`, `SCOPE_REQUIRED` | Open a new scope, under another name |
| `KEY_REUSED` | The key names something else: make a better one |
| `WAIT_TIMEOUT` | `--wait T` ran out, and the job is cancelled unless somebody else waits for it. `detail` says what it was waiting for |
| `UNREACHABLE` | The controller does not answer |

What a job recorded with `purr outcome` is in `outcome`, so a program that runs a test can ask for
numbers instead of reading them from the output. The end of the output is in `output.tail` (8 KiB,
`--tail 32k` for more, at most 64 KiB), the whole in `output.file`. `agent run` writes that to
`.purr/slurm-JOBID.out` in the working directory, which git passes over, unless `-o` says
otherwise; nothing deletes it, so remove `.purr` when it has grown. `sbatch` writes
`slurm-JOBID.out` as ever.

## In a container

`purr agent gate DIR` serves a socket in `DIR` that reaches the controller only as the current
scope. Give the container `DIR` and `PURR_RUN_DIR=DIR`. `srun` does not work through it. What
is submitted runs on the cluster, not in the container, with all the rights of the user.

## From elsewhere

A program that has no account on the cluster can work in a scope with a token for that scope
alone, over the [REST interface](rest.md):

```bash
scontrol token scope=fix-issue-7 lifespan=7200
```

The token confines submission, reads and cancellation to that branch. The default execution
identity is still your Unix user. On clusters with [tenant isolation](tenant-isolation.md),
restrict the scope with `--partition` to the protected partitions before asking for a token.
See [access](design/access.md#narrow-tokens).

## What it does not protect from

A scope keeps programs from doing harm by accident. It is no wall between processes of one user:
any of them can unset the variable, and a job has all rights of its user, the files included. The
gate holds only as far as the container keeps the program away from everything else. Budgets
count time on the cluster, nothing else.

For administrators: with `Partition=agents RequireScope=yes` in `purr.conf`, that partition
takes only jobs that belong to a scope.
