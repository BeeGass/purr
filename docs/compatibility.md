# Compatibility with Slurm

purr keeps what people and scripts touch: the commands and their options, what they print,
`#SBATCH` lines, environment variables, `slurm.conf`, `gres.conf`, `cgroup.conf`, exit codes,
and the meaning of job states and reasons. The reference is Slurm 25.11. It does not speak
Slurm's network protocol and has no `libslurm`: the two cannot share a cluster.

`purr check` reads a configuration and lists every setting that is not honoured, and
whether that matters. An option that cannot be honoured is an error if something else would
run, or with other resources, and a note otherwise. Only what is inherited in environment variables
(`SBATCH_...`) and has no effect is passed over without a word.

## Deliberate differences

Each of these is a place where following Slurm would lose work, surprise somebody, or leave
resources idle.

### Scheduling

| Slurm | purr | Why |
|---|---|---|
| Jobs start when a timer fires: every few seconds, backfill every 30 s | They start when something changes that lets them | Nothing is gained by waiting |
| Backfill reserves whole nodes for a waiting job | It reserves the resources the job will use | On a small cluster one waiting job would otherwise block everything longer than itself |
| A request for more CPUs than any node has is accepted and waits for ever (`PartitionConfig`) | It is refused by `sbatch` | It could never run |
| A requeued job may not start again for about two minutes | It keeps its place in the queue and may start at once | It has waited before |
| All jobs have a priority near zero with `priority/basic`, so `--nice` does nothing | The base priority is 1,000,000 | `--nice` works |
| Time limits are checked every 30 s | They are kept to the second | |
| Job ids of array tasks are taken as tasks start | The tasks of an array have consecutive ids from the start | Every task can be named from the beginning |

### Reliability

| Slurm | purr | Why |
|---|---|---|
| `sbatch` answers before the job is saved; a crash of the controller can lose the jobs of the last seconds and hand out their ids again | `sbatch` answers when the job is on disk | An accepted job stays accepted |
| Hooks and `srun` may run before accounting knows about the end of the job | The record comes first | A hook that asks `sacct` gets the final state |
| Unless `InactiveLimit` is set, a job outlives an `srun` that was killed | It ends with its client | Otherwise dead sessions keep resources |
| Changing the devices or cores of a node under running jobs can hand them out twice | The node gets no new jobs until the running ones fit its new configuration, and shows as draining | |
| `MaxBatchRequeue` counts failed launches | It also counts runs that were lost with their node, if they come one after the other. Then the job is held with the reason `JobHoldMaxRequeue` | A job that brings its node down would go on to the next, and the next |

### Reservations

| Slurm | purr | Why |
|---|---|---|
| A job whose limit is longer than its reservation is ended with the reservation | It gets the shorter limit when it starts, or does not start for the last minute | `squeue` tells the truth, and the warning of `--signal` comes in time |
| Jobs that still wait when their reservation ends are held | They wait with the reason `ReservationDeleted`, and go on if there is one of that name again or they are moved out of it | |

`scontrol create reservation` knows names, users, groups, nodes or a number of nodes, times, and the
flags `MAINT`, `OVERLAP`, `IGNORE_JOBS`, `HOURLY`, `DAILY` and `WEEKLY`. Reservations of cores, licences or
accounts, and the other flags, are refused, and so are `Users=-name` and `Nodes=+name` (`Users-=` and
`Nodes+=` work). `--reservation` names one reservation, not a list. `scontrol show reservation` gives no
partition and no `SPEC_NODES` flag, and `sacct` no `ReservationId`, since purr has none of these.

### Accounts and fair share

Without accounts and without `AccountingStorageEnforce` nothing is kept and nothing changes. With
them, [accounts](design/accounts.md) are part of the controller's own state.

