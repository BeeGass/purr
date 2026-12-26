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

`--key K` names a submission: as long as the key is remembered, the same user gets the same job
for it, whatever has become of it, and fifty agents that ask wait for one job. A job that ended
without a result of its own (cancelled, node failure) gives its key up, so asking again after a
timeout runs it anew. The key must name everything that matters. A commit id does so only if the
checkout is clean; `{ git rev-parse HEAD; git diff HEAD; } | sha256sum` also covers changes to
tracked files.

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

## What a program reads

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

A time limit beyond that of the partition is only refused if the cluster has `EnforcePartLimits`.
Otherwise such a job waits, as in Slurm: `--wait T` keeps `agent run` from waiting with it for ever.

The end of the output is in `output.tail` (8 KiB, `--tail 32k` for more, at most 64 KiB), the
whole in `output.file`. `agent run` writes that to `.purr/slurm-JOBID.out` in the working
directory, which git passes over, unless `-o` says otherwise; nothing deletes it, so remove
`.purr` when it has grown. `sbatch` writes `slurm-JOBID.out` as ever.

## In a container

`purr agent gate DIR` serves a socket in `DIR` that reaches the controller only as the current
scope. Give the container `DIR` and `PURR_RUN_DIR=DIR`. `srun` does not work through it. What
is submitted runs on the cluster, not in the container, with all the rights of the user.

## What it does not protect from

A scope keeps programs from doing harm by accident. It is no wall between processes of one user:
any of them can unset the variable, and a job has all rights of its user, the files included. The
gate holds only as far as the container keeps the program away from everything else. Budgets
count time on the cluster, nothing else.

For administrators: with `Partition=agents RequireScope=yes` in `purr.conf`, that partition
takes only jobs that belong to a scope.
