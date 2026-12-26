# Commands

`sbatch`, `srun`, `salloc`, `squeue`, `scancel`, `sinfo`, `scontrol`, `sacct` and `sdiag` take the
options and print the columns that they have in Slurm; their manual pages apply, except for what
[Compatibility](compatibility.md) lists. This page is about what comes on top.

| | |
|---|---|
| [`purr why`](#purr-why) | Why a job waits, and what would let it start |
| [`purr gpus`](#purr-gpus) | What every GPU does, and who holds it |
| [`purr fit`](#purr-fit) | What jobs asked for against what they used |
| [`purr events`](#purr-events) | Everything that happens, as lines of JSON |
| [`purr shell`](#purr-shell) | A shell inside a running job |
| [`purr replay`](#purr-replay) | What another configuration would have done with past jobs |
| [`purr agent`](#purr-agent) | Jobs for programs: one call, one JSON object |
| [For administrators](#for-administrators) | `check`, `keygen`, `hardware`, `links`, and the daemons |

Each of them has `--help`. Those that show something take `--json`.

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
at once. For a job that does not wait any more, `purr why` says what became of it.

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
`ending`, `requeued` and `finished`; `node` and `partition` tell that the state of one was changed.

## purr shell

```console
$ purr shell 2 nproc
32
```

opens a shell in a running job, or runs a command there, with the job's cores, memory, GPUs and
environment and beside whatever the job is doing. `-w NODE` chooses one of its nodes.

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
| `purr check [--config FILE]` | Which settings are not honoured, and what follows from that |
| `purr daemon` | Controller and node in one process, for a single machine |
| `purr ctld`, `purr noded`, `purr login` | The controller, a compute node, and a host that only submits |
| `purr keygen FILE` | A new key for a cluster, or for two clusters that may use each other |
| `purr hardware`, or `slurmd -C` and `slurmd -G` | This machine as lines for `slurm.conf` and `gres.conf` |
| `purr links DIR` | Links named after the commands of Slurm |
