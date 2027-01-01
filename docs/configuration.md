# Configuration

Choose one file with [schema 1](#one-toml-file) for strict validation or keep
the existing configuration files. The selected file is the same for startup,
`purr check` and `scontrol reconfigure`.

## One TOML file

Name a file ending in `.toml` with `--config` or `SLURM_CONF`. For example,
`purr check --config site.toml` validates the following two-node site.

```toml
schema = 1

[cluster]
ClusterName = "lab"
SlurmctldHost = "head"
SelectTypeParameters = "CR_Core_Memory"
GresTypes = ["gpu", "shard"]
TopologyPlugin = "topology/tree"

[purr]
KeyFile = "cluster.key"

[[nodes]]
NodeName = "n[1-2]"
CPUs = 32
Sockets = 1
CoresPerSocket = 16
ThreadsPerCore = 2
RealMemory = 48000
MemSpecLimit = 2000
Gres = ["gpu:1", "shard:96"]

[[gres]]
Name = "gpu"
File = "/dev/nvidia0"

[[topology]]
SwitchName = "leaf"
Nodes = ["n1", "n2"]

[[partitions]]
PartitionName = "main"
Nodes = "ALL"
Default = true
DefMemPerCPU = 1000
MaxTime = "3-00:00:00"

[cgroup]
ConstrainCores = true
ConstrainRAMSpace = true
ConstrainDevices = true
```

Each machine needs the same document and a securely provisioned key. Keep the
existing permissions on key files. Referenced keys, scripts and devices remain
external resources. The loader reads no sibling configuration, `Include` or
`plugstack.conf`. A failed parse never falls back to another format. The limit
is 16 MiB of UTF-8. Set `SLURM_CONF` on clients to use MPI defaults from the
same document.

| Table | Contents |
|---|---|
| `[cluster]` | Global settings, including a cluster name and controller host |
| `[[nodes]]`, `[[partitions]]` | One or more rows identified by `NodeName` and `PartitionName` |
| `[[node_sets]]`, `[[down]]` | Optional `NodeSet` and `DownNodes` declarations |
| `[[gres]]` | Device bindings by `Name`, optionally restricted by `NodeName`. Give `AutoDetect` its own table |
| `[[topology]]` | One `SwitchName`, `BlockName` or `BlockSizes` declaration per table |
| `[cgroup]`, `[container]` | Enforcement and private temporary directories |
| `[purr]` | Scalar settings from purr.conf |
| `[[sharing]]`, `[[budgets]]`, `[[peers]]`, `[[plugins]]` | Rows identified by `Partition`, `Budget`, `PeerCluster` and `Plugin` |
| `[[credits]]`, `[[soak]]`, `[[federation]]` | One policy of each kind, identified by `Credits`, `Soak` and `Federation` |
| `[[tenants]]`, `[[hardware_profiles]]` | Rows identified by `Tenant` and `HardwareProfile` on distinct exclusive partitions |
| `[[gpu_scrubs]]` | [Whole-device clearance](gpu-scrub.md) identified by `GpuScrub` on a dedicated exclusive partition |

Table names are lowercase. Use the setting names documented below, one value
per key regardless of capitalization. Put boolean switches in TOML booleans,
CPU layout and memory counts in integers, host lists and durations in strings.
List settings such as `Nodes`, `Gres`, `GresTypes`, `Dirs` and `Hooks` also
take nonempty arrays of strings. Each row stands on its own. Write out the
settings that previously came from `DEFAULT` rows. Each plugin row supports
one `Option` with its optional `Help` and `Value`.

An ignored or unknown setting is an error. The declared CPU count must match
the hardware-thread layout, and reserved memory must leave positive capacity.
The loader rejects duplicate names and device paths, mismatched resource types,
uncovered topology nodes, dangling references, contradictory partition limits,
incompatible sharing rules and impossible budget floors. A device declaration
without an explicit binding uses the usual GPU numbering. Static checks cannot
tell whether a device, executable or host is present at runtime. A failed reload
keeps the active configuration. Fix validation errors and retry the reload.

## Compatibility files

purr reads the files that Slurm reads, and one more for what Slurm has no word for. All of them lie
in the same directory: that of the file named by `--config` or `SLURM_CONF`, otherwise
`/etc/slurm`. A host that belongs to no cluster, such as [a laptop](installation.md#a-laptop), has
only a `purr.conf` with `PeerCluster` lines: `--config` or `SLURM_CONF` may name it, and without
either `purr login` takes the first of `/etc/slurm/slurm.conf`, `/etc/purr/purr.conf` and
`~/.config/purr/purr.conf` (or below `$XDG_CONFIG_HOME`) that there is.

| File | What is in it |
|---|---|
| `slurm.conf` | Hosts, nodes, partitions, limits. Without it the machine is a cluster of its own |
| `gres.conf` | GPUs and other countable things |
| `topology.conf` | Switches or blocks for [placement](placement.md#switches-and-blocks) |
| `cgroup.conf` | Which limits are enforced. With a `slurm.conf`, memory, cores and devices are only counted unless this file says `Constrain...=yes` |
| `job_container.conf` | Optional paths for [private temporary storage](#private-temporary-storage) |
| `purr.conf` | What only purr knows. Everything in it is optional |

```bash
purr check                    # reads them all and says what is not honoured, and what that means
scontrol reconfigure          # the running daemons read them again
```

A file with a mistake is refused as a whole, and the daemon goes on with what it had. Ports,
directories and keys are only read when a daemon starts, everything else at once.

## Examples

**A workstation with one GPU** that several people or programs share. A job may take the whole
card, or some of its 96 shares:

```
# /etc/slurm/slurm.conf
ClusterName=desk
SlurmctldHost=localhost
SelectType=select/cons_tres
SelectTypeParameters=CR_Core_Memory
GresTypes=gpu,shard
NodeName=desk CPUs=32 CoresPerSocket=16 ThreadsPerCore=2 RealMemory=48000 Gres=gpu:1,shard:96
PartitionName=main Nodes=ALL Default=YES DefMemPerCPU=1000 MaxTime=3-00:00:00

# /etc/slurm/gres.conf
Name=gpu File=/dev/nvidia0
Name=shard Count=96 File=/dev/nvidia0

# /etc/slurm/cgroup.conf
ConstrainCores=yes
ConstrainRAMSpace=yes
ConstrainDevices=yes
```

`slurmd -C` prints the line of the machine it runs on, and `slurmd -G` what it knows about the GPUs.

**A few GPU nodes** where low priority work fills whatever the others leave idle:

```
# /etc/slurm/slurm.conf
ClusterName=lab
SlurmctldHost=head
GresTypes=gpu
NodeName=n[1-8] CPUs=128 CoresPerSocket=64 ThreadsPerCore=2 RealMemory=500000 Gres=gpu:8
PartitionName=train Nodes=n[1-8] Default=YES MaxTime=7-00:00:00
PartitionName=notebooks Nodes=n[1-2] MaxTime=12:00:00
PartitionName=sweep Nodes=n[1-8] MaxTime=1-00:00:00

# /etc/slurm/cgroup.conf
ConstrainCores=yes
ConstrainRAMSpace=yes
ConstrainDevices=yes

# /etc/slurm/purr.conf
KeyFile=/etc/purr/cluster.key
Partition=sweep      Spare=yes GraceTime=60
Partition=notebooks  Lend=yes  IdleGpuWarn=30m  IdleGpuEnd=2h
```

[Keeping GPUs busy](gpus.md) explains the last two lines.

## Shared resource limits

The optional [`Credits` line](credits.md) sets the per-user allowance, CPU
and GPU prices and cheaper UTC hours for internal scheduling credits.

On a partition with GPU shares, [`GpuPairing=yes`](gpu-pairing.md) uses
measured activity to rank feasible placements.

Use [`Budget` in purr.conf](placement.md#shared-power-and-bandwidth-budgets) to reserve
power, storage bandwidth and network bandwidth across overlapping partitions.
See [preemption](preemption.md) to configure partition or QOS policy and the
grace interval for a job that has to save its work.

## Private temporary storage

Set `PrivateTmp=yes` in `purr.conf` for a private `/tmp` and `/dev/shm` for each job on
each node. It is off by default. A site can also enable this with
`NamespaceType=namespace/tmpfs` or the older `JobContainerType=job_container/tmpfs`
in `slurm.conf`.

```
# slurm.conf
NamespaceType=namespace/tmpfs
PrologFlags=Contain

# job_container.conf (optional)
BasePath=/var/lib/purr/job-tmp
AutoBasePath=yes
Dirs=/tmp,/dev/shm,/var/tmp
```

The first task on a node creates a mount namespace. Its batch script, `srun` steps and
task hooks share the private directories. Other jobs, including those of the same user,
get separate mounts. `TMPDIR`, `TMP` and `TEMP` point to `/tmp`. A file opened by the
node for standard output under `/tmp` is private too. Save output you want to keep
outside these directories. With `--throwaway`, standard streams are opened before
the separate overlay on the working directory.

The directories are owned by the job's user, mode 0700. They share one in-memory
filesystem with a size limit equal to the node's memory allocation for the job, or
the kernel tmpfs default if no memory limit was specified. Use `ConstrainRAMSpace=yes`
for memory accounting and enforcement across processes and their files. When the last
process and namespace reference are gone, the kernel releases the contents.

The temporary filesystem is built at `BasePath` inside the namespace. The underlying
directory stays empty of job files. By default the node uses its run directory in the
spool. A configured base must be an absolute path outside the private directories,
with no symlinks and no group or world write access along the path. `AutoBasePath=yes`
creates missing directories. Keep the daemon's sockets and spool outside the private
mounts. The node fails the launch if it cannot provide the mounts. An unprivileged
daemon needs permission to create a Linux user namespace.

`Dirs` must include `/tmp` and may also name `/dev/shm` and `/var/tmp`. Only global
settings are supported. Node-specific rules, path substitutions, shared mount
propagation, and namespace setup scripts are rejected. This isolates the selected
temporary directories. The rest of the filesystem and the node's administrative
prolog and epilog retain their ordinary access.

## Accounts and fair share

Accounts need no database. The settings go into `slurm.conf`, the accounts, users and QOS are made
with `sacctmgr` as root or as the user of the controller:

```
# /etc/slurm/slurm.conf
AccountingStorageEnforce=associations,limits,qos
PriorityType=priority/multifactor
PriorityWeightFairshare=10000
PriorityWeightAge=1000
PriorityWeightQOS=1000
PriorityDecayHalfLife=7-0
```

```console
$ sacctmgr -i add account sci description=research
$ sacctmgr -i add user alice account=sci
$ sacctmgr -i modify account sci set grptres=cpu=256 maxjobs=20
$ sacctmgr -i add qos high priority=1000 maxtresperuser=cpu=64
$ sacctmgr -i modify user alice set qos+=high
$ sbatch --qos=high train.sh
$ sshare -a
```

Jobs of users without an association are refused once `associations` is enforced. Those who keep
accounts in Slurm carry them over with `sacctmgr dump` there and `sacctmgr load` here. The
[design](design/accounts.md) says how limits and fair share work.

To limit the number of jobs earning age priority, set
`AccountingStorageEnforce=associations,limits` and choose a positive
`PriorityWeightAge`. For example, on an existing account and QOS, use

```sh
sacctmgr -i modify account sci set GrpJobsAccrue=30 MaxJobsAccrue=4
sacctmgr -i modify qos normal set MaxJobsAccruePA=20 MaxJobsAccruePU=3
scontrol show assoc_mgr flags=Assoc,QOS
```

See [age priority limits](design/accounts.md#limits-on-earning-age) for
the treatment of held jobs, existing limits and `ACCRUE_ALWAYS`.

## purr.conf

Durations are written like `30s`, `5m`, `2h` or `00:05:00`. A number alone means seconds for
`SampleInterval`, `UndoWindow` and `GraceTime`, and minutes for the others. For `UndoWindow` use
seconds or units such as `1m15s`. Clock notation and unlimited values are refused. A relative
`KeyFile` is meant from the directory of this file.

| Setting | Meaning | Without it |
|---|---|---|
| `KeyFile=/path` | The key that the hosts of this cluster share | No connections from other hosts |
| `PeerCluster=name Controller=host[:port] KeyFile=/path` | Another cluster that may be used from here, and may use this one | None |
| [`Federation=name Home=cluster Sites=a,b KeyFile=/path`](federation.md) | A common batch queue across trusted peer clusters with a controller-only dispatch key | None |
| [`CommitMode=disk`, `crash` or `fast`](operations.md#what-an-answer-waits-for) | What the controller waits for before it answers and starts jobs. Changing it requires a controller restart. | `disk` |
| `KeepHistory=6months` | How long the records of finished jobs are kept, in `hours`, `days` or `months`, and with them what `--bundle` keeps | For ever |
| `TracePhases=yes` | Record [attempt timings and provenance](phase-tracing.md) and set the application trace parent. The exporter is a separate command. | No |
| `RequireTenant=yes` | Require [tenant execution](tenant-isolation.md#configuration) on every partition and restrict nonoperator job views to the owner. Changing it requires a controller restart. | No |
| `SlowLaunchMs`, `SlowFenceMs`, `SlowClockMHz` | [Live delay warnings](phase-tracing.md#live-warnings) for node startup, PMI fences and busy devices with low clock speed | 0 each |
| `LaunchTree=4` | Relay common allocation data and eligible owner cancellations through at most this many children per node. Use 1–16 or 0 for direct delivery. See [launch forwarding](operations.md#launch-forwarding) and [cancellation forwarding](operations.md#cancellation-forwarding). | 0 |
| `UndoWindow=30s` | Allow [undo](design/undo.md#how-long) strictly before 30 seconds have elapsed since cancellation. Set `0` to disable it. | Allow undo while the controller retains the job, with at least a minute of retention |
| `SampleInterval=10s` | How often it is looked at what a job uses | `JobAcctGatherFrequency`, or 30 |
| `Soak=yes Fabric=ib0 Sensor=/sys/class/thermal/thermal_zone0/temp` | Require [node qualification and runtime health checks](soak.md) | Off |
| `HardwareProfile=name Partition=...` | [Power limits and allocation-time hardware changes](hardware-profiles.md) in an exclusive partition | Off |
| `EnforceShards=yes` | A job that uses more GPU memory than its shards stand for is ended | Shards are only counted, as in Slurm |
| `PrivateTmp=yes` | Give each job [private temporary directories](#private-temporary-storage) on every node | Use the host's directories |
| `Tenant=name Partition=...` | [Isolate workload identities and networking](tenant-isolation.md). Scoped tokens then require protected partitions. | Off |
| `GpuMeter=/path` | A program that says what the GPUs are doing, instead of the built-in one | Built in for NVIDIA and AMD |
| `GpuScrub=PARTITION Program=/path Verify=/path` | [Require complete GPU erasure and readback](gpu-scrub.md) before and after allocations. Changes require offline enrollment. | Off |
| `Partition=eval GpuPacking=mig GpuWorkload=eval` | A dedicated [managed GPU pool](gpu-pools.md) with existing MIG instances. `GpuPacking=mps` also requires the service UID, broker, capacity and pipe settings. | Disabled |
| `Plugin=name Program=/path Hooks=submit` | A [site program](plugins.md) for submissions, updates, commands or the lifecycle of jobs, steps and tasks | None |
| `Plugin=limits Wasm=/site/check.wasm Hooks=submit,modify` | An [isolated policy](policy.md) with integer-only inputs. Use a separate `Hooks=filter` module to restrict candidate nodes. | None |
| `Plugin=sink Socket=/run/site/account Hooks=account` | A dedicated local [accounting listener](policy.md#local-rpc). A separate `submit,modify` socket may validate requests. | None |
| `SpareBelow=20` | Percent of a GPU that its owners may be using while a guest computes; with 100 guests never stop | 20 |
| `SpareMargin=4G` | GPU memory that stays free on a card where memory is lent | 4G |
| `LendAfter=5m` | How long a job has to run before what it does not use is lent | 5m |

After `Partition=name[,name...]`, on the same line:

| Setting | Meaning |
|---|---|
| `Spare=yes` | Jobs here run on what others leave idle, and give way to them |
| `GraceTime=30` | Seconds that such a job has to leave |
| `Lend=yes` | What jobs here hold but do not use can be used by jobs of spare partitions |
| `IdleGpuWarn=30m`, `IdleGpuEnd=2h` | Warn, and end, a job whose GPUs have done nothing for this long |
| `RequireScope=yes` | Only jobs that belong to a [scope](agents.md) are accepted |

## slurm.conf

Use [`purr init`](installation.md#check-a-host-and-prepare-configuration) for a
starter file. `purr check --config PATH` reports unsupported settings.

For normal cancellation the node waits for the longer of `KillWait` and
`ShepherdGraceFloor` before forcing cleanup. The floor defaults to five seconds.
It accepts values from zero through 60 seconds, including `250ms`. Lowering the
floor alone has no effect when `KillWait` is longer.

Set `ScronParameters=enable` to allow recurring jobs with `scrontab`.
The default timezone is UTC. In a user's schedule, `CRON_TZ=America/New_York`
sets the zone for later entries and `CRON_TZ=` restores UTC. See
[time changes and migration](migration-from-slurm.md#settings-to-check).

By default only operators can use [`scontrol top`](slurm-commands.md#reorder-pending-jobs).
Add [`enable_user_top`](https://slurm.schedmd.com/slurm.conf.html#OPT_enable_user_top)
to `SchedulerParameters` to allow owners to reorder their pending work.
The flag takes no value. For example, `SchedulerParameters=bf_max_job_test=100,enable_user_top`
keeps the backfill depth and enables owner reordering. Remove the flag to
return to operator-only access. `scontrol show config` displays the setting.

Memory quantities such as `RealMemory`, `MemSpecLimit`, `TmpDisk` and
`DefMemPerCPU` accept binary units such as `1.5GiB`. Second-valued
settings such as `MinJobAge` and `KillWait` also accept durations such as
`1m30s`. The original bare units stay in force. History retention keeps
its separate month, day and hour syntax to avoid ambiguous expiry.

Explicit durations also work for `OverTimeLimit` (bare minutes),
`JobAcctGatherFrequency=task=1m30s`, `SchedulerParameters=max_switch_wait=2m`
and `AuthAltParameters=max_token_lifespan=1.5h` (bare seconds).
`OverTimeLimit=0s` gives no extra time. Use `UNLIMITED` for no cap.

`NodeSet` and partition `Nodes`, `gres.conf` node selectors, topology
nodes and switches, `purr.conf` sharing partitions and budget partitions
can match the declared inventory with `*` and `?`. For instance,
`NodeSet=warm Nodes=r[1,3]gpu*` includes the matching GPU nodes in
racks 1 and 3. Reconfiguration resolves the names afresh. Matching
nothing is an error. A budget rejects overlapping selectors that name
the same partition twice. Node and partition declarations need concrete
names, and `DownNodes` requires explicit names or ranges.

These settings do what they do in Slurm. What `purr check` does not mention is either in this list
or asks for what happens anyway.

| About | Settings |
|---|---|
| The cluster | `Include`, `ClusterName`, `SlurmctldHost` (or `ControlMachine` and `ControlAddr`), `SlurmctldPort`, `SlurmdPort`, `SlurmUser`, `StateSaveLocation`, `SlurmdSpoolDir`, `SlurmctldLogFile` |
| Nodes | `NodeName`, `NodeHostname`, `NodeAddr`, `Port`, `CPUs`, `Boards`, `Sockets`, `CoresPerSocket`, `ThreadsPerCore`, `RealMemory`, `MemSpecLimit`, `TmpDisk`, `Weight`, `Features`, `Gres`, `State`, `Reason`; `DownNodes`, `NodeSet` |
| Partitions | `PartitionName`, `Nodes`, `Default`, `State`, `DefaultTime`, `MaxTime`, `MinNodes`, `MaxNodes`, `DefMemPerCPU` and its relatives, `PriorityTier`, `PriorityJobFactor`, `OverSubscribe=EXCLUSIVE`, `AllowGroups`, `Hidden`, `RootOnly`, `ReqResv`, `AllowAccounts`, `DenyAccounts`, `AllowQos`, `DenyQos`, `QOS`, `TRESBillingWeights` |
| Jobs | `FirstJobId`, `MaxJobCount`, `MaxArraySize`, `MinJobAge`, `KillWait`, `OverTimeLimit`, `JobRequeue`, `MaxBatchRequeue`, [`RequeueExit`, `RequeueExitHold`](#retrying-a-batch-script), `EnforcePartLimits`, `DefMemPerCPU` and its relatives |
| Placement | `TopologyPlugin` (`topology/flat`, `topology/tree`, `topology/block`), `TopologyParam=TopoOptional`, `SchedulerParameters=max_switch_wait`, `LLN` |
| Scheduling | `SelectTypeParameters` (cores or threads, with or without memory), `SchedulerParameters` (`bf_max_job_test`, `kill_invalid_depend`, `bf_licenses`, `allow_zero_lic`), `Licenses` (see [placement](placement.md#licences)), `PriorityType`, `PriorityWeightAge`, `PriorityWeightJobSize`, `PriorityWeightPartition`, `PriorityMaxAge`, `PriorityFavorSmall`, `DependencyParameters` |
| Accounts and fair share | `AccountingStorageEnforce` (`associations`, `limits`, `qos`, `safe`), `PriorityWeightFairshare`, `PriorityWeightQOS`, `PriorityWeightAssoc`, `PriorityWeightTRES`, `PriorityDecayHalfLife`, `PriorityUsageResetPeriod`, `PriorityCalcPeriod`, `PriorityFlags` (`ACCRUE_ALWAYS`, `NO_FAIR_TREE`, `MAX_TRES`, `SMALL_RELATIVE_TO_TIME`, `NO_NORMAL_*`), `FairShareDampeningFactor` |
| Nodes that fail | `SlurmdTimeout`, `ReturnToService`, `HealthCheckProgram`, `HealthCheckInterval`, `HealthCheckNodeState`, `UnkillableStepTimeout` |
| Private temporary directories | `NamespaceType=namespace/tmpfs`, `JobContainerType=job_container/tmpfs` |
| Programs around jobs | `Prolog`, `Epilog`, `PrologSlurmctld`, `EpilogSlurmctld`, `TaskProlog`, `TaskEpilog` |
| MPI programs | `MpiDefault` (`none`, `pmi2`, `pmix`), `MpiParams` (`disable_slurm_hydra_bootstrap`); see [MPI programs](mpi.md) |
| Measuring | `JobAcctGatherFrequency`, `GresTypes` |
| Tokens | `AuthAltTypes=auth/jwt`, `AuthAltParameters`: `jwt_key` (default `<StateSaveLocation>/jwt_hs256.key`; 32 to 4096 bytes, root's or `SlurmUser`'s, not readable by others), `disable_token_creation`, `max_token_lifespan`. See [access](design/access.md) |

In `gres.conf`: `NodeName`, `Name`, `Type`, `File`, `MultipleFiles`, `Count`, `AutoDetect`,
`Flags=CountOnly`. In `cgroup.conf`: `ConstrainCores`, `ConstrainRAMSpace`, `ConstrainSwapSpace`,
`ConstrainDevices`, `AllowedRAMSpace`, `AllowedSwapSpace`.

### Retrying a batch script

To repeat an attempt after a transient failure, add exit codes to `slurm.conf`.

```ini
JobRequeue=1
RequeueExit=40-42,75
RequeueExitHold=43-44
MaxBatchRequeue=2
```

In this example a script that exits with 41 starts again under the same job ID. It can
read `SLURM_RESTART_COUNT` on each restart. With 43 it waits in `SPECIAL_EXIT` (`SE`)
until its owner or an administrator runs `scontrol release JOB`. See these jobs with
`squeue -t SE`. An existing administrator hold keeps its stricter release rule.

Both lists default to empty. They accept comma-separated decimal codes from 0 through
255 and inclusive ranges. If a code occurs in both lists, the hold takes precedence.
Listing 0 explicitly repeats even a successful script. `--no-requeue` and `--requeue`
override the `JobRequeue` default. The controller uses the current settings when the
last node reports. Only a normal exit of the batch script counts. Signals, timeouts,
failed launches, interactive commands and individual steps do not match these lists.
Cancellation or the end of a scope takes precedence over an exit retry.

A node that could not start a job can trigger a launch retry even with
`--no-requeue`. A recorded step, or losing the script host after another
node reported a launch failure, rules out this exception. A failed hardware
or tenant cleanup can follow visible effects. It leaves the node unavailable
and ends the attempt without an automatic retry. An explicit requeue is a
new request. Inspect the script's external effects before issuing one.

`MaxBatchRequeue=2` allows two consecutive automatic restarts after the original run.
Failed node launches, lost nodes and `RequeueExit` share this counter. Another matching
failure puts the job on administrator hold with reason `JobHoldMaxRequeue`. A release
resets the counter. The default is five retries. Zero requires release at the first
retry. The controller recovers holds and counters after restart.

Each attempt is charged and has its own record in `sacct -D`. A retry must still fit
the account and scope rules, including the remaining scope budget. Otherwise the script's
result stands. Dependencies see the final result. Use `--open-mode=append` if all attempts
should write to the same output file without truncating it.
