# Placement

A job can request a start window, local resources, topology constraints and
capacity in a shared power or bandwidth domain. See [Compatibility](compatibility.md)
for differences from Slurm.

## Limits on distinct locations

Name each location with a node feature of the form
`domain.LAYER.LOCATION`. Use a unique location name within a layer, even
when the fabric repeats local switch numbers. These three nodes share a
rack and use two different leaf switches.

```ini
NodeName=n0 CPUs=8 Feature=domain.rack.a,domain.leaf.l1
NodeName=n[1-2] CPUs=8 Feature=domain.rack.a,domain.leaf.l2
```

```sh
sbatch -N2 --domains=rack:1,leaf:1 run.sh
sbatch -N8 --domains=nvlink:1 run.sh
sbatch -N64 --domains=leaf:2,spine:1 run.sh
```

Only the first request fits the example and it requires n1 and n2.
These bounds apply to a new allocation. They intersect the node list,
configured node minima, policy approvals and ordinary constraints.
Every selected node must carry exactly one location in each requested
layer. Missing or ambiguous features exclude that node. The same test
applies to forecasts and backfill. Layer and location names are 1–64
ASCII letters, digits, underscores or hyphens.

Use at most eight distinct layers with positive integer maxima. The
scheduler searches maximal allowed subsets in each layer. It refuses
an intersection that exceeds 4,096 choices or 1,048,576 candidate
references. Narrow the partition or node list to reduce the search.
These labels express a hard count. They neither measure link speed nor
reserve a physical path.

## CPU, GPU and RDMA locality

```bash
purr gpus --json
srun -n2 --gpus-per-task=1 --gpu-bind=per_task:1 --hca-bind=verbose,closest ./worker
purr run --cpus 4 --mem 12G --time 30m --gpu --hca-bind=closest -- ./worker
```

On registration a node resolves GPU device files to kernel PCI paths. Slices
of a GPU use their parent card's path. The scheduler maps those observations
back into the site's device order. A different CUDA ordinal or a reordered
device list does not change the physical location.

For each eligible whole-device set, the scheduler first considers current
slowdowns, enough free nearby cores and direct NVLink connectivity. It then
compares aggregate GPU-to-GPU and GPU-to-port route costs. Known locations,
NUMA locality and paths within a host-bridge branch come first. Known switch
counts and PCI tree distances distinguish otherwise similar routes. Remaining
ties use the existing link scores and try to leave well-connected devices for
the next job. The search grows a candidate from each possible starting GPU.
It uses exact distances for each observed pair, with no exhaustive search
guarantee for the global optimum. Sharing still packs a request onto a single
device with enough free units. If enough permitted cores are near both GPU
and port, core selection prefers that intersection.

The device scores also break ties between eligible GPU nodes after node
weight, switch or block rules, capacity and the other placement constraints.
For a multi-node offer the comparison uses the task count that fits there.
The final assignment is recomputed after tasks have been spread. Explicit
node selections and hard topology requirements continue to apply. The score
is a placement preference. It does not reserve a network port, set a link
rate or estimate the time an application will spend communicating.

### Reading the measurements

In `purr gpus --json`, `affinity` describes the most recent registration.
`pci_path` lists bridge and endpoint functions in order under `pci_root`.
`switch_upstream_ports` lists identified PCIe switches. The nearest observed
active adapter is under `nearest_hca`, with its verbs name and port, transport,
selection basis and available path evidence. Missing facts are omitted. The
number of observed ports can be zero when discovery is unavailable.

For two paths of lengths `a` and `b` sharing a prefix of length `c`, the
number of PCI tree edges is `a + b - 2c`. The switch calculation uses the
two paths of PCIe upstream switch ports and adds one for the last shared switch
when a common prefix exists. Two functions under the same switch traverse one
switch. A path through a second downstream switch traverses two. The same
physical endpoint has zero distance. Distinct root complexes have no invented
inter-socket edge count. Unreadable or partial PCIe capabilities leave switch
counts unknown. Kernel ancestry and NUMA evidence can still guide placement.

