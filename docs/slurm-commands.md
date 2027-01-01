# Slurm commands in depth

The commands of Slurm do what their manual pages say, apart from what [Compatibility](compatibility.md)
lists. This page is for when `sbatch script.sh` is not enough: choosing sockets and nodes, working with
single steps and array tasks, and reading what a job used. For `purr run`, `purr why` and their kind,
see [Commands](commands.md).

- [Run and watch a step](#run-and-watch-a-step), and send a file to every node
- [Batch directives and node selection](#batch-directives-and-node-selection)
- [Find a process or notify a job](#find-a-process-or-notify-a-job)
- [Reorder pending jobs](#reorder-pending-jobs)
- [Physical socket placement](#physical-socket-placement)
- [Select array tasks and running steps](#select-array-tasks-and-running-steps)
- [Wait for array tasks](#wait-for-array-tasks)
- [Workload keys and burst buffers](#workload-keys-and-burst-buffers)
- [Resource counters in sacct](#resource-counters-in-sacct)

## Run and watch a step

Inside an allocation, choose nodes with `srun -w n1,n2`, skip some with `-x`, or start at
an offset with `--relative`. For [MPI programs](mpi.md), select the interface that the
library expects. For example, with MPICH and a two-node allocation, run

```bash
srun -N2 -n4 --mpi=pmi2 --bcast ./solver
```

`--bcast` copies the program to the nodes before the tasks start. To send a separate file,
use `sbcast --compress --treewidth=2 input.dat /tmp/input.dat` in the allocation.
This requests LZ4 compression and limits the number of children per forwarding node.
The default `sbcast` fan-out is 16. Use `sbcast --treewidth=off` to send to
each destination directly, including when older job shepherds are still running.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/diagrams/broadcast-dark.svg">
  <img src="../.assets/diagrams/broadcast-light.svg" width="100%" alt="Without a tree one sender feeds every node. By default the sender feeds a few nodes, which pass each block on as it arrives, with up to 16 branches from each.">
</picture>

For a graphical application, [forward X11](design/slurm-bridge-adr.md#x11-forwarding)
from the first task with `srun --x11=first xclock`. For a
[heterogeneous allocation](groups.md), `srun --het-group=1 hostname` selects the
second component. To run different programs in
one step, write a file with one rank list and command per line, such as `0 ./writer` and
`1-3 ./reader`, and run `srun -n4 --multi-prog programs.conf`.

From another terminal, for step 0 of job 42, run

```bash
sstat -j 42.0 -o JobID,NTasks,MaxRSS
sattach --layout 42.0
sattach -l 42.0
```

Set `PURR_ATTACHABLE=1` before starting a single local task to route its streams through
the node so another terminal can join. See [Compatibility](compatibility.md#supported-in-part)
for the limits on output history and file transfer.

## Batch directives and node selection

The first executable line ends the batch header. Quotes keep words together
inside `#SBATCH` directives. Variables remain literal and a hash outside
quotes begins a comment. A trailing escape or unfinished quote names the
line and stops submission. `--export-file` accepts NUL-separated
`NAME=value` entries up to 4 MiB. It rejects malformed entries rather
than losing part of the requested environment.

```sh
#!/bin/sh
#SBATCH --sockets-per-node=2 --cores-per-socket=8 --tmp=1.5GiB
#SBATCH --switches=1@5m --job-name="two sockets"
exec ./solve
```

Every selected node must meet the requested configured socket and core
counts and have at least 1536 MiB of configured `TmpDisk`. A node without
configured disk capacity cannot meet a positive disk request. These
minima filter the eligible nodes. Specify the CPU allocation separately.
They do not create a filesystem or hold disk blocks. `--threads-per-core`
supports 1 or 2, checked against configured hardware threads. These options
apply when asking for a new allocation.

`-B` or `--extra-node-info` takes `sockets[:cores[:threads]]`. A star
leaves that dimension unrestricted. Quote stars in the shell. Use
`-B '2:*:2'` for two or more sockets and two threads per core. The
deepest specified level supplies a default CPU binding. An explicit
`--cpu-bind` wins. When all three counts and a fixed node count are
specified without a task request, Purr requests one task per specified
thread on each node. For example, `-N2 -B1:4:2` requests 16 tasks.
Do not combine `-B` with `--threads-per-core`, `--ntasks-per-core` or
`--hint`. See the [srun reference](https://slurm.schedmd.com/srun.html#OPT_extra-node-info).

`--mincpus=3` requests at least three logical processors per node
regardless of task count. Purr takes the maximum of this minimum, the task
requirement and the GPU requirement and allocates whole cores. On a node
with two threads per core, one single-thread task with this minimum holds
two cores. With one usable thread per core it holds three. Per-CPU memory
charges use the actual allocation. No additional tasks are implied.

`SBATCH_WAIT4SWITCH=2m` changes the wait of a `--switches` request from
the header or `SBATCH_REQ_SWITCH`. An explicit command-line `--switches`
overrides that request. See the [batch option reference](https://slurm.schedmd.com/sbatch.html)
for the underlying option names. Use `squeue -o '%i %z %d'` or
`scontrol show job JOBID` to inspect the minima.

### Submit for another identity

A local administrator using a root controller can submit an untied batch job
as a different user. The [public batch option](https://slurm.schedmd.com/sbatch.html#OPT_uid)
accepts a user name or a numeric ID. Purr also recognizes `--user`. Specify
`--gid` to choose the effective group by name or ID. With only `--gid`,
the user remains root.

```sh
sbatch --uid=alice --gid=research --chdir=/srv/users/alice --export=NIL run.sh
```

The controller resolves the account and supplementary groups locally. It
sets `HOME`, `USER`, `LOGNAME` and `SHELL` from that account. The target
owns the job, is charged for its use and must be able to access its paths.
Choose a working directory and output files that the target can use.
The administrator's submission privilege for partition access does not
transfer to the target for subsequent requests.

Supply identity and environment choices on the command line. The default
for this operation is `--export=NIL`. Explicit exports can disclose
administrator credentials to the job. A script, inherited option or filter
cannot silently change these choices. The controller checks the local peer
credential directly. Tokens, guest connections, scopes, services, group
components, federation and interactive launches cannot delegate identity.

See also [processor reservations](cpu-specialization.md),
[private OCI bundles](oci.md) and [job notifications](job-mail.md).

## Find a process or notify a job

```sh
scontrol listpids
scontrol listpids 42.batch
scontrol listpids 42.0 n2
scontrol --json listpids 42
scontrol pidinfo 12345
scontrol notify 42 "Please save at the next checkpoint"
```

The commands follow the [scontrol process and notification interface](https://slurm.schedmd.com/scontrol.html#OPT_listpids).
Use `listpids` on the compute node to list visible tasks and descendants
of active steps. With an explicit node, Purr can also ask that node from
a login host. The table contains PID, job, step, local rank and global
rank. JSON includes the attempt. `pidinfo` looks for a unique match on
the local node and prints the job and scheduled end. A process can end
or be reparented before a snapshot reaches the client.

The owner or root can send a single printable message of up to 4,096
bytes to the first node. The supervisor checks the exact run and uses
the batch diagnostic stream if present, otherwise the live steps on
that node. Acknowledgement means the supervisor accepted the line.
It does not establish that the recipient read it. An idle allocation
with no stream cannot receive a notice. Tenant jobs and older
supervisors that lack this interface refuse the requests.

## Reorder pending jobs

```sh
squeue --me -t PENDING -o '%i %P %a %q %Q'
scontrol top 42,39
scontrol show job 42
```

[`scontrol top`](https://slurm.schedmd.com/scontrol.html) places job 42
first and job 39 second among movable jobs in their queue. The remaining
jobs keep their relative order. Use one comma-separated list. An array
ID selects its tasks in job-ID order. Write `42_3,42_1` to specify an
order between two tasks.

All selected jobs must be pending without a hold and submitted to one
partition. They must share an owner, partition, account, QOS, tenant and
scope. The controller refuses the entire request for a duplicate, unknown,
inaccessible or mismatched job. It leaves held and fixed-priority jobs,
shared content-cache executions, joint groups, inactive service slots and
jobs already granted an arrival outside the reorder. Naming such a job
explicitly fails. Existing dependencies and resource checks still apply.

An operator can reorder ordinary work. Tenant jobs require their owner's
identity. To let users reorder their own jobs, see
[`enable_user_top`](configuration.md#slurmconf). The operation is
unavailable with a site `Modify` hook because its single-job policy
cannot authorize the entire change together.

The controller adjusts nice values and journals the resulting priorities.
It never promotes a queue position ahead of its previous rank or creates
a negative nice bonus. Lower IDs win ties. For example, two jobs 10 and 11
both at 1,000,000 can swap by keeping 11 at that score and reducing 10 to
999,999. With both already at priority 1, that move would require a hold
or a higher score. It fails without changing either job. Normal priority
recalculation, backfill and changing resource availability may subsequently
affect which job starts first.

## Physical socket placement

```sh
srun -N1 -n4 -c2 --ntasks-per-socket=2 --cpu-bind=threads ./solve
sbatch -N2 -n4 --sockets-per-node=2 --ntasks-per-socket=1 \
    --gpus-per-socket=a100:1 --cpus-per-gpu=4 train.sh
```

`--ntasks-per-socket=N` sets a **maximum** on each physical CPU package.
Specify `-n` for the total or `--ntasks-per-node` for the per-node task count.
A socket cap suppresses implicit task inference from a fully specified
`-B`. It adds no tasks by itself. Each rank must fit on one package.
Purr rounds CPU positions on each package separately and still enforces
`--mincpus`, available memory, node filters and domain limits.

`--gpus-per-socket=[MODEL:]N` needs a positive `--sockets-per-node` count
or the first field of `-B`. The scheduler selects exactly that many
packages on each node. Every selected package must supply the complete
group. For example, `--sockets-per-node=2 --gpus-per-socket=a:1,b:2`
requests two GPUs of model a and four of model b per node, with one a
and two b on each selected package. Counts enter the ordinary per-node
ledger once. Each selected package receives at least one CPU position
and its own `--cpus-per-gpu` floor. Surplus CPUs from `--mincpus` must
also fit on the selected packages. A whole-node request can succeed only
if its full device inventory and CPU packages match the requested groups.

Both flags apply when creating an allocation with `sbatch`, `salloc` or
`srun`. The public references describe the [task cap](https://slurm.schedmd.com/srun.html#OPT_ntasks-per-socket)
and [GPU groups](https://slurm.schedmd.com/salloc.html#OPT_gpus-per-socket).
Purr exports `SLURM_NTASKS_PER_SOCKET` and `SLURM_GPUS_PER_SOCKET` and
reports the requests in `scontrol show job` and JSON. A nested `srun`
inherits the job's immutable limits, even after removal of those variables.
Omit both options from the nested command. A full step follows the
controller's task split even if its nodes have different capacities.
Each step checks its own rank counts and CPU masks. A batch script can
see its complete allocation. Individual ranks default to the CPUs of
their assigned package and see the granted GPUs on that package. CPU
binding can be narrowed to cores or threads. Explicit GPU binding for
package groups supports `closest`. Steps can inherit the complete GPU
groups or request `--gres=none`. Device visibility is a per-task driver
mask. Kernel device access control applies to the job as a whole.

The node must report a rectangular package and SMT layout matching the
configuration. Offline, missing or asymmetric package evidence cannot
be replaced with a guessed topology. GPU grouping additionally needs
file-backed GPUs, one unambiguous measured package per device and an
active job device fence (`ConstrainDevices=yes`). Registration changes
invalidate cached socket placements. A missing CPU or GPU group, a
narrowed cpuset which lost a required CPU, or a conflicting binding
fails explicitly. A job waiting for new topology evidence shows
`ReqNodeNotAvail`. Re-register the node after topology changes. The
placement uses the daemon's registered view, without continuous hotplug
monitoring.

Socket placement excludes spare and lending partitions, nodes also
offered to spare jobs, overcommit and managed GPU packing. A one-thread
or separate-core constraint on an SMT host requires core selection.
GPU groups cannot be combined with other GPU counts, `--ntasks-per-gpu`
or a dynamic device layout. For these flags Purr refuses
`--cpu-bind=none` and explicit CPU or NUMA maps which could defeat the
package cap. Immediate owners may share free sockets. Future reservations
protect all CPU positions on selected nodes for their interval because
the backfill calendar records aggregate core counts. This can postpone
other work. Backfill that finishes before the reservation is still eligible.

## Select array tasks and running steps

```sh
squeue -r -j '12_[0-8:2,11],15'
sacct -X -j '12_[0,3,5],15'
squeue --steps='12_[0,3].batch,15.0' -o '%i %j'
sstat -j '12_[0,3].0,15.batch'
scontrol wait_job 12_3
```

Commas within brackets join tasks of one array. A comma outside starts
another selection. The same syntax selects tasks for `scancel`,
`scancel --undo`, `scontrol` job controls, `purr cancel`, `purr wait`
and `purr undo`. Quote each list and check it
with `squeue` before acting. Empty items and unbalanced brackets fail
before a control request is sent. A task renamed on its own can be
selected by name without changing its siblings.

Use [`--steps`](https://slurm.schedmd.com/squeue.html) with an explicit
step number or `.batch`. `--jobs` accepts job IDs and array selectors only.
When listing steps, the client asks the owner's nodes for running steps.
Other users and unavailable nodes can have only the controller's view.
`squeue --steps=15.0 --json` returns a `steps` array with the matching
step, task and CPU counts, and job and array identities.

[`scontrol wait_job`](https://slurm.schedmd.com/scontrol.html) accepts an
individual numeric allocation ID or a single array task. It waits while
queued and asks every assigned node whether the attempt's start hooks have
finished. It then rechecks the controller's attempt and membership before
returning success. A requeue invalidates the observations. Cancellation,
termination, a missing node or an incompatible supervisor cannot produce a
successful readiness answer. The job owner or root can ask. Do not use it
in a prolog that the job itself needs to become ready.

## Wait for array tasks

```bash
sbatch --dependency='afterok:12_[1-3]' merge.sh
sbatch --dependency='afterany:12_[0-8:2,11],afterok:15' audit.sh
purr batch --cpus 2 --mem 2G --time 5m --after '12_[1-3],15' -- ./report
```

The first job waits for tasks 1, 2 and 3 of array 12 to succeed. Other tasks of that
array can still be running or have failed. The second waits for tasks 0, 2, 4, 6, 8
and 11 to finish and job 15 to succeed. Quote the brackets so the shell leaves them
alone. A whole array is `12` or `12_*` and one task is `12_3`.

Each selected task counts as a separate condition. Commas outside brackets require all
conditions. With `?` one is enough, so `afterok:12_[1,4]?afterok:15` accepts success
of task 1, task 4 or job 15. Do not mix these two separators outside brackets.
`after:12_[1-3]+5` applies the delay to each task. An
[outcome condition](commands.md#purr-outcome) likewise applies to each selected task.

Use `scontrol update JobId=20 'Dependency=afterok:12_[1-3]'` to change a pending job.
An unknown task makes the whole request fail. The controller keeps the individual
task IDs, including across restarts. The [limits](compatibility.md#limits) apply to
the expanded conditions and their text in `SLURM_JOB_DEPENDENCY`.

## Workload keys and burst buffers

Use a workload key to find related jobs across submissions. If the site provides
a burst buffer, `--bb` requests capacity and `--bbf` reads directives from a file.

```bash
sbatch --wckey=proj-alpha --bb=capacity=4G train.sh
scontrol show bbstat
sacct --wckeys=proj-alpha --format=JobID,WCKey,State
```

The [controller test](../crates/purr/tests/ecosystem_live_daemon_e2e.rs)
covers an oversized request, filtering by key and recovery after a restart.

## Resource counters in sacct

Use the allocation row for a job's total and the step rows to identify where
it was spent. For example, request memory in KiB, CPU throttling in
microseconds, GPU utilization in percent and energy in millijoules.

```bash
sacct -j 42 -nP -o JobID,State,CPUThrottledUS,MemPeakKB,PeakAnonKB,PeakFileKB,OOMKills
sacct -j 42 -nP -o JobID,GPUMemMaxMiB,GPUUtilAvg,GPUUtilMax,GPUEnergyMJ,GPUEnergyObservedUS
sacct -j 42 --json
```

The shepherd reads each cgroup before releasing it. The job cgroup already
includes its children. Adding a step's counters to its job would charge it
twice. A finished step is available from its node while the job runs. The
controller persists the final records with their attempt. A job started by
an older shepherd can finish without the new measurements.

| Columns | Interpretation |
|---|---|
| `CPUPeriods`, `CPUThrottledPeriods`, `CPUThrottledUS` | Sums of the measured groups' `nr_periods`, `nr_throttled` and `throttled_usec` from `cpu.stat`. A parent quota can throttle a step while the child group's own counters stay zero. |
| `StepCPUPeriods`, `StepCPUThrottledPeriods`, `StepCPUThrottledUS` | Job row only. Sums over the step quotas, which can throttle children while the parent's own counters stay zero. Parent and child throttling may overlap. |
| `MemPeakKB` | Largest kernel `memory.peak` on one node, including cache and charged kernel memory. |
| `MaxAnonKB`, `MaxFileKB` | Independent sampled maxima of `memory.stat` anonymous and file memory. The file column includes tmpfs and shared memory. |
| `PeakAnonKB`, `PeakFileKB` | Components of one observation with the largest sampled sum on any node. More anonymous memory breaks a tie. |
| `MemorySamples` | Number of observations, including the final read. Configure `SampleInterval` in purr.conf to catch shorter peaks. |
| `OOMEvents`, `OOMKills` | Counts from `memory.events` for the OOM condition and the number of processes killed. They need not be equal. |
| `CPUMeasuredNodes`, `MemoryMeasuredNodes`, `OOMMeasuredNodes` | Number of reporting nodes for the corresponding counters. Compare with `NNodes` for partial coverage. |
| `GPUMemMaxMiB` | Largest observed simultaneous GPU memory footprint on one node, summed across that node's devices. |
| `GPUUtilMax`, `GPUUtilAvg` | Highest observed busy percentage of one device and the rounded, device-time-weighted average across known intervals. |
| `GPUSamples`, `GPUObservedUS`, `GPUBusyUS` | Number of device samples, device time with successive known readings and the estimated busy portion of that time. |
| `GPUEnergyMJ`, `GPUEnergyObservedUS` | Accumulated energy and observation time in the shared measurement record. See [energy sources](gpus.md#measured-energy) before interpreting these fields. |
| `ConsumedEnergy`, `ConsumedEnergyRaw` | The same energy in joules with millijoule precision and in whole joules, respectively. |

An unavailable value is blank in text and omitted from the `purr_usage`
object on each measured job or step in `sacct --json`. The same counters
appear under `used.purr_usage` in a job's agent record. The JSON names give
the units, for example `cpu_throttled_us`, `mem_peak_kib`, `peak_file_kib`,
`gpu_util_avg` and `gpu_energy_mj`. Zero is a recorded value.

The default memory sample interval is 30 seconds. The kernel can charge and
free memory between observations. Its exact aggregate peak and the largest
sampled pair can therefore differ. Short tasks may have only a final sample
after their processes have exited. These observations do not identify the
anonymous and file components at the instant of the kernel peak.
