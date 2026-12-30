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
| Without `bf_licenses`, a job that waits for licences keeps none of them, and smaller ones can go past it for ever | Licences are planned for like nodes | It gets its turn |
| Without an external `BurstBufferType` plugin configured, `sbatch --bb=...` silently ignores malformed or empty burst-buffer directives | Built-in `BurstBufferBook` validates `--bb` and `--bbf` directives fail-closed at submission | Catch typos and capacity errors at submit time rather than losing stage-in work |

### Reliability

| Slurm | purr | Why |
|---|---|---|
| `sbatch` answers before the job is saved; a crash of the controller can lose the jobs of the last seconds and hand out their ids again | `sbatch` answers when the job is on disk | An accepted job stays accepted |
| Hooks and `srun` may run before accounting knows about the end of the job | The record comes first | A hook that asks `sacct` gets the final state |
| Unless `InactiveLimit` is set, a job outlives an `srun` that was killed | It ends with its client | Otherwise dead sessions keep resources |
| Changing the devices or cores of a node under running jobs can hand them out twice | The node gets no new jobs until the running ones fit its new configuration, and shows as draining | |
| `MaxBatchRequeue` limits automatic retries | Failed node launches, lost nodes and [`RequeueExit`](configuration.md#retrying-a-batch-script) share one consecutive retry count. Exceeding it requires an administrator to release the job | A batch script alternating between exit codes and lost nodes still has a bound |

### Reservations

| Slurm | purr | Why |
|---|---|---|
| A job whose limit is longer than its reservation is ended with the reservation | It gets the shorter limit when it starts, or does not start for the last minute | `squeue` tells the truth, and the warning of `--signal` comes in time |
| Jobs that still wait when their reservation ends are held | They wait with the reason `ReservationDeleted`, and go on if there is one of that name again or they are moved out of it | |

`scontrol create reservation` knows names, users, groups, accounts (`Accounts=`, including `-account`
exclusions), nodes or a number of nodes, sub-node core counts (`CoreCnt=`), licences, times, and the
flags `MAINT`, `OVERLAP`, `IGNORE_JOBS`, `HOURLY`, `DAILY`, `WEEKLY` and `LICENSE_ONLY`
(`ANY_NODES`) for a reservation of licences alone. `Users=-name` and `Nodes=+name` are refused
(`Users-=` and `Nodes+=` work). `--reservation` accepts either a single reservation or a
comma-separated fallback list (`--reservation=r1,r2`), selecting the first active authorized
reservation in list order. `scontrol show reservation` gives no partition and no `SPEC_NODES` flag,
and `sacct` no `ReservationId`, since purr has none of these.

### Accounts and fair share

Without accounts and without `AccountingStorageEnforce` nothing is kept and nothing changes. With
them, [accounts](design/accounts.md) are part of the controller's own state.

| Slurm | purr | Why |
|---|---|---|
| Accounts live in slurmdbd and a database | A change is an event of the controller and in effect when `sacctmgr` returns. Every cluster keeps its own; `sacctmgr dump` and `load` carry them over, also from a slurmdbd | No second daemon and no database |
| `sacctmgr` also keeps events, federations, reservations, runaway jobs, statistics, transactions and wckeys | Keeps single-cluster `resource` licenses; says that purr keeps no events, federations, runaway jobs, statistics, transactions or wckeys | They are slurmdbd's own |
| Usage decays in steps of `PriorityCalcPeriod` | It is computed for the moment it is asked for; factors and priorities are computed every `PriorityCalcPeriod` | The numbers do not depend on how often anybody looks |
| A job that waits for minutes of usage is looked at again and again | It starts the moment decay has made room | |
| `sprio` shows the priority of a job in each partition | One priority for the job, on the row of each partition | purr orders a job by one priority |
| [`scontrol top`](https://slurm.schedmd.com/scontrol.html) reorders by nice within an owner's queue | One atomic [reorder](commands.md#reorder-pending-jobs) of up to 131,072 movable jobs in one scope and tenant. Unrepresentable orderings and single-job `Modify` hooks cause refusal. | Avoid partial changes, bypassing policy or borrowing priority from another queue |
| `sreport` knows from the database when nodes were down or reserved | Persists node and reservation history spans in `nodes-*.log` (`NODE_HISTORY = 6`) and computes `Down`, `PLND Down`, `Planned` and `Idle` with exact conservation against `Reported` | Pre-v6 snapshots retain historical segments without backfill |
| Energy of jobs | Measured on Linux via demand-sampled `/sys/class/powercap` RAPL package counters (`PURR_RAPL_SYSFS`) and whole-device NVML GPU counters (`GPUEnergyMJ`, `ConsumedEnergyRaw`, `ConsumedEnergy`), or 0 where neither counter is exposed or an external process shares the GPU | Zero background polling threads; `UsageAccounting.tla` fences false shared-card billing |
| `sacctmgr show cluster` gives the controller's address and protocol | They are empty or 0 | There is no database to register with |
| `sacctmgr load` of the file of another cluster | With `cluster=` and the own cluster's name | A controller keeps one cluster |
| `scontrol update` of a partition's `State`, `MaxTime`, `DefaultTime`, `MaxNodes`, `MinNodes`, `DefMemPerCPU`, `MaxMemPerCPU`, `DefMemPerNode`, `MaxMemPerNode`, `PriorityTier`, `PriorityJobFactor`, `PreemptMode`, `AllowAccounts`, `AllowQos`, `Alternate`, and `GraceTime` | Applied live and persisted in the Format-7 WAL across restarts; node membership (`Nodes=`) still uses `slurm.conf` and `scontrol reconfigure` | Keeps topology inventory declarative while allowing live operational tuning |
| Licences in `PriorityWeightTRES` | `PriorityWeightTRES=...,license/<name>=<weight>` contributes `weight * count` to multifactor TRES priority and `sprio` | |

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

### Steps

Use a positive numeric allocation ID for `srun --jobid` and `purr shell`. For an
array task use its individual job ID. A step suffix or array selector is refused
here because dropping the suffix could select a different allocation.

| Slurm | purr | Why |
|---|---|---|
| The tasks of a step always talk to their `srun`, so `sattach` can join any step | A single task without `--label` has the streams of an `srun` on its own host itself. `sattach` reads the files that it writes to; a terminal or a pipe of `srun` cannot be joined, unless `srun` ran with `-l` or `PURR_ATTACHABLE=1` | Nothing is copied on the way |
| `sattach` says nothing about a task that a signal ended, and exits with 0 | It says so and exits with 128 plus the signal, as `srun` does | A script learns that something died |
| A line of `--multi-prog` with a quote that does not end fails the task that would run it | `srun` refuses the file before it asks for anything | It is a typing mistake |
| A `--task-prolog` that is not a fully qualified path fails each task | `srun` refuses it | It could never run |
| `srun --export=NONE true` calls `execve` with no default `PATH` and fails with exit code 2 | The shepherd strips caller environment variables except `SLURM_*`, and resolves bare command names against POSIX default `PATH` (`/usr/local/bin:/usr/bin:/bin`) | Matches `execvp(3)` semantics; absolute paths behave identically |

### Output

| Slurm | purr | Why |
|---|---|---|
| A cancelled job is forgotten after `MinJobAge`, as any other | Kept at least through the configured `UndoWindow`, or at least a minute by default | So that `purr undo` can bring it back |
| A job whose nodes are out of service waits with one of three texts, such as `ReqNodeNotAvail, May be reserved for other job` | Always with `ReqNodeNotAvail, UnavailableNodes:` and those of the nodes it could use that are missing | It says who has to be repaired |
| A job that any reservation keeps off waits with `ReqNodeNotAvail, Reserved for maintenance` | Only if it is one with `MAINT`; else `ReqNodeNotAvail, May be reserved for other job` | Slurm has both texts, and this is what they say |
| `--version` prints `slurm` and a version | `purr` and its own. Commands and output are those of Slurm 25.11 | It is another program |
| Commands look for a missing controller for ten seconds | For five while it is restarted, and for one if there is no trace of it | |
| Names, comments and command lines are printed as they are | Their control characters, line breaks included, are printed as `?`. `sacct` keeps the line breaks and tabs of `SubmitLine` and of scripts, `--json` escapes everything, and `scontrol write batch_script` writes the script unchanged | A job name is other people's text: it could move the cursor of whoever lists the queue, or fake a line of the listing. Submitted lines are copied to submit again |

### Tokens, REST and ssh

| Slurm | purr | Why |
|---|---|---|
| A token of root's or `SlurmUser`'s acts as them | No token speaks for root; such a token only speaks for others | A leaked token cannot run as root |
| Whoever holds a token can have another one made | A token makes no token | A short lifespan would mean nothing |
| Tokens are for users | `scontrol token scope=NAME` also makes one for [a scope](agents.md) | A program gets no more than it needs |
| `slurmrestd` refuses to run as root or `SlurmUser` | It may, and then serves local users as themselves | The kernel says who they are |
| `slurmrestd` can speak TLS | Serves native TLS 1.3 directly when `--tls-cert` and `--tls-key` are given (pure-safe-Rust RFC 8446 `X25519` + `ChaCha20-Poly1305` + `Ed25519`, rejecting TLS 1.2 and older), or runs plain HTTP behind a local proxy | No OpenSSL C library inside the daemon; see [access](design/access.md) |
| REST errors carry Slurm's numbers | `error_number` is -1 | The numbers are not documented |
| `pam_slurm_adopt` is a PAM module | `pam_exec` runs `purr adopt` | No library of ours inside sshd |
| A refused login is told why | It sees the connection closed, and the log says why | `pam_exec` cannot speak to the client |
| `pam_slurm_adopt` wants `pam_systemd` out of sshd's stack | So does `purr adopt`; where it stays, a required session line still puts the login into the job | What the user's systemd manager runs is outside either way |

### Limits

A request that goes beyond one of these is refused with a message that says so. They are far from
what people do, and keep one user from taking the controller away from all others.

| What | At most |
|---|---|
| A job script | 4 MB, as with Slurm's `max_script_size` |
| One argument of a script, or one variable of its environment | 128 KB, which is what Linux allows |
| Name of a job, partition, node or feature; a comment | 1 KB; 64 KB |
| Partitions of a job; different generic resources of a job | 64 |
| Conditions in `--dependency` after [array expansion](commands.md#wait-for-array-tasks) | 10,000 per job, 100,000 across an array. The expanded environment variable must fit in 128 KB |
| Jobs named by one `scancel` or `scontrol` | 131,072 |
| Entries in one filter, such as `squeue -j` | 10,000 |

### Input that Slurm refuses

The [units and filter guide](request-checks.md#units-and-filters) lists
which arguments count seconds, minutes, hours, bytes or MiB when bare.
Explicit units work across those classes, including `after:12+2h30m`,
`--mem=.5TiB` and `--signal=USR1@1.5m`. Decimal components have up to six
fractional digits. Memory uses powers of 1024 even with `MB` or `GB`.
History expiry retains its distinct months, days and hours grammar.
In TRES-minute settings a single lowercase `m` now means minutes. Use
uppercase `M` for the older binary multiplier.

Lists accept commas, numeric brackets, `*` and `?`. Commas inside brackets
stay inside one expression. Empty elements and descending ranges fail.
Read-only name filters accept up to 10,000 patterns, node requests up to
65,536 and job partition lists up to 64. The general host-list converter
allows 1,048,576 names. Expansion allows 64 MiB of name text, estimated
using the widest alternative in each bracket. Resolving against an
inventory allows 8,000,000 wildcard comparisons per list. A wildcard used
for placement must match. Each selected name must still be authorized.

Control commands require `--glob` for wildcard targeting. Accounting
changes, HTTP changes to existing jobs and nodes, and `DownNodes` have
no wildcard mode. Use explicit IDs to restore a selected cancellation.
Array task selectors keep their own numeric grammar including strides.
Scope paths, identity credentials, ranks, feature expressions, paths and
generic resource counts retain their own syntax.

## Additions

The optional [node qualification policy](soak.md) adds `SOAK` and `QUARANTINE`
to node administration and display. `RESUME` cannot bypass a pending or failed soak.

What Slurm does not have. Without these options, and without `PURR_SCOPE` and `PURR_AGENT`
in the environment, the commands behave as described above; see [agent mode](agents.md). The
options are only known by their full names, so that abbreviations mean what they mean in Slurm.

| Option of `sbatch` | Meaning |
|---|---|
| `--key KEY` | Names the submission: the same key of the same user is answered with the same job |
| `--bundle` | Keeps the script and environment with the record, for [`purr rerun`](commands.md#purr-rerun) |
| `--label NAME=VALUE` | Recorded with the job; may be given several times |
| `--throwaway` | What the job writes in its working directory is gone when it ends |
| `--indexed-logs` | Enable [indexed rank logs](commands.md#search-the-output-of-individual-ranks) for the script's `srun` steps. The option also works directly on `srun`. |
| `--scope NAME` | Submits into this scope, below that of `PURR_SCOPE` |

`squeue`, `sacct` and `purr events` take `--scope NAME`, and `scontrol show job` shows
`Scope=`, `Key=` and `Labels=` of jobs that have them.

`purr undo` and `scancel --undo JOBID` take back a cancellation ([commands](commands.md#purr-undo)). `purr top` shows the
cluster on one screen ([commands](commands.md#purr-top)) and `purr stacks` where the processes of
a job stand ([commands](commands.md#purr-stacks)): commands of their own. At a terminal, and only
there, `sbatch` may add a note on standard error when the last runs of the same work used far less
than it asks for ([commands](commands.md#purr-fit)); `PURR_HINTS=0` switches it off.

| Added to `--dependency` | Meaning |
|---|---|
| `afterif:JOB:NAME.lt.VALUE` | After the job completed and what it recorded holds ([`purr outcome`](commands.md#purr-outcome)) |

`scontrol show job` shows what a job recorded as `Outcome=`, and `sacct --json` as `outcome`. The
processes on the first node of a job have `PURR_OUTCOME` in their environment, a file to write it
to.


With `PURR_ATTACHABLE=1` in the environment, `srun` does not hand its streams to the tasks, so
that `sattach` can join them.

## Supported in part

| What | What works, and what does not |
|---|---|
| [Processor reservations](cpu-specialization.md) | Site defaults, `--core-spec` and `--thread-spec` require verifiable topology and enforced cpusets. Kernel housekeeping and interrupt policy stay with the site. |
| [Batch identities](commands.md#submit-for-another-identity) | Local root can submit an untied batch job with explicit `--uid`, `--user` or `--gid`. Environment inheritance is restricted. |
| [Job notifications](job-mail.md) | Mail needs an explicit trusted site program. External delivery can fail or repeat. |
| [OCI bundles](oci.md) | The site can enable rootless CPU execution using private namespaces and read-only roots. Arbitrary hooks, host mounts, GPUs and PTYs are refused. |
| [Restart and export](commands.md#controlled-node-restarts) | Restart needs a site program and a new boot identity. [Export](commands.md#export-the-accepted-configuration) copies accepted declarations and state overrides into a timestamped file for an authorized local caller. |
| [Deadlines and flexible run times](placement.md#deadlines) | `--deadline` uses `--time-min` when given, otherwise the job's full effective limit. Both options apply to new allocations. Existing steps keep the allocation's limit. |
| [Tasks and CPUs per GPU](gpus.md#tasks-and-cpus-per-gpu) | `--ntasks-per-gpu` requires whole task groups and a fixed number of nodes. Job-wide GPU counts must divide evenly over those nodes. |
| [Per-node minima](commands.md#batch-directives-and-node-selection) | `--sockets-per-node`, `--cores-per-socket`, `--threads-per-core` and `--tmp` constrain each eligible node. Temporary disk selection uses configured space and does not reserve blocks. Thread counts are limited to 1 or 2. |
| [Physical socket placement](commands.md#physical-socket-placement) | `--ntasks-per-socket` caps ranks and `--gpus-per-socket` requires equal whole-device groups on measured packages. Allocation options are inherited by steps. Missing evidence, unsupported sharing and conflicting bindings are refused. |
| [Live steps and readiness](commands.md#select-array-tasks-and-running-steps) | `squeue --steps` and `scontrol wait_job` use the node supervisors. Readiness requires every node to answer for the current attempt. Older supervisors may refuse the probe. |
| Accounts | `sacctmgr` adds, changes, deletes, shows, dumps and loads accounts, users, QOS, associations, coordinators, the own cluster, TRES and problems. [Age priority limits](design/accounts.md#limits-on-earning-age) apply to pending jobs with limits enforced. |
| [Preemption](preemption.md) | Partition tiers and authorized QOS can displace jobs by cancellation, requeue, or CPU-only `SUSPEND`/`GANG`. The first ordinary queue entry must pass a placement trial. Named reservations are protected. There is a limit of 256 candidate victims. |
| `sreport` | `cluster Utilization`, `UserUtilizationByAccount`, `AccountUtilizationByUser`, `job SizesByAccount`, `user TopUsage` and `reservation Utilization`; other reports are refused |
| [GPU bindings](gpus.md#binding-tasks-to-gpus-cpus-and-memory) | `--gpu-bind` and `--tres-bind=gres/gpu:...` take `closest`, `single:N`, `per_task:N`, maps, masks and `none`. Each rank gets its own device visibility. The job remains the device access boundary. Other TRES bindings have no effect. |
| [CPU and memory bindings](gpus.md#binding-tasks-to-gpus-cpus-and-memory) | Steps bind automatically when tasks fit their cores or threads exactly. `--cpu-bind` supports cores, threads, sockets, NUMA domains, CPU and domain maps and masks, and `none`. A CPU map outside the job retains the warning and unbound fallback. Unavailable domains fail. `--mem-bind` supports `none`, `local`, `rank`, maps, masks and `prefer` on Linux with NUMA memory policies. |
| `TaskProlog`, `TaskEpilog`, and `--task-prolog` and `--task-epilog` of `srun` | They run around each task, with `export`, `unset` and `print`; the epilogs of a step once all its tasks are over, that of `srun` first, each for at most five seconds. Those of `srun` must be fully qualified paths. |
| `--relative`, `--nodelist`, `--exclude` of a step | The nodes are chosen from those of the job, as Slurm chooses them; the job's number of nodes still holds, as `SLURM_JOB_NUM_NODES` tells it, unless `-N` says otherwise. `--no-allocate` is refused. |
| [Private temporary directories](configuration.md#private-temporary-storage) | The tmpfs namespace plugin supports global `BasePath`, `AutoBasePath` and `Dirs` in `job_container.conf`. A job's tasks share an in-memory `/tmp`, optionally with private `/dev/shm` and `/var/tmp`. Node-specific rules and namespace scripts are refused. |
| `HealthCheckProgram` | Runs when the node joins and every `HealthCheckInterval` after that, in any state of the node, and is ended after a minute. Without a positive interval periodic checks are disabled. A requested restart can still require a startup check. |
| `job_submit`, `cli_filter` | [External programs](plugins.md) can apply site rules to submissions and changes, set defaults and add options. A [separately built Lua 5.4 helper](../packaging/lua/README.md) supports the documented subset of script callbacks. |
| MIG | `gres.conf` names each slice with `MultipleFiles`, and `slurmd -G` prints the lines. A job opens only what its slices need, and `CUDA_VISIBLE_DEVICES` names them by UUID. There are no compute times and no guests beside an owner. Built from NVIDIA's documentation and tested with made-up answers: it has not run on a divided card. |
| MPI | `srun` connects the ranks with PMI-1, PMI-2 and PMIx, see [MPI programs](mpi.md), and `packaging/pmi` builds clean-room `libpmi.so` and `libpmi2.so` C ABI shims for legacy PMI-1/PMI-2 binaries (qualified across Open MPI, MPICH and MVAPICH2 on Debian 12, Ubuntu 26.04 and Rocky Linux 9). Spawning, connecting jobs, groups of processes (MPI sessions) and, with PMIx, publishing names are refused. `cray_shasta` is not offered; as `MpiDefault` it gives a warning and no PMI, where Slurm would load the plugin. Of `MpiParams` only `disable_slurm_hydra_bootstrap` is read. A node without libpmix refuses the step, not `srun` before it asks. |
| `sstat` | Live requests read `/proc` and the available step figures. `sacct` includes [resource counters](commands.md#resource-counters-in-sacct) for completed steps, including cgroup throttling, memory, OOM, Linux RAPL CPU package energy (`ConsumedEnergyRaw`, `ConsumedEnergy`), and measured GPU usage/energy (`GPUEnergyMJ`). A whole device reports exclusive energy intervals when no external process shares the card. Host CPU frequency is unavailable. |
| `sattach` | `--layout`, `-l`, the three filters and `--pty`. Whoever joins sees the last 4 KB that the tasks wrote, and what follows. What it does not read in time is left out for it, with a warning, and the step goes on. At most 16 join one step. |
| `sbcast`, `srun --bcast` | Files go over the encrypted connections of the cluster in configurable K-ary waves (`--treewidth=N|off`, `TreeWidth`, `BcastParameters`) with pure-safe-Rust LZ4 block compression (`--compress[=lz4|none]`) and automatic incompressible raw fallback. `BcastExclude` in `slurm.conf` and `--exclude` / `--bcast-exclude` control shared-library exclusions (defaulting to `/lib`, `/usr/lib`, `/lib64` and `/usr/lib64`). What `srun --bcast` sends is removed when the job ends. |
| `slurmrestd` | The [paths of v0.0.41 to v0.0.46](rest.md#paths) for ping, diag, jobs, nodes, partitions, topology, reservations, licences, shares and reconfigure, OpenAPI v0.0.41/v3 schema discovery, JSON and YAML (`Accept: application/x-yaml`, `Content-Type: application/x-yaml`, `--yaml`), native RFC 8446 TLS 1.3 (`TLS_AES_256_GCM_SHA384` + `TLS_CHACHA20_POLY1305_SHA256`, `rsa_pss_rsae_sha256` + `Ed25519`, `--tls-cert`, `--tls-key`, and `--tls-ca-client` mTLS), and `slurmdb` reads plus `POST`/`DELETE` mutations on `accounts`, `users`, `qos` and `associations`. Heterogeneous job groups (`:` and `#SBATCH hetjob`) are supported on `sbatch`, `salloc` and `srun`, and live `scontrol update JobId=... NumNodes=...` resizes pending and running allocations. |
| `pam_slurm_adopt` | `purr adopt` by `pam_exec`; no namespaces of jobs to join during SSH adoption (interactive X11 forwarding is provided end-to-end through `srun --x11`). |
| `srun --x11` | End-to-end `srun --x11[=first|last|all]` step-protocol stream multiplexing with a rootless per-job proxy-cookie Unix/TCP X11 display relay (`0700` socket directory + `SO_PEERCRED` owner-UID verification + deferred local X11 connect). The caller's real `~/.Xauthority` cookie never touches compute-node disk and all channels and sockets are torn down on step exit. |
| SPANK plugins | Live `plugstack.conf` (`required`/`optional`) and `--spank-*` CLI/`#SBATCH` options driving the out-of-process 5-phase (`init`, `user_init`, `task_init_priv`, `task_init`, `task_exit`) JSON-over-stdio plugin bridge in `purr-node` shepherd with sanitized environment variables, bounded per-hook timeout, and `SIGKILL` fault isolation. Binary C `spank.h` `.so` libraries are not loaded into the daemon. |
| Burst buffers, power saving, dynamic nodes, remote licences & WCKeys | Format-7 WAL-durable `EcosystemCoordinator` wiring `--bb`/`--bbf` (`BurstBufferBook` with `StageOutFailed` teardown fencing and `scontrol show bbstat|burstbuffer`), `PowerSaveBook` (`scontrol show power`), `dynamic_nodes` registration/drain lifecycle, `RemoteLicenseBook` (`sacctmgr` remote `resource` with outage floors), and `--wckey` (`WckeyBook` across `squeue`, `sacct` and `sreport` wckey reports). |

## Not supported

Reported by `purr check` or by the command that is asked for it:

- Slurm's binary C shared libraries (`libslurm.so` and in-process `dlopen` C SPANK `.so` plugins; use the out-of-process JSON SPANK bridge, OpenAPI v0.0.41 REST endpoints, or the Rust and Python SDKs) and GTK `sview` (use `purr top`)
- Slurm's heterogeneous and federation wire protocols (Purr provides [native groups](groups.md), [site routing](federation.md), and its own authenticated HA / `ReadReplica` replication)
- identity switches on interactive launches and unrestricted OCI runtime specifications
- cgroup v1
- `--cluster-constraint`