| Slurm | purr | Why |
|---|---|---|
| Accounts live in slurmdbd and a database | A change is an event of the controller and in effect when `sacctmgr` returns. Every cluster keeps its own; `sacctmgr dump` and `load` carry them over, also from a slurmdbd | No second daemon and no database |
| `sacctmgr` also keeps events, federations, resources, reservations, runaway jobs, statistics, transactions and wckeys | It says that purr keeps none | They are slurmdbd's own |
| Usage decays in steps of `PriorityCalcPeriod` | It is computed for the moment it is asked for; factors and priorities are computed every `PriorityCalcPeriod` | The numbers do not depend on how often anybody looks |
| A job that waits for minutes of usage is looked at again and again | It starts the moment decay has made room | |
| `sprio` shows the priority of a job in each partition | One priority for the job, on the row of each partition | purr orders a job by one priority |
| `sreport` knows from the database when nodes were down or reserved | `Down`, `PLND Down` and `Planned` are 0, and `Reported` is what is configured times the period | No history of node states is kept |
| Energy of jobs | Always 0 | Not measured |
| `sacctmgr show cluster` gives the controller's address and protocol | They are empty or 0 | There is no database to register with |
| `sacctmgr load` of the file of another cluster | With `cluster=` and the own cluster's name | A controller keeps one cluster |
| `scontrol update` of a partition's `QOS`, `AllowQos`, `AllowAccounts` and the like | Change `slurm.conf` and `scontrol reconfigure` | |
| Licences in `PriorityWeightTRES` | They change no priority | |

### Several clusters

