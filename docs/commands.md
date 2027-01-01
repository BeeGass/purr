# Commands

Two ways lead to the same jobs.

The **commands of Slurm**, `sbatch`, `srun`, `salloc`, `squeue`, `scancel`, `sinfo`, `scontrol`, `sacct`,
`sacctmgr`, `sshare`, `sprio`, `sreport`, `sdiag`, `sstat`, `sattach`, `sbcast`, `scrontab` and `strigger`, follow their
manual pages, except for what [Compatibility](compatibility.md) lists. [Slurm commands in depth](slurm-commands.md)
goes through steps, array tasks, sockets and files for every node.
[Accounts](configuration.md#accounts-and-fair-share) explains how to set up accounts, limits and fair share.

The **plain commands** need no knowledge of Slurm: say what something needs, run it, and follow it.

| Plain | | In Slurm |
|---|---|---|
| [`purr run`](#purr-run-and-purr-batch) | Run a command with what it needs, and wait for it | `srun` |
| [`purr batch`](#purr-run-and-purr-batch) | The same in the background | `sbatch` |
| [`purr queue`](#purr-queue) | What runs, what waits, and for what | `squeue` |
| [`purr why`](#purr-why) | Why a job waits and what would let it start, or how it ended | |
| [`purr logs`](#purr-logs-wait-status-and-cancel) | What a job printed | |
| [`purr wait`](#purr-logs-wait-status-and-cancel) | Wait until jobs are over, and return their result | |
| [`purr status`](#purr-logs-wait-status-and-cancel) | All about one job, as JSON | `scontrol show job` |
| [`purr cancel`](#purr-logs-wait-status-and-cancel) | End jobs | `scancel` |
| [`purr history`](#purr-history) | What ran lately | `sacct` |

## Everything else you can ask for

**Find out what is going on**

| | |
|---|---|
| [`purr top`](#purr-top) | The queue, the GPUs and the nodes on one screen |
| [`purr gpus`](#purr-gpus) | What every GPU does, and who holds it |
| [`purr fit`](#purr-fit) | What jobs asked for against what they used |
| [`purr stacks`](#purr-stacks) | Where every process of a hanging job stands |
| [`purr shell`](#purr-shell) | A shell inside a running job |
| [`purr events`](#purr-events) | Everything that happens, as lines of JSON |
| [`purr replay`](#purr-replay) | What another configuration would have done with past jobs |

**Again, and back**

| | |
|---|---|
| [`purr undo`](#purr-undo) | Takes back a cancellation |
| [`purr rerun`](#purr-rerun) | A job again as it was, or what it was made of |
| [`purr outcome`](#purr-outcome) | What a job found, and jobs that wait for it |
| [`purr artifact`](#purr-artifact) | A small result that cannot change any more, for the jobs that depend on it |
| [`purr progress`, `purr checkpoint`, `purr yield`](preemption.md) | How far a job is, that it has saved its work, and that it can make room |

**Many tasks, or several parts**

| | |
|---|---|
| [`purr sweep`](sweeps.md) | Workers fetch the next task themselves, all within one job |
| [`purr pool`](pools.md) | Workers that are warm already, for short requests |
| [`purr service`](services.md) | Replicas that are kept running, with spares |
| [`purr group`](groups.md) | Different parts that start together |
| [`purr image`](image-staging.md) | The layers of a container image, checked and spread over the nodes |
| [`purr federation`](federation.md) | One submission for several clusters |

**For programs, and for whoever looks after the machine**

| | |
|---|---|
| [`purr --json=v1 queue`](command-json.md) | Any command as versioned lines of JSON; on a link it is `squeue --purr-json=v1` |
| [`purr agent`](#purr-agent) | One call, one JSON object, and budgets for coding agents |
| [`purr rest`](rest.md) | Slurm's REST interface, also as `slurmrestd` |
| [`purr adopt`](operations.md#logging-in-to-nodes-with-ssh) | Makes an ssh login part of its user's job |
| [`purr doctor`, `purr init`, `purr completions`](installation.md#check-a-host-and-prepare-configuration) | Is this machine ready? A first configuration, and help for your shell |
| [`purr off` and `on`, `check`, `keygen`, `hardware`, `links`](#for-administrators) | And the daemons |

Each of them has `--help`. The output on this page is from made-up clusters. Before you submit,
[`--preflight`](request-checks.md) checks a request. Steps, sockets, array tasks and resource counters
are in [Slurm commands in depth](slurm-commands.md).

## purr run and purr batch

On a [site using credits](credits.md), `--spot` waits for the next discount
and `--max-credits=N` caps the reservation. Use `sbatch --quote --json` to
estimate wait and cost before submitting.

```bash
purr run --cpus 8 --mem 16G --time 1h -- pytest tests/
purr run --cpus 8 --mem 16G --time 30m --gpu -- nvidia-smi
```

`purr run` behaves as if the command ran here: it has this terminal, environment and directory, and
its exit status is returned. `purr batch` takes the same options, prints the id of the job and is
done. The job goes on when you log out.

```bash
job=$(purr batch --cpus 16 --mem 32G --time 1d --gpu -- python train.py)
purr batch --cpus 4 --mem 8G --time 1h --after $job -- python eval.py
```

A job always says what it needs. There are no defaults, and no number without a unit:

| | |
|---|---|
| `--cpus N` | Hardware threads. Cores are given as a whole, so even numbers use them best |
| `--mem 16G` | Memory. A job that uses more is ended |
| `--time 1h30m` | How long it may run, counted from its start and not while it waits |
| `--gpu`, `--gpus 2`, `--gpus a100:2` | Whole GPUs |
| `--shards 24` | Shares of a GPU, so that other jobs can use the rest of it |
| `--begin 04:30`, `--begin now+2h` | Not before then |
| `--time-min 20m` | Accept a [shorter run](placement.md#flexible-run-times) of at least 20 minutes to start earlier |
| `--deadline 08:00` | Start only while enough time remains before [the deadline](placement.md#deadlines) |
| `--after 12,15` | Once these jobs or [selected array tasks](slurm-commands.md#wait-for-array-tasks) have succeeded. It is cancelled if one fails |
| `--name`, `--partition`, `--clusters` | What to call it, and where to run it |

A request that is too small ends the job, and one that is too large keeps it waiting. One for more than
any machine has, or than the partition allows, is refused at once. [`purr fit`](#purr-fit) shows what
earlier jobs really used. Whoever wants more than this, such as arrays or several nodes, takes `sbatch`
and `srun`: they work on the same jobs.

## purr queue

```console
$ purr queue
JOB  NAME      STATE    TIME  LIMIT  CPUS  MEMORY  GPU    WHERE
  2  train.py  RUNNING  0:00     1d    16     32G  gpu:1  n1
  5  pytest    RUNNING  0:00    30m     4      4G         n1
  4  sweep.py  PENDING     -     2h     8     16G  gpu:1  (Resources) within 1d
  3  eval.py   PENDING     -     1h     4      8G         (Dependency)
```

What runs comes first, then what waits, in the order of its turn. `within` is the latest a job starts
if nobody submits anything more important, since jobs may end before their time is up. A waiting job
is nothing to worry about, and submitting it again does not make it start sooner.

## purr logs, wait, status and cancel

```console
$ purr logs 2
epoch 1  loss 0.61

$ purr wait 6
Job 6 (render, alice) was ended at 2026-12-26T17:45:57: it reached its time limit of 00:01:00.
  Give it more time, such as --time 2m.
```

- **`purr logs JOB`** prints what a job in the background printed, also one of `sbatch`. `-f` goes on until
  it is over, and may begin before the job does. `purr batch` keeps this in
  `~/.local/state/purr/logs` for two weeks after the last word of the job.
- **`purr wait JOB...`** returns 0 if all of them succeeded, and otherwise the exit status of the first that
  did not: its own, 124 if it ran out of time, 137 if it ran out of memory, 143 if it was cancelled.
- **`purr status JOB`** prints the document of `scontrol show job --json`, also for jobs that have been over
  for long.
- **`purr cancel JOB...`** ends jobs, whether they wait or run.

### Search the output of individual ranks

Ask for an index before launching the step. Each task still writes to the terminal
or to the streams of the batch script. From another terminal, use the job number
shown by `purr queue`.

```bash
srun --indexed-logs -N2 -n8 ./solver
purr logs 42 --rank 3 --grep 'OOM|out of memory'
purr logs 42 --node n1 --stream stderr --severity warn --follow
purr logs 42 --step 0 --rank 3 --raw > rank-3.log
```

`purr run --indexed-logs` does the same for a single command. In a batch script,
use `srun --indexed-logs` for each step to retain. Alternatively, pass
`--indexed-logs` to `sbatch` or `purr batch` to export `PURR_INDEXED_LOGS=1` to the
script. That enables indexing for its `srun` steps. The script's own output stays
in the usual batch file, which `purr logs JOB` still shows. A plain command run
directly in the script has no numbered step to index.

Use `--indexed` for all indexed records. Each filter also selects the index.
The filters combine, so the second query above shows only warnings written to
standard error on n1. The default output identifies each record, for example

```text
[step=0 rank=3 node=n1 stderr warn] WARN low memory
```

- `--step N` and `--rank N` are zero-based. Ranks are numbered across the step.
  `--node LIST` accepts exact names, numeric ranges and quoted wildcards
  such as `'rack[1,3]gpu*'`.
- `--stream stdout`, `--stream stderr` (also `-e`), or `--stream both` (the default)
  choose the file descriptors independently of severity.
- `--severity` matches the first word, case-insensitively, optionally in brackets.
  Levels are `trace`, `debug`, `info`, `warn` (also `warning`), `error`, `fatal`
  (also `critical`) and `unknown` for lines without a recognised prefix.
- `--grep` takes a regular expression, up to 4,096 bytes, matched against each
  line without its line ending or the index tags. It uses `regex-lite` with
  ASCII character classes and case folding. Invalid UTF-8 becomes the replacement
  character during matching. `--raw` emits the original bytes without adding tags
  or a final newline.
- `-f` follows the job, or one step until its index closes. Complete lines appear
  as the client receives them. Concurrent steps have no shared clock. When reading
  completed output, steps appear in number order.

The client running `srun` writes one data file and one index per step under
`$XDG_STATE_HOME/purr/steps` (by default `~/.local/state/purr/steps`). Use the same
user and state directory when reading. For a step in a batch script this may mean
a shared home or running the query on the batch host. The names include the cluster,
job, attempt and start time. Queries select the current or most recent attempt
while the controller retains its record. Indexed files remain until you remove them.

Capture uses the streams carried by `srun`. It cannot be combined with `--pty`,
`--output` or `--error` on that step. Shell redirection of `srun` works. To bound
memory, long lines are indexed in pieces at 1 MiB, or sooner when unfinished lines
across ranks reach 8 MiB. Each piece is matched separately. The client syncs both
files on normal completion. A missing end marker or a damaged index produces an
error when reading finished output.

## purr history

```console
$ purr history
JOB  NAME    STATE      ENDED  TIME  LIMIT  CPUS    MEMORY  GPU  EXIT
  1  nproc   COMPLETED  17:44  0:00    10m     4  8M of 2G       0
  7  lint    FAILED     17:44  0:00     5m     2  2M of 1G       3
  6  render  TIMEOUT    17:45  1:00     1m     2  8M of 1G       0
```

The latest twenty jobs of yours, with `-n` more or fewer. `--failed` shows those that went wrong by
themselves, `--name train` those with that in their name.

## purr top

For one snapshot over SSH, run `purr top --dashboard`. Use `purr top --json`
to read one snapshot in a script. The default view is interactive.

The queue, every GPU and the nodes that are out of service on one screen, for as long as you watch.

```text
 purr top  lab  3 running  22 waiting  cpus 12/48  gpus 2/2            14:32:07
         JOB USER  NAME      ST      TIME     CPU      MEMORY
>        311 alice train-vit R    6:13:00   3.8/4     6.3G/8G  n2 gpu 97% 41G
         312 bob   notebook  R      48:20   0.1/4     2.1G/8G  n2 gpu 0% 8.4G
         313 alice prep      R      28:25   3.9/4     900M/8G  n1
         314 alice eval      PD  in 25:00       4          8G  (Resources) gpu:1
         315 bob   report    PD                 4          8G  (Priority)
  316_[1-20] alice train     PD                 4          8G  (Priority)






GPUs
 n2:0  [#######################.]  97%  [#####.......] 41/96G  alice:train-vit
 n2:1  [........................]   0%  [#...........] 8.4/96G  bob:notebook
Out of service
 n3  drained: replacing a fan  (root, 13:31:12)
q quit  enter job  c cancel  h hold  r release  / filter  m mine  g gpus  ? help
```

Running jobs come first, with the time they have left and what they use of what they hold: the cores
they keep busy, their memory, and for jobs with GPUs how busy they keep them and what of their memory
is in use. Waiting jobs say when they are expected to start and why they wait, as `squeue` and
`purr why` say it. A bar for each GPU shows how busy it is, how full its memory is, and whose jobs
hold it.

Choose a job with the arrows and press enter: its resources, what `purr why` says about it, and the
end of its output, which grows as the job writes it. `c` cancels the job, `h` holds it, `r` releases
it and `u` takes back what you cancelled last, each after a question. `/` filters by name, user or
state (`u:alice`, `n:train`, `s:pd`), `m` shows only your own jobs, `g` every GPU as `purr gpus`
does, `?` the keys, `q` leaves.

The queue changes as soon as the controller says that something happened. What jobs and GPUs use is no
event, and is read again every three seconds (`--delay`). Only the lines that change are written, so a
slow connection will do. With `NO_COLOR` set there are no colours, only bold and reverse video, which
read well on light and on dark terminals. CPUs and memory come from the control groups of the jobs,
which the node daemons are asked for while the screen is open. Where there are none, or a node cannot
be reached, they show as `-`.

## purr undo

```console
$ scancel 4711
$ purr undo
job 4711 (train) is back in the queue, where it was
job 4712 (eval) is back too; it was cancelled because it waited for job 4711
```

Use `purr undo` for your last cancellation or `scancel --undo 4711 4712_3` to name a job
and an array task. The latter is equivalent to `purr undo 4711 4712_3`. Choose a single
cluster with `-M`. The `--undo` form refuses step ids, signals and filters.

- A job that had not started waits again where it did: with its id, priority and age, and held if it
  was held.
- A job that had run is queued again and **starts from the beginning**, as after `scontrol requeue`.
  Its output file is written anew unless it was submitted with `--open-mode=append`. A job that may
  not be started again (`--no-requeue`) stays cancelled.
- A job that is still ending is queued again once it is gone.
- Jobs that were cancelled because they waited for one of these (`--kill-on-invalid-dep`) come back
  with it.

Only batch jobs can come back. You can undo your own cancellations. An operator can also undo
someone else's. An administrator's hold stays in force. After a controller restart, name the
jobs explicitly.

By default you have as long as the controller retains the job, at least one minute and usually
`MinJobAge` (five minutes by default). The site can set [`UndoWindow`](design/undo.md#how-long)
to shorten or extend that time or to disable undo. With `UndoWindow=30s`, the controller must
receive your request **before 30 seconds have elapsed since cancellation**, even if cleanup
is still in progress. Each cancelled dependent has its own cutoff. Check `scontrol show config`
for an explicit `UndoWindow`.

## purr rerun

```console
$ sbatch --bundle -c8 --mem=32G --gres=gpu:1 train.sh
Submitted batch job 4711
$ purr rerun --show 4711
job 4711 (train.sh) of alice: COMPLETED
submitted   2026-03-02T10:12:44 from node01
command     sbatch --bundle -c8 --mem=32G --gres=gpu:1 train.sh
directory   /srv/users/alice/work
commit      9f2c1e7a5b1c4d2e8f0a1b2c3d4e5f6a7b8c9d0e
ran         2026-03-02T10:13:01 to 2026-03-02T14:02:11 on node01
held        cpu=8,mem=32G,node=1,gres/gpu=1
hardware    AMD EPYC 9354 32-Core Processor, NVIDIA A100, driver 570.86, kernel 6.8.0-51

environment (61 variables)
  HOME=/srv/users/alice
  ...

script (214 bytes)
#!/bin/bash
...
$ purr rerun 4711
Submitted batch job 5120
```

submits a batch job again as it was: the same script, arguments, options and environment, from the
same directory. A job submitted with `sbatch --bundle` (or `purr batch --bundle`) keeps its script
and environment as long as its record, so this works months later. Of other jobs it works while the
controller holds them.

`--show` prints what the job was made of instead, and `--save FILE` keeps it in a file, which
`purr rerun FILE` submits, also to another cluster. The file holds the environment, with whatever
secrets are in it, and only you can read it. Only a job's owner, and root, may see its script and
environment.

What was only about then is left out: `--dependency`, `--begin`, `--reservation`, `--scope` and
`--key`. The new job is labelled `rerun=4711`. Plain `--bundle` records the git commit where
available. To [pin code and data](job-bundles.md) across working tree changes, add
`--bundle-code src --bundle-input data`. `purr rerun --verify FILE` checks the stored
bytes and prints the manifest. Add `--expect SHA256` to require a separately recorded digest.
One array task, `purr rerun 4711_3`, runs that task alone.

The cost is one file for each different script and environment of bundled jobs, in
`StateSaveLocation`, removed with the last of their records (`KeepHistory`, for ever by default).

## purr outcome

A job can record what it found, and later jobs can wait for that:

```console
$ cat train.sh
#!/bin/sh
python train.py
purr outcome loss=$(tail -n 1 metrics.txt) stage=trained
$ sbatch train.sh
Submitted batch job 4711
$ sbatch --dependency=afterif:4711:loss.lt.0.5 eval.sh
Submitted batch job 4712
$ purr outcome --job=4711
loss=0.31
stage=trained
```

`purr outcome NAME=VALUE...` in a job records the values, and `NAME=` takes one out. A program may
instead write `name=value` lines to the file named by `$PURR_OUTCOME` on the first node of the job,
which is read when the job ends. Names are letters, digits, `_`, `-` and `.`; a job has at most 32
of them, with values of up to 256 bytes. `scontrol show job` shows them as `Outcome=`, `sacct --json`
and `purr agent run` as `outcome`. Once the job is over, what it recorded stands.

`--dependency=afterif:JOB:NAME.OP.VALUE` waits for the job to complete and for what it recorded to
hold: `.lt.`, `.le.`, `.gt.`, `.ge.`, `.eq.` and `.ne.`, which no shell takes for something else.
Several conditions after one job must all hold (`afterif:4711:loss.lt.0.5:acc.ge.0.9`). Numbers are
compared as numbers, anything else only with `.eq.` and `.ne.`. A job that did not record the name,
or failed, never meets the condition, and the job that waits is then treated as after any dependency
that cannot be met. What a job recorded is known while it is in memory: a job that waits for it keeps
it there, and one submitted after it has left is refused.

Use [`purr agent start --win-if`](agents.md#winning-on-a-measured-outcome) to cancel the
other candidates once one successful job meets a set of outcome conditions.

## purr why

```console
$ squeue
             JOBID PARTITION     NAME     USER ST       TIME  NODES NODELIST(REASON)
                 3      main     prep    alice PD       0:00      1 (Priority)
                 2      main   report    alice PD       0:00      1 (Resources)
                 4      main    plots    alice  R       0:01      1 n1
                 1      main    train    alice  R       0:01      1 n1

$ purr why 3
Job 3 (prep, alice) is waiting.
  It waits for room in partition main.
  1 waiting job is considered before it.
  It is expected to start at 2027-01-11T22:24:32 (in 06:59:58) on n1, if nobody submits anything
  more important and every job takes as long as it may.
  That becomes possible when job 2 (report, alice) ends.
  Any one of these would let it start now:
    - a time limit of at most 05:59:00 (it asks for 08:00:00)
```

Job 4 was submitted last and runs already: it is over before job 2 needs its cores. Job 3 is not,
but it would be with a shorter time limit, so `scontrol update JobId=3 TimeLimit=5:59:00` starts it
at once. For a job that does not wait any more, `purr why` says what became of it, and what to ask
for if it ran out of time or memory.

A job that a limit holds hears which limit, of which account, user or QOS, and how far it is from
it:

```console
$ purr why 4
Job 4 (third, alice) is waiting.
  It cannot start: MaxJobs=1 of user alice of account sci is reached: 1 such job runs.
```

## purr gpus

One block for each GPU: what it does, and each job that holds it or a share of it, with what the job
holds, what it uses now and at most, and how busy it keeps the card or for how long it has left it
idle. Guests are jobs that run on what others leave idle, see [Keeping GPUs busy](gpus.md).

```console
$ purr gpus
n1 gpu 0  NVIDIA RTX PRO 6000 Blackwell Workstation Edition   compute 98% (guests 94%)   memory 7.1 of 95.6 GB   70 C
  1  alice  notebook  holds  89.6 GB   uses 0.0, at most 8.5   busy 0%
  2  bob    sweep     holds  39.8 GB   uses 4.5                busy 98%         guest
```

Alice holds nearly the whole card and does nothing with it just now, so a job of Bob's computes on
it. Half a minute later she is back:

```console
$ purr gpus
n1 gpu 0  NVIDIA RTX PRO 6000 Blackwell Workstation Edition   compute 98%   memory 15.7 of 95.6 GB   74 C
  1  alice  notebook  holds  89.6 GB   uses 8.5                busy 98%
  2  bob    sweep     holds  39.8 GB   uses 4.5                busy 0%          guest, stopped while others compute
```

## purr fit

What jobs of the last week asked for and what they used, one line for each job name, so that the
next run of the same work can ask for less. The lines with the most waste come first, in
cluster-hours. `-a` shows the jobs of everybody, `-S` changes since when.

```console
$ purr fit
USER   NAME    JOBS  CPUS            MEMORY           GPU MEMORY      GPU TIME       TIME LIMIT                  UNUSED
                     asked/95%/most  asked/95%/most   asked/95%/most  gpus/95%/most  asked/95%/most              cluster-h
alice  train   2     8/2.0/2.0       12G/1800M/1800M  -               -              02:00:00/00:01:11/00:01:11  0.01
alice  report  1     2/2.0/2.0       4G/7M/7M         -               -              00:30:00/00:01:06/00:01:06  0.00
```

Each cell has what the last job asked for, what 95 percent of the jobs stayed below, and the most
that any of them used. `train` could do with two CPUs and 2 GB instead of eight and twelve.

After `sbatch` at a terminal, a line on standard error says so where the last runs of the same work
(the same user and name) used far less than is asked for now:

```console
$ sbatch train.sh
Submitted batch job 4712
purr: note: the last 12 runs of "train" used at most 9G of memory (asks for 64G) and 41 minutes (asks for 1 day); see purr fit
```

Only runs that completed and took a minute or more count, at least three of them, and nothing is
said of what one of the last twenty ran out of. It comes at most once a day for the same work, only
where both outputs are a terminal (not for scripts that read them, in jobs, with `--parsable` or
`--quiet`, or in agent mode), and never holds up the submission: the history is asked once the job
is accepted, for at most 0.3 seconds. `PURR_HINTS=0` switches it off.

For matching single-node templates, [`--size-hints` and `--auto-mem`](request-checks.md#compare-repeatable-work)
use controller measurements and report the decision at submission. Only the
second option authorizes lowering memory, with a mandatory user floor.

## purr events

```console
$ purr events
{"position":5,"time":1799697872.993,"event":"submitted","job_id":1,"name":"train","user_name":"alice","restart_cnt":0}
{"position":6,"time":1799697872.993,"event":"started","job_id":1,"name":"train","user_name":"alice","restart_cnt":0,"partition":"main","nodes":"n1","cpus":24}
{"position":11,"time":1799697874.008,"event":"ending","job_id":1,"name":"train","user_name":"alice","restart_cnt":0,"cause":"cancelled","by":"alice"}
{"position":13,"time":1799697874.027,"event":"finished","job_id":1,"name":"train","user_name":"alice","restart_cnt":0,"job_state":"CANCELLED","reason":"None","exit_code":0,"signal":0}
```

Use `--follow` to keep listening. Save the last processed `position` and reconnect with
`--since=POSITION`. The controller keeps the last 16,384 externally visible events in
the write-ahead log and snapshots, including across restarts. A subscriber can receive
the same event again after losing its own cursor. Deduplicate by cluster and position.
An expired cursor, a cursor beyond a restored backup or a gap before an upgrade produces
a `gap` line. Refresh current state with `squeue --json` and `sinfo --json`.

[Cooperative jobs](preemption.md) can also emit `progress`, `checkpoint`, `stalled`,
`gpu_reclaimed`, `gpu_paused` and `gpu_resumed`. Policy displacement emits
`preempting`. A checkpoint event confirms the action without broadcasting
the ID. The job owner can find the ID with `purr status JOBID`.

Other job events are `submitted`, `held`, `released`, `changed`, `started`, `suspended`, `resumed`,
`ending`, `requeued`, `finished` and `restored`, when its cancellation was taken back; `node` and
`partition` tell that the state of one was changed.
`scope_opened` and `scope_ended` are about [agent mode](agents.md). `-j`, `-u` and `--scope` choose whose
events to show, `-M` those of another cluster.

With `--otlp=URL` they go to an OpenTelemetry collector instead, as OTLP/JSON over HTTP:

```console
$ purr events --follow --otlp=http://collector:4318
```

Each job that ends, or is queued again, is a trace: a span for the whole attempt and inside it one for
waiting, for starting (until the script or first step runs), for running and for ending. The span of
the job normally says who ran it and where, its state, reason, exit status and labels, and what it used. The
waiting span has the last reason it waited for. Every ten seconds a few metrics follow: jobs pending
and running, jobs submitted, started and finished since the export began, nodes by state, CPUs and
GPUs, and how busy each GPU is and how full its memory.

With [`TracePhases=yes`](phase-tracing.md), measured spans cover controller work, node
startup, MPI, steps and cleanup. Detailed exports replace free-form names, scope paths and
labels with bounded evidence. See `sacct --json -j JOBID` for the intervals and trace IDs.
The collector receives cumulative counts and microseconds grouped by phase.

Without `--follow`, what the controller still remembers is sent once. Headers for the collector come
from `OTEL_EXPORTER_OTLP_HEADERS`. Only plain HTTP is spoken; for TLS, send to a collector nearby that
forwards. What the collector does not take is kept, up to 16 MB, and sent again later. A follower
started again with `--since=0` sends what the controller still remembers; the ids of the traces stay
the same, so that a collector can tell what it has had.

## purr shell

```console
$ purr shell 2 nproc
32
```

opens a shell in a running job, or runs a command there, with the job's cores, memory, GPUs and
environment and beside whatever the job is doing. `-w NODE` chooses one of its nodes. The shell is
the one you use, except from a Mac, where it is `bash`.

### Open a shell alongside a rank

```bash
purr stacks 4711
sdebug 4711 --rank 5
purr sdebug 4711 --step 2 -- sh -c 'echo "$PURR_TARGET_RANK"'
purr shell --rank 5 4711
purr shell --step 2 --rank 5 4711 -- sh -c 'pwd; echo "$PURR_TARGET_PID"'
purr shell 4711 --step batch --rank 0 -- env
```

Use the numeric job ID. `sdebug` is a Purr command, also available as
`purr sdebug` without installing command links. It defaults to rank zero
and always requires a live target. `purr shell` without a rank instead
selects a node. Rank numbers start at zero within each step. When a
single numbered step has that live rank, it wins over the batch wrapper.
If multiple numbered steps have it, give `--step N`. Use `--step batch`
for the batch wrapper alone. A rank chooses its node, so leave out `-w`.
Arguments after the command or `--` pass through unchanged. A local terminal
gets a pseudo-terminal in the job. A pipe or redirected command keeps its
ordinary streams and exit status.

The controller must show the current running job to its owner. The node checks
the owner again, including for a caller with administrative rights. An attempt,
node, step, start time, supervisor serial, rank and live task PID must all match
the lookup. A missing task, ambiguous selection, inaccessible worker, older
supervisor or missing managed cgroup causes a refusal. A scoped command must
still be able to see the job through the controller. Tenant jobs which forbid
additional host sessions keep that restriction.

By default the shell is a new one-task overlapping step with the target's Purr-selected CPU
affinity, NUMA policy, GPU visibility masks, starting directory and job mount
view. That includes job-private temporary space and the live `--throwaway`
overlay. The shell gets its own leaf under the selected step cgroup, inheriting
limits from the step and job. The populated parent keeps its processes and
its subtree controller settings. Ending the shell cleans up its leaf. Ending
the target rank also stops its shells, even while siblings continue. The
application and shell compete for the same resources.

Use `PURR_TARGET_PID`, `PURR_TARGET_RANK`, `PURR_TARGET_STEP` and
`PURR_TARGET_ATTEMPT` to identify the target. Its process is left running.
The shell keeps its own step identity and never joins a PMI or MPI session.
The default shell reproduces the settings the scheduler applied at launch.
For a read-only snapshot of all ranks use
[`purr stacks`](#purr-stacks).

### Debug in the live runtime

```bash
sdebug 4711 --rank 5 --step 2 --exact
purr sdebug 4711 --exact --step batch -- /bin/sh -c 'pwd; ulimit -n'
```

Use `--exact` when a supervised task has entered its own rootless
container, changed directory or narrowed its CPU mask. Select the **task
leader**. A wrapper should `exec` the application in place. If a launcher
forks a separate container process, this command selects the supervised
launcher. It never searches its descendants for a likely substitute.
The requested shell or command must exist inside the selected root.

The debugger starts in the **same cgroup v2 directory** as the rank.
It shares the job and step limits, device filter and any OOM pressure.
It takes the rank's current CPU affinity, nice value, umask, soft and hard
resource limits, filesystem root and working directory. Purr supplies the
rank's original NUMA policy and GPU and HCA masks. The task's private
environment, in-process driver settings, threads, open descriptors and MPI
session are never copied. The command receives a terminal or relayed
standard streams. Use shell redirection at the caller for files.

Supported Linux jobs run under a system node daemon. The caller must be
the unscoped, non-root job owner. The rank must retain its UID, GID and
supplementary groups. The ordinary Purr mount view, private temporary
directories and throwaway overlays are supported. A rootless container
can use one directly owned child user namespace mapping **only** the
same nonzero UID and GID, as with `unshare --map-current-user`. Its new
mount, network, IPC, UTS or cgroup namespaces must belong to that child.
PID and time namespaces must match the supervisor. Purr drops the host
identity before entering application namespaces and clears capabilities
and sets `no_new_privs` before executing the command.

The node refuses changed or privileged identities, remapped root, foreign
namespaces, a changed security policy, inaccessible or ambiguous process
metadata, loss of the managed cgroup and affinity outside a launch mask.
It also refuses tenant or scoped jobs, scoped clients, tokens, guests,
independent task hooks, unsupported supervisors and missing kernel
facilities. A refusal never retries as a normal shell. The node allows
eight concurrent exact sessions per job on that node.

The supervisor checks the full task identity and its retained
[pidfd](https://man7.org/linux/man-pages/man2/pidfd_open.2.html), pins the
runtime and rechecks it at launch. The debugger shares the selected
[namespaces](https://man7.org/linux/man-pages/man2/setns.2.html). It does
not freeze the application. The node samples the runtime identity every
250 ms while the session is active and closes it on a detected change.
This cannot detect every transient change between samples. A dedicated
[subreaper](https://man7.org/linux/man-pages/man2/PR_SET_CHILD_SUBREAPER.2const.html)
monitors task and supervisor exit, reaps detached debugger children and
keeps cleanup local to the session. The target and siblings can continue
after the debugger exits. The job's resource counters already include
the debugger.

## purr stacks

```console
$ purr stacks 4711
job 4711 (train) on n[1-2]: 9 processes at 3 places

1 process: stuck in the kernel (D) in nfs_wait_bit_killable
  python train.py --rank 5
    Thread (active): "MainThread"
        _open_file (torch/serialization.py:716)
        load (torch/serialization.py:1025)
    n2: 31877 rank 5

7 processes: sleeping (S) in futex_do_wait
  python train.py --rank 0  (and 6 like it)
    Thread (idle): "MainThread"
        all_reduce (torch/distributed/distributed_c10d.py:2501)
  other threads: 12 sleeping (S) in futex_do_wait, 2 sleeping (S) in ep_poll
    n1: 4051 rank 0, 4052 rank 1, 4053 rank 2, 4054 rank 3
    n2: 31873 rank 4, 31875 rank 6, 31876 rank 7

1 process: sleeping (S) in do_wait
  /bin/bash /var/spool/purr/job4711/slurm_script
    n1: 4032
```

says where every process of a running job stands, over all its nodes: its state, the function in the
kernel that it waits in, its command line and, for Python programs on nodes that have
[py-spy](https://github.com/benfred/py-spy), the Python stack. Processes that stand at the same place
are listed together, so that the one that hangs the others shows at once. Nothing is paused or
stopped, and py-spy is run so that it does not pause the program either.

The looking is done by a step of the job, named `stacks` in `sacct`, on each of its nodes, so it sees
what the job's user sees and no more. The kernel gives kernel stacks to administrators only; for
everyone else there is the function above. py-spy is looked for beside the interpreter, in the
environment the program started with and in that of `purr stacks`. Where the system forbids one
process to look into another (`kernel.yama.ptrace_scope` 1 or higher, the default of Ubuntu), py-spy
cannot, and says so. `--json` gives the same as a document.

## purr artifact

In a producing batch job, use `purr artifact put shard shard.txt`.
Purr computes a SHA-256, byte count and row count on the bytes it stores.
To check a known digest at upload or download, add `--expect SHA256`.
Each LF ends a row and a final nonempty unterminated record counts once.
The empty file has zero rows. The limit is eight files of at most 1 MiB
each per attempt, with three outcome fields per file. Names use up to
40 letters, digits, underscores or dashes excluding comparison operators.

```sh
id=$(sbatch --parsable --wrap='printf "one\ntwo" > shard.txt && purr artifact put shard shard.txt')
sbatch --dependency="afterif:$id:artifact.shard.rows.eq.2:artifact.shard.bytes.eq.7" \
       --wrap="purr artifact get $id shard verified.txt && ./process verified.txt"
```

The dependency waits for a successful attempt. A condition such as
`artifact.shard.sha256.eq.DIGEST` compares digest text exactly. An ordinary
outcome update, submission label or output file cannot supply a verified
field. Submitting the same bytes under the same name is idempotent.
Replacing them is refused. A retry starts without the previous attempt's
objects. A download requires the same owner and scope access. It verifies
the contents before creating a new file and refuses to overwrite a path.

These objects are retained while the job is in the controller's job table.
The history keeps the recorded descriptor but is not a long-term blob
store. Export important results before the job ages out. For larger files
publish a small manifest, then have the consumer verify every external
object it names. The controller verifies only the uploaded bytes.

## purr replay

Plays a job history, from purr or from Slurm, through the controller under one or two
configurations, and compares how long the jobs would have waited.
[Operations](operations.md#trying-another-configuration-on-past-jobs) has an example.
Use `purr replay --events DIRECTORY CONFIG [CONFIG]` for the
[recorded dispatch comparison](operations.md#comparing-recorded-dispatches).

## purr agent

```console
$ purr agent run -J quick -c 2 --mem=1G -t 5 -- sh -c 'echo building; exit 3'
{"schema":"purr/1","job":5,"name":"quick","state":"FAILED","reason":"NonZeroExitCode","partition":"main","nodes":"n1","cpus":2,"mem_mib":1024,"submit":1799698473,"wait_s":0.002,"elapsed_s":0.026,"limit_s":300,"exit":{"code":3,"signal":0},"used":{"cpu_s":0.001,"mem_mib":1},"output":{"file":"/srv/users/alice/work/.purr/slurm-5.out","bytes":9,"tail":"building\n"},...}
```

submits a job, waits for it and says in one line how it went; the exit status is that of the job.
`start`, `show`, `stop` and `resume` handle scopes, which give a session a budget and an end. All of
that is described in [Coding agents](agents.md).

## For administrators

| | |
|---|---|
| `purr off`, `purr on` | Have this machine for oneself for a while, and give it back, see [Operations](operations.md#having-a-machine-for-oneself) |
| `purr check [--config FILE]` | Which settings are not honoured, and what follows from that |
| [`purr import-slurm --state-dir=DIR --sacct=FILE`](migration-from-slurm.md#rehearse-the-history-import) | On Linux, import completed jobs and steps from a `sacct -P` export with headers while the target controller is stopped. Available since 0.2.1. |
| `purr plugin test NAME [--config FILE]` | Try a [plugin](plugins.md) with one JSON question on standard input |
| `purr daemon` | Controller and node in one process, for a single machine |
| `purr ctld`, `purr noded`, `purr login` | The controller, a compute node, and a host that only submits |
| `purr keygen FILE` | A new key for a cluster, or for two clusters that may use each other |
| `purr hardware`, or `slurmd -C` and `slurmd -G` | This machine as lines for `slurm.conf` and `gres.conf` |
| `purr links DIR` | Links named after the commands of Slurm |

### Export the accepted configuration

`scontrol write config [file]` asks the controller for its accepted settings
and the node and partition states from one view. It requires the local
controller owner or root, without confinement, forwarding or a token. Run
it in a private directory and protect the contents as configuration data.
The command creates a new file with a millisecond suffix, placed before
`.toml` for a unified configuration. Without a file argument, the base
name is the accepted main configuration path. Output is synced and
created with mode 0600 or stricter. An existing path is never overwritten.

```sh
scontrol write config ./accepted
```

Use the printed path with `purr check --config`. A failed reload leaves the
last accepted declarations available. For a legacy main file, included
declarations are expanded. Keep the companion files in their expected
locations relative to the exported main file. Unrepresentable text is
refused. The unified file contains its own sections. Neither form backs
up the journal, credentials stored in other files, jobs or service state.
Compare the [public command reference](https://slurm.schedmd.com/scontrol.html#OPT_write).

### Controlled node restarts

A local unconfined operator can request maintenance on a node list or
`ALL` when the site has explicitly set an absolute
[`RebootProgram`](https://slurm.schedmd.com/slurm.conf.html#OPT_RebootProgram).
There is no default power command. These commands can interrupt jobs and
invoke the site program on real machines. The following syntax is for an
isolated test node with a recording program.

```sh
scontrol reboot ASAP nextstate=RESUME 'reason=maintenance test' n1
scontrol show node n1
scontrol cancel_reboot n1
```

* A normal request waits for an idle node. `ASAP` drains it immediately.
  `FORCE` applies the node-loss policy to active jobs and still waits for
  process and equipment cleanup. The entire list is validated first.
* `cancel_reboot` and `scontrol update NodeName=n1 State=CANCEL_REBOOT`
  work only while waiting. Once issued, a restart is never retried just
  because the controller or daemon reconnects. An uncertain delivery can
  therefore require operator intervention.
* The node checks the configured program, ticket, boot and deadline,
  syncs its receipt, and runs the program directly with a clean environment.
  It passes `SLURMD_NODENAME`, `PURR_REBOOT_TICKET` and a system `PATH`.
  The program must execute synchronously, keep standard input open for
  the inherited lock, and leave no detached helpers. A successful return
  alone does not establish a new boot.
* The controller needs a changed kernel boot ID and a successful startup
  check before `ResumeTimeout` seconds from issuance (default 60). A
  configured `HealthCheckProgram` also runs for this check even without a
  periodic interval. The node caps each program at the smaller of the
  remaining interval and 60 seconds. Clocks must agree across hosts.
* The default preserves a prior drain, except that `ASAP` defaults to
  `RESUME`. An explicit `nextstate=DOWN`, a refusal, an independent fault
  or timeout keeps the node unavailable across reconnects. Inspect the
  failure before requesting `State=RESUME` for a down or drained node.
  A site with [qualification checks](soak.md) still requires them.
  A quarantined node must go through `State=SOAK`.

The [guest regression](../tests/vm/reboot.sh) changes a synthetic boot ID
and uses a recording executable. It exercises the orchestration without
power cycling a machine. The [public reboot command](https://slurm.schedmd.com/scontrol.html#OPT_reboot)
describes the corresponding operator interface.
