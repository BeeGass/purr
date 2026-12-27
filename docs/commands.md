# Commands

Two ways lead to the same jobs.

The **commands of Slurm**, `sbatch`, `srun`, `salloc`, `squeue`, `scancel`, `sinfo`, `scontrol`, `sacct`,
`sacctmgr`, `sshare`, `sprio`, `sreport` and `sdiag`, take the options and print the columns that they
have there. Their manual pages apply, except for what [Compatibility](compatibility.md) lists.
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

And there is what neither has:

| | |
|---|---|
| [`purr gpus`](#purr-gpus) | What every GPU does, and who holds it |
| [`purr fit`](#purr-fit) | What jobs asked for against what they used |
| [`purr events`](#purr-events) | Everything that happens, as lines of JSON |
| [`purr shell`](#purr-shell) | A shell inside a running job |
| [`purr replay`](#purr-replay) | What another configuration would have done with past jobs |
| [`purr agent`](#purr-agent) | Jobs for programs: one call, one JSON object |
| [For administrators](#for-administrators) | `off` and `on`, `check`, `keygen`, `hardware`, `links`, and the daemons |

Each of them has `--help`. The output on this page is from made-up clusters.

## purr run and purr batch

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
| `--after 12,15` | Once these jobs have succeeded. It is cancelled if one of them does not |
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

## purr events

```console
$ purr events
{"position":5,"time":1799697872.993,"event":"submitted","job_id":1,"name":"train","user_name":"alice","restart_cnt":0}
{"position":6,"time":1799697872.993,"event":"started","job_id":1,"name":"train","user_name":"alice","restart_cnt":0,"partition":"main","nodes":"n1","cpus":24}
{"position":11,"time":1799697874.008,"event":"ending","job_id":1,"name":"train","user_name":"alice","restart_cnt":0,"cause":"cancelled","by":"alice"}
{"position":13,"time":1799697874.027,"event":"finished","job_id":1,"name":"train","user_name":"alice","restart_cnt":0,"job_state":"CANCELLED","reason":"None","exit_code":0,"signal":0}
```

With `--follow` it goes on with what happens next, also after a restart of the controller. Remember
the last `position` and come back with `--since=POSITION` to miss nothing. The controller
remembers the last 16,384 events since its start; if that was not enough, the first line has the
event `gap`, and `squeue --json` says what is the case now.

The events of a job are `submitted`, `held`, `released`, `changed`, `started`, `suspended`, `resumed`,
`ending`, `requeued` and `finished`; `node` and `partition` tell that the state of one was changed, and
`scope_opened` and `scope_ended` are about [agent mode](agents.md). `-j`, `-u` and `--scope` choose whose
events to show, `-M` those of another cluster.

## purr shell

```console
$ purr shell 2 nproc
32
```

opens a shell in a running job, or runs a command there, with the job's cores, memory, GPUs and
environment and beside whatever the job is doing. `-w NODE` chooses one of its nodes. The shell is
the one you use, except from a Mac, where it is `bash`.

## purr replay

Plays a job history, from purr or from Slurm, through the controller under one or two
configurations, and compares how long the jobs would have waited.
[Operations](operations.md#trying-another-configuration-on-past-jobs) has an example.

## purr agent

```console
$ purr agent run -J quick -c 2 --mem=1G -t 5 -- sh -c 'echo building; exit 3'
{"schema":"purr/1","job":5,"name":"quick","state":"FAILED","reason":"NonZeroExitCode","partition":"main","nodes":"n1","cpus":2,"mem_mib":1024,"submit":1799698473,"wait_s":0.002,"elapsed_s":0.026,"limit_s":300,"exit":{"code":3,"signal":0},"used":{"cpu_s":0.001,"mem_mib":1},"output":{"file":"/home/alice/work/.purr/slurm-5.out","bytes":9,"tail":"building\n"},...}
```

submits a job, waits for it and says in one line how it went; the exit status is that of the job.
`start`, `show`, `stop` and `resume` handle scopes, which give a session a budget and an end. All of
that is described in [Coding agents](agents.md).

## For administrators

| | |
|---|---|
| `purr off`, `purr on` | Have this machine for oneself for a while, and give it back, see [Operations](operations.md#having-a-machine-for-oneself) |
| `purr check [--config FILE]` | Which settings are not honoured, and what follows from that |
| `purr daemon` | Controller and node in one process, for a single machine |
| `purr ctld`, `purr noded`, `purr login` | The controller, a compute node, and a host that only submits |
| `purr keygen FILE` | A new key for a cluster, or for two clusters that may use each other |
| `purr hardware`, or `slurmd -C` and `slurmd -G` | This machine as lines for `slurm.conf` and `gres.conf` |
| `purr links DIR` | Links named after the commands of Slurm |
