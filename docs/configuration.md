# Configuration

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
| `cgroup.conf` | Which limits are enforced. With a `slurm.conf`, memory, cores and devices are only counted unless this file says `Constrain...=yes` |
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

## purr.conf

Durations are written like `30s`, `5m`, `2h` or `00:05:00`. A number alone means seconds for
`SampleInterval` and `GraceTime`, and minutes for the others. A relative `KeyFile` is meant from the
directory of this file.

| Setting | Meaning | Without it |
|---|---|---|
| `KeyFile=/path` | The key that the hosts of this cluster share | No connections from other hosts |
| `PeerCluster=name Controller=host[:port] KeyFile=/path` | Another cluster that may be used from here, and may use this one | None |
| `KeepHistory=6months` | How long the records of finished jobs are kept, in `hours`, `days` or `months` | For ever |
| `SampleInterval=10s` | How often it is looked at what a job uses | `JobAcctGatherFrequency`, or 30 |
| `EnforceShards=yes` | A job that uses more GPU memory than its shards stand for is ended | Shards are only counted, as in Slurm |
| `GpuMeter=/path` | A program that says what the GPUs are doing, instead of the built-in one | Built in for NVIDIA and AMD |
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

These settings do what they do in Slurm. What `purr check` does not mention is either in this list
or asks for what happens anyway.

| About | Settings |
|---|---|
| The cluster | `Include`, `ClusterName`, `SlurmctldHost` (or `ControlMachine` and `ControlAddr`), `SlurmctldPort`, `SlurmdPort`, `SlurmUser`, `StateSaveLocation`, `SlurmdSpoolDir`, `SlurmctldLogFile` |
| Nodes | `NodeName`, `NodeHostname`, `NodeAddr`, `Port`, `CPUs`, `Boards`, `Sockets`, `CoresPerSocket`, `ThreadsPerCore`, `RealMemory`, `MemSpecLimit`, `TmpDisk`, `Weight`, `Features`, `Gres`, `State`, `Reason`; `DownNodes`, `NodeSet` |
| Partitions | `PartitionName`, `Nodes`, `Default`, `State`, `DefaultTime`, `MaxTime`, `MinNodes`, `MaxNodes`, `DefMemPerCPU` and its relatives, `PriorityTier`, `PriorityJobFactor`, `OverSubscribe=EXCLUSIVE`, `AllowGroups`, `Hidden`, `RootOnly`, `ReqResv`, `AllowAccounts`, `DenyAccounts`, `AllowQos`, `DenyQos`, `QOS`, `TRESBillingWeights` |
| Jobs | `FirstJobId`, `MaxJobCount`, `MaxArraySize`, `MinJobAge`, `KillWait`, `OverTimeLimit`, `JobRequeue`, `MaxBatchRequeue`, `EnforcePartLimits`, `DefMemPerCPU` and its relatives |
| Scheduling | `SelectTypeParameters` (cores or threads, with or without memory), `SchedulerParameters` (`bf_max_job_test`, `kill_invalid_depend`), `PriorityType`, `PriorityWeightAge`, `PriorityWeightJobSize`, `PriorityWeightPartition`, `PriorityMaxAge`, `PriorityFavorSmall`, `DependencyParameters` |
| Accounts and fair share | `AccountingStorageEnforce` (`associations`, `limits`, `qos`, `safe`), `PriorityWeightFairshare`, `PriorityWeightQOS`, `PriorityWeightAssoc`, `PriorityWeightTRES`, `PriorityDecayHalfLife`, `PriorityUsageResetPeriod`, `PriorityCalcPeriod`, `PriorityFlags` (`ACCRUE_ALWAYS`, `NO_FAIR_TREE`, `MAX_TRES`, `SMALL_RELATIVE_TO_TIME`, `NO_NORMAL_*`), `FairShareDampeningFactor` |
| Nodes that fail | `SlurmdTimeout`, `ReturnToService`, `HealthCheckProgram`, `HealthCheckInterval`, `HealthCheckNodeState`, `UnkillableStepTimeout` |
| Programs around jobs | `Prolog`, `Epilog`, `PrologSlurmctld`, `EpilogSlurmctld`, `TaskProlog`, `TaskEpilog` |
| Measuring | `JobAcctGatherFrequency`, `GresTypes` |

In `gres.conf`: `NodeName`, `Name`, `Type`, `File`, `MultipleFiles`, `Count`, `AutoDetect`,
`Flags=CountOnly`. In `cgroup.conf`: `ConstrainCores`, `ConstrainRAMSpace`, `ConstrainSwapSpace`,
`ConstrainDevices`, `AllowedRAMSpace`, `AllowedSwapSpace`.