Works without an accounting database; see [the architecture](design/architecture.md#several-clusters).

| Slurm | purr | Why |
|---|---|---|
| A cluster that is down disappears from `-M` lists without a word | It is named on standard error and the exit status is 1 | |
| An unknown name is skipped if others are left | The command stops before doing anything | It is a typing mistake |
| `scancel -M a,b 123` cancels job 123 on both | It cancels where exactly one has it, and refuses if both do | Ids are unique only within a cluster |
| In a `salloc -M b` shell only `srun` knows about b | Every command there means b | `scancel $SLURM_JOB_ID` would hit a stranger |
| A job inherits `SLURM_CLUSTERS` from whoever submitted it | It does not | Commands in a job mean the cluster it runs on |
| `--json` with `-M` prints a `CLUSTER:` line into the document | One valid document | |

### Output

| Slurm | purr | Why |
|---|---|---|
| A job whose nodes are out of service waits with one of three texts, such as `ReqNodeNotAvail, May be reserved for other job` | Always with `ReqNodeNotAvail, UnavailableNodes:` and those of the nodes it could use that are missing | It says who has to be repaired |
| A job that any reservation keeps off waits with `ReqNodeNotAvail, Reserved for maintenance` | Only if it is one with `MAINT`; else `ReqNodeNotAvail, May be reserved for other job` | Slurm has both texts, and this is what they say |
| `--version` prints `slurm` and a version | `purr` and its own. Commands and output are those of Slurm 25.11 | It is another program |
| Commands look for a missing controller for ten seconds | For five while it is restarted, and for one if there is no trace of it | |
| Names, comments and command lines are printed as they are | Their control characters, line breaks included, are printed as `?`. `sacct` keeps the line breaks and tabs of `SubmitLine` and of scripts, `--json` escapes everything, and `scontrol write batch_script` writes the script unchanged | A job name is other people's text: it could move the cursor of whoever lists the queue, or fake a line of the listing. Submitted lines are copied to submit again |

### Limits

A request that goes beyond one of these is refused with a message that says so. They are far from
what people do, and keep one user from taking the controller away from all others.

| What | At most |
|---|---|
| A job script | 4 MB, as with Slurm's `max_script_size` |
| One argument of a script, or one variable of its environment | 128 KB, which is what Linux allows |
| Name of a job, partition, node or feature; a comment | 1 KB; 64 KB |
| Partitions of a job; different generic resources of a job | 64 |
| Conditions in `--dependency` | 10,000 |
| Jobs named by one `scancel` or `scontrol` | 131,072 |
| Entries in one filter, such as `squeue -j` | 10,000 |

### Input that Slurm refuses

Durations may have units (`--time=2h30m`, `1.5d`, `--begin=now+2h`), and sizes may have decimals and
binary unit names (`--mem=1.5T`, `16GiB`).

## Additions

What Slurm does not have. Without these options, and without `PURR_SCOPE` and `PURR_AGENT`
in the environment, the commands behave as described above; see [agent mode](agents.md). The
options are only known by their full names, so that abbreviations mean what they mean in Slurm.

| Option of `sbatch` | Meaning |
|---|---|
| `--key KEY` | Names the submission: the same key of the same user is answered with the same job |
| `--label NAME=VALUE` | Recorded with the job; may be given several times |
| `--throwaway` | What the job writes in its working directory is gone when it ends |
| `--scope NAME` | Submits into this scope, below that of `PURR_SCOPE` |

`squeue`, `sacct` and `purr events` take `--scope NAME`, and `scontrol show job` shows
`Scope=`, `Key=` and `Labels=` of jobs that have them.

## Supported in part

| What | What works, and what does not |
|---|---|
| Accounts | `sacctmgr` adds, changes, deletes, shows, dumps and loads accounts, users, QOS, associations, coordinators, the own cluster, TRES and problems. `GrpJobsAccrue`, `MaxJobsAccrue` and their relatives of QOS are kept and shown but not enforced |
| Preemption by QOS | `Preempt`, `PreemptMode`, `PreemptExemptTime` and `GraceTime` are kept and shown; no job is preempted for them yet |
| `sreport` | `cluster Utilization`, `UserUtilizationByAccount`, `AccountUtilizationByUser`, `job SizesByAccount`, `user TopUsage` and `reservation Utilization`; other reports are refused |
| Binding tasks to CPUs | A step's tasks go to their cores or threads by themselves where they fit them exactly, as with `task/affinity`. `srun --cpu-bind` and `SLURM_CPU_BIND` take `none`, `cores`, `threads`, `map_cpu:`, `mask_cpu:`, `verbose` and `quiet`. CPUs outside the job bind nothing, with a warning, where Slurm fails the step. There is no binding to sockets or NUMA domains: `--cpu-bind` refuses those forms by name, and in the variable they are passed over. |
| `TaskProlog`, `TaskEpilog` | They run around each task, with `export`, `unset` and `print`; the epilog of a step once all its tasks are over, for at most five seconds. `--task-prolog` and `--task-epilog` of `srun` are not run. |
| `HealthCheckProgram` | Runs when the node joins and every `HealthCheckInterval` after that, in any state of the node, and is ended after a minute. Without an interval, or with 0, it never runs, as in Slurm. |
| MIG | `gres.conf` names each slice with `MultipleFiles`, and `slurmd -G` prints the lines. A job opens only what its slices need, and `CUDA_VISIBLE_DEVICES` names them by UUID. There are no compute times and no guests beside an owner. Built from NVIDIA's documentation and tested with made-up answers: it has not run on a divided card. |

## Not supported

Reported by `purr check` or by the command that is asked for it:

- preemption, except of jobs in spare partitions; licences, burst buffers
- heterogeneous jobs, federation, backup controllers
- the commands `sattach`, `sbcast`, `scrontab`, `sprio`, `sshare`, `sstat` and `strigger`, and `scontrol` with
  `reboot`, `notify`, `top`, `wait_job`, `listpids` and `write config`
- these options of `sbatch`, `srun` and `salloc`, which are refused because something else would run without
  them: `--cpus-per-gpu`, `--ntasks-per-gpu`, `--ntasks-per-socket`, `--gpus-per-socket`, `--cores-per-socket`,
  `--sockets-per-node`, `--extra-node-info`, `--mincpus`, `--tmp`, `--deadline`, `--core-spec`, `--thread-spec`,
  `--container`, `--multi-prog`, `--relative`, `--uid`, `--gid`
- mail (`--mail-type` and `--mail-user` are accepted and do nothing; `EpilogSlurmctld` can send it)
- a private `/tmp` for each job (`job_container.conf`), `RequeueExit` and `RequeueExitHold`
- PMI and PMIx: `srun` starts the tasks of an MPI program but does not connect them; use the
  launcher of the MPI library within an allocation
- choosing nodes by network topology, power saving, cloud and dynamic nodes
- SPANK, `job_submit`, `cli_filter` and other plugins, `slurmrestd`, `sview`, X11 forwarding
- cgroup v1
- ranges of array tasks in a dependency (`afterok:12_[1-3]`); a job, a whole array and a
  single task (`12`, `12_*`, `12_3`) work
- node counts (`ib*2`) and bracketed alternatives (`[a|b]`) in `--constraint`; `&`, `|`, `,`
  and parentheses work