### Optional task binding

`--hca-bind=closest` selects an active InfiniBand or RoCE port separately for
each task. `verbose,closest` also reports the port and whether GPU or CPU
evidence was used. The default and `none` leave application selectors alone.
The option is available to `srun`, `sbatch`, `salloc`, `purr run`, `purr batch`
and `purr agent run`. `PURR_HCA_BIND` carries the policy to nested steps.

The node checks active link state again when it prepares a step. Ethernet
ports require a nonzero RoCE GID. If the site schedules
`/dev/infiniband/uverbsN` files, only adapters mapped to the job's assigned
files are eligible. The task's GPU mask is resolved back to its physical
devices, including job-relative numbering and MIG UUIDs. The task CPU mask
breaks distance ties and supplies a fallback when GPU evidence is missing.
When both location sources are unavailable or no active eligible port remains,
the node rejects the explicit binding before starting its local tasks.
Programs needing a particular fabric on every node should request the
corresponding site constraints and resources. A link can fail after the check.

For example, choosing port 1 of `mlx5_7` sets the following variables.

```text
PURR_HCA=mlx5_7:1
PURR_HCA_TRANSPORT=infiniband
PURR_HCA_SOURCE=gpu
NCCL_IB_HCA==mlx5_7:1
UCX_NET_DEVICES=mlx5_7:1
```

The leading equals sign in the NCCL value requests an exact adapter name.
Existing NCCL and UCX lists restrict eligible ports. NCCL accepts prefixes,
an initial `=` for exact names or `^` for an exclusion list. UCX accepts
`all` or comma-separated exact names with optional port numbers. An
unrestricted batch wrapper marks its automatically chosen pair with
`PURR_HCA_AUTO`. A nested step can choose afresh if both selectors still
match that marker. A user's explicit restrictions stay in force. These are
application-library hints, and a job may change its own environment.
An older supervisor that cannot honor an explicit binding refuses the step.

## Shared power and bandwidth budgets

Define a domain in `purr.conf` for each capacity shared by a set of partitions.
Every job pays its **total allocation request once** in every applicable domain.
Choose partition memberships that match the physical resource being protected.
If a partition spans two racks, its name alone cannot tell the scheduler which
rack a particular node occupies.

```ini
Budget=rack1 Partitions=train,eval Watts=2400 DefaultWatts=200
Budget=rowA Partitions=train,eval,storage Watts=5000 DefaultWatts=100
Budget=storage1 Partitions=ALL IoMiBps=1200 DefaultIoMiBps=10
Budget=uplink Partitions=train,eval NetworkMbps=10000
```

```bash
sbatch -p train -N2 --power-watts=1400 --io-mibps=750 --network-mbps=2000 train.sh
scontrol show licenses purr.budget.rack1.watts
scontrol show config
```

The two-node job uses 1,400 W each of the rack and row budgets, 750 MiB/s
of storage and 2,000 Mbit/s of the uplink. Another job asking for 1,100 W
in `eval` must wait even with an idle node. A job there that omits power
is charged 200 W in the rack and 100 W in the row. The operator can check
all named pools with `scontrol show licenses` and inspect a wait with
`purr why JOBID`. Budget names start with `purr.budget.`. They cannot be
claimed or dropped directly with `--licenses` or a licence update.

Each dimension has a positive integer capacity up to 1,000,000,000 and an
optional minimum per job from zero to that capacity. The scheduler refuses
an explicit dimension absent from all applicable domains, or a charge that
exceeds any applicable limit. Each licence alternative must fit the same
budgets for the full grant. Backfill protects earlier reservations. A
reconfiguration or restart re-evaluates live claims from the job's actual
partition, its declared needs and current floors. A reduction can leave
more outstanding than the new limit. Existing jobs continue and later
jobs must wait for enough capacity to return.

