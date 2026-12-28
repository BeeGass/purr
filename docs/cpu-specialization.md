# Reserving processors for system work

Use this when a job should leave CPU time available for system work on
each of its compute nodes. The scheduler keeps the entire node for a job
with an explicit reservation, including one requesting zero. The node
enforces a smaller application CPU set with the Linux cpuset controller.
The operator remains responsible for daemon affinity, IRQ steering and
kernel housekeeping. Purr does not reconfigure any of those.

## Enable reservations

In `slurm.conf`, specify the physical socket, core and thread layout
visible to the daemon. A minimal example for a two-socket node with SMT is

```ini
AllowSpecResourcesUsage=yes
NodeName=n1 Sockets=2 CoresPerSocket=8 ThreadsPerCore=2 CPUs=32 RealMemory=64000 CoreSpecCount=2
PartitionName=main Nodes=n1 Default=YES
```

Set `ConstrainCores=yes` in `cgroup.conf`. The node must have an effective
cgroup v2 cpuset delegation. The daemon must report the same package-major
layout as the configuration. Use an administrator-owned delegation and run
jobs as unprivileged users for an isolation boundary. A user with control
of the parent cgroup or the daemon has control of these restrictions.

* `CoreSpecCount=2` withholds two physical cores, including every SMT
  sibling, from the ordinary shared pool. With two packages and eight
  cores per package, the default physical core order starts 15, 7, 14, 6.
  `SchedulerParameters=spec_cores_first` changes it to 0, 8, 1, 9.
* `CpuSpecList=0-1,8` is an alternative to `CoreSpecCount`. These are
  abstract CPU positions, grouped by socket, core and then SMT sibling.
  Purr expands an entry to its entire core and retains the order in which
  distinct cores first appear. With two threads per core this example
  reserves physical cores 0 and 4. Kernel CPU numbers may be sparse or
  ordered differently.
* Site reservations apply even when `AllowSpecResourcesUsage` is absent
  or disabled. Explicit overrides then fail. Missing permissions, an
  unverifiable CPU topology or an unusable cpuset cannot turn a request
  into a wider grant. Reservations require at least one ordinary processor
  and support layouts of up to 65,536 logical CPUs per node.
* The same settings work in the [unified configuration](configuration.md).
  Use a boolean for the override switch, an integer for the core count
  and a string for an explicit list.

## Request an allocation

```sh
sbatch -N2 -n8 --core-spec=2 solve.sh
srun -N1 -n4 --thread-spec=1 ./solve
salloc -N1 -S0
```

The [public core selection reference](https://slurm.schedmd.com/core_spec.html)
describes the physical selection order, reservation overrides and the
difference between job and step accounting. The [command manual](https://slurm.schedmd.com/srun.html#OPT_thread-spec)
describes the separate thread charge.

`-S N` and `--core-spec=N` keep N complete cores on **every** allocated
node. `--thread-spec=N` keeps N logical processors on every node. Select
one unit. The corresponding `SBATCH_`, `SALLOC_` or `SLURM_` variables end
in `CORE_SPEC` or `THREAD_SPEC`. Batch directives work as on the command
line. Use an explicit task count to control the number of ranks.

The requested count replaces the site's count. The configured list has
priority. Additional cores follow the configured selection order. Within
each of those two sets, a thread reservation takes the highest-numbered
SMT sibling of each core before taking the next sibling. A request for
zero releases all site-reserved processors to this exclusive application.
The scheduler retains the whole ordinary allocation until final cleanup,
including across controller restart.

A nested `srun` inherits the real parent mask and can narrow it. Omit both
options on the step. Explicit step overrides fail. Removing environment
variables, choosing `--cpu-bind=none` or attempting to widen process
affinity cannot remove the parent cpuset limit. A CPU map naming a reserved
processor fails before launching that task. For `salloc`, the reservation
applies to the allocated compute nodes and their steps. Its local
submission shell still runs where the command was invoked.

Use ordinary owner partitions for explicit overrides. Purr rejects
overcommit, spare partitions, nodes shared with spare partitions and
managed GPU packing for these requests. Per-socket limits, GPU CPU floors,
`--mincpus`, node filters and account limits still apply. When a changed
registration loses the required evidence, pending requests wait with
`ReqNodeNotAvail`. A conflicting configuration reload holds a busy node
out of new placements until the previous owners finish.

## Inspect and change reservations

```sh
squeue -j 42 -o '%i %X %C %R'
scontrol show job 42
scontrol show node n1
scontrol update JobId=42 ThreadSpec=2
sacct -j 42 -o JobIDRaw,AllocCPUS,AllocTRES
```

`%X` shows the requested count. `scontrol` identifies the unit. The node
view distinguishes total CPU count, normal capacity and occupied capacity.
The job row records billable CPUs. The step row records processors granted
to that step. The job's JSON allocation also reports `usable` and
`application_ids` for an explicit specialization. CPU IDs in this view are
abstract, as in the configuration. Use `/proc/self/status` inside a task for
kernel CPU numbers. `SLURM_JOB_CPUS_PER_NODE` and `SLURM_CPUS_ON_NODE` report
the processors available to applications.

On a 32-CPU node with two threads per core and two site-reserved cores,
the following values apply to a full-width step.

| Request | CPUs available to the step | CPU charge for the job |
|---|---:|---:|
| Ordinary exclusive allocation | 28 | 28 |
| `--core-spec=0` | 32 | 28 |
| `--core-spec=1` | 30 | 28 |
| `--core-spec=3` | 26 | 26 |
| `--thread-spec=5` | 27 | 28 |

Core specialization charges the smaller of normal capacity and application
capacity. Thread specialization retains the normal CPU charge. Existing
memory scheduling rules still apply. `scontrol update` accepts one
`CoreSpec=N` or `ThreadSpec=N` for a pending job and checks the new
placement before changing anything. Resubmit a group, scoped or priced job
to change its specialization. Running grants are immutable.

## Validation and upgrades

Version 5 adds optional request and CPU mask fields. Earlier records
default to no override. The original direct step grant retains its byte
layout. A compute node re-derives the mask against its measured topology,
site reservation and advertised policy, then checks the actual cpuset after
the kernel applies it. These checks use registration and launch evidence.
Re-register after changing the topology. They do not promise physical
performance or continuous CPU hotplug monitoring.

[Lean](../proof/PurrProofs/Specialization.lean) checks core order,
distinctness, capacity and billing arithmetic. [TLA+](../proof/tla/Specialization.tla)
checks a two-core model with an override, reload, recovery and a child
step. The [guest suite](../tests/vm/run-specialization.sh) exercises
`sbatch`, `salloc`, `srun`, accounting and controller recovery with both
single-thread cores and SMT. It uses the [test VM](../tests/vm/README.md)
and requires four virtual CPUs. All cgroup and affinity changes in those
checks occur in disposable guests.