The same [explicit units](request-checks.md#units-and-filters) work in a
domain and on a submission. For example, `IoMiBps=1.5GiB/s` gives 1536
MiB/s and `--network-mbps=1.5Gbps` reserves 1500 Mbit/s. A fractional
site capacity rounds down. A job request or per-job minimum rounds up.
This keeps an upper bound intact and prevents a small demand from
disappearing. A capacity below one whole unit fails validation.

The same accounting applies to metadata operations per second and NVMe
scratch capacity in MiB. For example, add this to `purr.conf` for a group
of partitions sharing a namespace or storage rail.

```ini
Budget=files Partitions=train,eval MetadataOps=5000 DefaultMetadataOps=10 NvmeMiB=500000
```

Submit with `sbatch --metadata-ops=1000 --nvme-mib=8192 --dataset=corpus train.sh`.
The equivalent explicit units are `--metadata-ops=1kops/s --nvme-mib=8GiB`.
The site limits use the same units. The controller rounds fractional
capacity down and fractional demand up to whole operations per second
and MiB respectively.
This reserves 1,000 operations per second and 8 GiB of space for the whole
allocation. Use site storage policy for actual throughput and filesystem
quotas. Use [hardware profiles](hardware-profiles.md) for power control.

## Data, traffic and temperature

`--dataset=corpus` favors nodes with feature `data_corpus` or a fresh
report listing `corpus`. The tag may use 1 to 128 ASCII letters, digits,
dots, dashes or underscores. A miss can fall back to another eligible
node. A site can instead require a static feature with `--constraint`.
The site that reports a tag is responsible for checking the data. See
[image staging](image-staging.md) to distribute digest-pinned layers.

To rank congested paths, set `BalanceFabric=yes` in `purr.conf` and
configure `LinkSpeed` in Mbit/s on switches. Each allocation contributes
its largest network charge once on every switch with at least one of
its nodes. Releasing an endpoint removes the charge only when the last
endpoint there has gone. The scheduler reconstructs these reservations
from active grants on restart. Switch capacities guide placement. A
partition budget enforces hard limits independently.

An optional node-local file adds measurements. For example, set
`PlacementMeter=/run/site/placement-%N` in `purr.conf`. Replace the file
atomically every two seconds. It must be a regular file up to 32 KiB,
owned by root or the node daemon and writable only by the owner. Keep it
on fast local storage. The daemon refuses final symlinks, multi-line
reports, future dates and modification times over eight seconds old.
The controller forgets readings on disconnect and after eight seconds
without a replacement. A controller restart discards live samples.

```text
24 61 405 1800 120 corpus eval-2026
```

This reports inlet and highest GPU temperatures in whole degrees Celsius,
node watts, outgoing Mbit/s and NIC queue delay in microseconds. Up to
256 dataset tags can follow. The meter also enables path ranking.
For a switch with known capacity, its load in thousandths is
`min(10000, floor(1000 * max(reserved, measured) / capacity))`. This avoids
counting the same traffic twice. The node uses its busiest ancestor. A
zero capacity contributes zero. The integer preference within a weight
class favors a smaller value of

```text
1048576 * cache_miss + 150000 * missing_meter
+ 10 * path_load + floor(min(1000000, leaf_watts) / 100)
+ 50 * inlet + 25 * gpu + floor(min(100000, queue_us) / 10)
```

The missing-meter penalty applies only if the meter is configured.
Without switches the leaf power is the node's own power. Single-node
placement checks weight, hardware slowdown and borrowing before this
preference. Tree placement compares mean cost inside switches at the
same level. The placement still has to satisfy constraints, counts,
limits and reservations. This selects endpoints. The network itself
chooses the packet route.

## Learning power from earlier jobs

With a placement meter and a wattage budget, `LearnPower=yes` can raise the
power reservation of a repeated, unkeyed exclusive job. For each node the
controller requires a single exclusive owner, at least 16 seconds since
launch and at least two positive readings two seconds apart. Only a
successful fixed-size workload can contribute a complete sum of node
peaks. Estimates use the user's identity, job name, script blob or program,
node and task shape, CPU and GPU requests and hardware profile. Different
inputs or program arguments can change actual draw. A maximum is retained
for seven days from its last observation, with at most 4,096 workload keys.
An accepted claim covers the largest of the estimate, the requested watts
and the domain's floor. Missing samples never lower an explicit request.
No past measurement guarantees a future power ceiling.

[Lean](../proof/PurrProofs/Pressure.lean) checks bounded preferences and
monotonicity. [TLA+](../proof/tla/Pressure.tla) checks release on the last
endpoint, replay and stale reports. [Controller tests](../crates/core/src/machine/tests/pressure.rs)
and a [private two-node job](../crates/purr/tests/cluster/pressure.rs)
exercise these decisions with supplied measurements. Physical throughput,
temperature and network congestion changes require separate measurement.

## Deadlines

```bash
sbatch --begin=tomorrowT06:00 --time=45 --deadline=tomorrowT08:00 train.sh
squeue -O JobID,State,Deadline,Reason
```

The job can begin between 06:00 and 07:15 inclusive. If it still waits after 07:15,
its final state is `DEADLINE` (`DL`) and its reason is `DeadLine`. This includes a
held job, a job with unfinished dependencies and each waiting task of an array.
Restarting the controller or requeueing the job keeps the same absolute deadline.

A deadline uses the same date and time syntax as `--begin`. The controller requires
a finite minimum, given by `--time-min` or the effective time limit. It refuses a request
that cannot fit even at its earliest possible start. If only the predicted availability
of resources is too late, the job can still run when those resources are released early.
The scheduler reserves no resources for a start past that point.

Use `scontrol update JobId=12 Deadline=tomorrowT09:00` to move a pending job's
deadline, or `Deadline=0` to clear it. Once the allocation starts its ordinary time
limit applies. A deadline applies to a new allocation, including one created by
`srun`, and cannot be set on a step within an existing one.

## Flexible run times

```bash
sbatch --time=60 --time-min=20 train.sh
squeue -O JobID,State,TimeLimit,MinTime
```

The job asks for an hour and is willing to run for at least 20 minutes. If a job
ahead of it needs those CPUs or licences 35 minutes from now, it can start now
with 35 minutes. If only 19 minutes are available it waits. Any extra time that
the site allows for ending a job must also fit in the gap.

The scheduler tries the full duration first. For a shorter run the CPU, GPU,
memory, licence and placement requirements still apply. The maximum request
must satisfy the same admission rules as any other job. Once the job starts,
`scontrol show job` shows the granted `TimeLimit` and the requested `TimeMin`.
The grant survives a controller restart. When requeued, the next attempt asks
for the original duration again.

The [search](../proof/PurrProofs/Flexible.lean) returns the longest grant
when feasibility has a single cutoff. For a more complex placement heuristic
the chosen duration has a successful trial, with no general maximality claim.
Only a placement that actually waits for a guest needs the extra grace window
on its shared resources.

With `--deadline=tomorrowT08:00` and `--time-min=20`, the last allowed start
is 07:40. A start at 07:30 can receive at most 30 minutes, even if more time
would be available on the node. A minimum must be finite, positive and no
longer than the maximum. Use either duration option with a new job allocation.

## Licences

A licence is a count of something that belongs to the whole cluster: the seats of a program,
the slots on a file system, whatever the name stands for.

```ini
# slurm.conf
Licenses=fluent:4,scratch_io:100
```

```console
$ sbatch -L fluent:2 solve.sh
Submitted batch job 12
$ sbatch -L fluent:3 solve.sh
Submitted batch job 13
$ squeue -o '%i %t %r %W'
JOBID ST REASON LICENSES
13 PD Licenses fluent:3
12 R None fluent:2
$ scontrol show licenses fluent
LicenseName=fluent
    Total=4 Used=2 Free=2 Reserved=0 Remote=no
```

`-L name:count` asks for some, one if no count is given. `a,b` asks for both and `a|b` for
either, but not for both forms at once. More than the cluster has, or a name it does not know,
is refused. `squeue -L` lists the jobs that ask for a licence, and `purr why` says how many are
free.

A job that waits for licences has a plan like one that waits for nodes: a job behind it takes
them only if it gives them back before that one could start. Slurm does this only with
`bf_licenses`, and lets such a job wait for ever without it.

`scontrol update JobId=12 Licenses=...` changes what a waiting job asks for, and what a running
one holds if that is free. The owner of a running job cannot take licences that an earlier job
waits for; an operator can.

A reservation can keep licences:

```console
$ scontrol create reservation ReservationName=course Users=ta StartTime=09:00 Duration=180 \
      Licenses=fluent:2 Flags=LICENSE_ONLY
```

Its jobs run on any node, with its licences and whatever else is free. While it is on, others
share what is left after it, and whatever anybody holds comes out of that. This is how Slurm
counts: a reservation whose own jobs use it does not hand the rest on to others.

A job of a [spare partition](gpus.md) keeps its licences until it ends. It is not sent away for
them, so it only starts if nobody who waits for them would need them while it may run.

An [accounting limit](design/accounts.md#limits) can also hold a job back. Such a job keeps
no licences and displaces no guests. Once it has a place and its guests have been asked
to leave, it counts towards both limits. `purr why` reports the missing licences and, for an
owner with a plan, when they and the nodes should be free together.

`sacct` and `scontrol show job` list licences among the trackable resources as
`license/NAME`, whether or not `AccountingStorageTRES` names them.

## Constraints

`--constraint` takes Slurm's expressions, with counts and matching OR:

| Expression | Nodes |
|---|---|
| `intel&ssd`, `intel\|amd` | Each node has both, or either |
| `gpu*2` | At least two nodes have `gpu`; the others need not |
| `[rack1*2&rack2*4]` | Two nodes of `rack1` and four of `rack2`; every node is of one of them, and counts once |
| `[rack1\|rack2\|rack3]` | All nodes are of one rack, whichever it is |

As in Slurm, a count without brackets stands alone, and one pair of brackets holds either
counts joined by `&` or features joined by `|`. With a count, `-N` is raised to as many nodes
as the counts add up to. Of the sides of a matching OR the first that fits is taken, in the
order written; for a start later, the one that allows it first.

`--prefer` names features that are tried first, in place of `--constraint`, if the job can
start on them at once without sending a [guest](gpus.md) away. Otherwise the constraint
applies. A preference that nothing could ever satisfy is not a reason to refuse the job, but
one that names a feature no node has is.

A feature named in a count or in brackets that no node has is refused. A base expression
written beside brackets applies to every node, including `[a*1]&b`, which Slurm reads as if
`b` were counted too.

If a preferred placement would use more CPUs than the account or QOS allows, the scheduler
tries the ordinary constraint. A count in that constraint still applies even if it calls
for more nodes than the job requested with `-N`.

## Switches and blocks

Set `TopologyPlugin=topology/tree` in `slurm.conf`. For four nodes behind two leaf switches,
`topology.conf` beside it could contain

```ini
SwitchName=top Switches=left,right
SwitchName=left Nodes=n[1-2]
SwitchName=right Nodes=n[3-4]
```

`scontrol show topology` lists the switches. A job submitted with
`sbatch -N2 --switches=1@5m solve.sh` waits up to five minutes for two nodes on one
leaf switch. Then the two nodes may be on different switches. The site's
`SchedulerParameters=max_switch_wait` caps this wait. Placement uses the structure
of the tree. [Fabric balancing](#data-traffic-and-temperature) can use
`LinkSpeed` for additional ranking.

For `TopologyPlugin=topology/block`, use `BlockName` and `BlockSizes` instead.

```ini
BlockName=left Nodes=n[1-2]
BlockName=right Nodes=n[3-4]
BlockSizes=2,4
```

`--segment=2` asks for groups of two nodes in the same block. A job cannot combine
segments with counts in its constraint. With the default flat topology,
`--contiguous` asks for consecutive nodes in configuration order.
