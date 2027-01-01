# Keeping GPUs busy

A cluster that is fully allocated is often far from busy. A notebook holds a GPU and computes for
five minutes an hour; an evaluation asked for the whole card and uses a tenth of its memory. purr
measures that, lets other jobs use it, and gives it back when it is wanted.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/figures/lending-dark.svg">
  <img src="../.assets/figures/lending-light.svg" width="100%" alt="A reserved GPU, second by second: its owner computes a third of the time, and a guest most of the rest">
</picture>

Measured on an RTX PRO 6000. [Performance](performance.md#sharing-a-card) has more numbers.

**Nothing here happens unless you ask for it.** What a job was given stays its own, unless the
administrator says otherwise for its partition.

- [See what GPUs do](#see-what-gpus-do)
- [Tasks and CPUs per GPU](#tasks-and-cpus-per-gpu)
- [Binding tasks to GPUs, CPUs and memory](#binding-tasks-to-gpus-cpus-and-memory)
- [Share a card](#share-a-card)
- [Pair complementary workloads](gpu-pairing.md)
- [Opt in to a managed MIG or MPS pool](gpu-pools.md)
- [Fill what is idle](#fill-what-is-idle)
- [End jobs that only hold GPUs](#end-jobs-that-only-hold-gpus)
- [Slices (MIG)](#slices-mig)

## See what GPUs do

`purr gpus` lists every card with the jobs that hold it: what each of them holds, what it uses, and
since when its GPU has been idle.

`sacct` keeps how busy every finished job kept its GPUs and the most memory it used there
(`gres/gpuutil` and `gres/gpumem` in `TRESUsageInTot` and `TRESUsageInMax`), and `scontrol show job` and `show node`
show them live. `purr fit` compares what people asked for with what they used, so that the next
request can be smaller.

NVIDIA cards are measured through the driver's own library, AMD cards through what the kernel says
about them. For others, a site can plug in a program of its own with `GpuMeter=`. Only NVIDIA has been
tried on a real card so far.

## Measured energy

The NVIDIA meter asks for a cumulative energy counter when the driver
supports it. A site meter can supply the same counter as an unsigned
`energy_mj` field on a whole-card line. For example, these are two lines
of one sample, followed by its terminator.

```text
gpu /dev/nvidia0 memory 81920 used 2112 clock 1750 energy_mj 240710
use /dev/nvidia0 pid 12345 used 2112 busy 62
end
```

An interval is credited only if one non-guest job holds all units of the
device at both readings. An observed process belonging to anyone else, a
missing owner, a change of tenancy between readings, a meter restart, a
backwards counter or a gap over five seconds breaks the interval. The job
gets each accepted counter delta once. A step gets that delta only when
every observed process belongs to the same step cgroup at both readings.
Concurrent steps can therefore have less measured energy in total than
the job. Utilization and memory are attributed by process even on a
shared card. A busy figure unavailable from the driver contributes no
observation time. Step attribution requires the process's step cgroup.

On Linux with readable [RAPL package counters](../crates/node/src/energy.rs),
the shepherd also takes start and end readings and apportions the package
delta by allocated CPU count. The [job](../crates/node/src/shepherd/end.rs)
and [step](../crates/node/src/shepherd.rs) paths add it to the same energy record
that [`sacct`](../crates/cli/src/sacct/measurements.rs) reads. Even columns
named `GPUEnergyMJ` and `GPUEnergyObservedUS` can include that contribution.
Check which meters are active before using the
[accounting columns](slurm-commands.md#resource-counters-in-sacct). No device power is
imputed from a reservation or an operator's budget. The board counter
includes background device consumption. Short activity between samples
can be missed. Driver resets, MIG slices, unobservable processes and cards
without counters can all leave gaps. These numbers support efficiency
analysis and have no billing-accuracy guarantee.

## Tasks and CPUs per GPU

See [CPU, GPU and RDMA locality](placement.md#cpu-gpu-and-rdma-locality) for
PCIe paths in `purr gpus --json` and optional `--hca-bind=closest` on the
task's actual CPU and GPU assignment.

```bash
srun -N2 --gpus-per-node=2 --ntasks-per-gpu=3 --cpus-per-gpu=5 ./worker
sbatch -N2 -n12 --ntasks-per-gpu=3 train.sh
```

Both jobs request two GPUs and six tasks on each of two nodes. The first also asks for at
least ten CPUs on each node. This is a minimum for the GPUs together. Each task still needs
a CPU and a cluster that allocates whole cores rounds up to whole cores. Memory requested
per CPU is calculated from that allocation.

With `--ntasks-per-gpu=3`, up to three local ranks share each GPU before assignments
repeat. This sets `--tres-bind=gres/gpu:single:3` unless another binding was specified.
`--gpu-bind=none` gives each task the full list of its step.

Specify the number of GPUs or the number of tasks. If both are given they must agree.
Use a fixed node count, with whole GPU groups on each node. Without a node count or a node
list the ratio uses one node. `--ntasks-per-gpu` cannot be combined with `--gpus-per-task`
or `--ntasks-per-node`. `--cpus-per-gpu` cannot be combined with `--cpus-per-task`.

## Binding tasks to GPUs, CPUs and memory

```bash
srun -n2 --gpus-per-task=1 --cpu-bind=verbose,sockets --mem-bind=local ./worker
srun -n4 --gpus=2 --gpu-bind=verbose,single:2 --cpu-bind=ldoms ./worker
```

A task's `CUDA_VISIBLE_DEVICES` or `ROCR_VISIBLE_DEVICES` names devices in its step.
`SLURM_JOB_GPUS` and `SLURM_STEP_GPUS` still describe the full allocations. Device fencing
applies to the job, so a task can change its visibility variable within that fence.
`--gpu-bind=HOW` is short for `--tres-bind=gres/gpu:HOW`.

| GPU binding | What each task sees |
|---|---|
| `closest` | All step GPUs near the task's CPU mask according to the kernel's PCI locality. Without a local match it sees all step GPUs. |
| `single:N` | One GPU, filling groups of N tasks and preferring a local GPU with room. Without locality, consecutive groups use successive GPUs. |
| `per_task:N` | N distinct GPUs, preferring local devices. The step needs N GPUs for each task. This is the default with `--gpus-per-task`. |
| `map:3,1` | GPU 3 for local rank 0, GPU 1 for rank 1, then repeat. |
| `mask:0x3,0xc` | GPUs 0 and 1 for local rank 0, GPUs 2 and 3 for rank 1, then repeat. |
| `none` | All GPUs assigned to the step. This also disables an implicit binding. |

With device fencing, map and mask numbers start at zero in the job's list. Otherwise
use machine GPU numbers. For example, if the job has GPUs 1 and 3 and only the second
is assigned to this step, use `map:1` with fencing or `map:3` without it. A request
that includes a GPU outside the step fails before the node starts any tasks.

`--cpu-bind=sockets` cycles over the job's usable sockets. `ldoms` and `rank_ldom`
cycle over its NUMA domains, falling back to sockets on a machine without NUMA.
`map_ldom:2,5` and `mask_ldom:0x24` select physical domain IDs. A mask is intersected
with CPUs available to the step. A domain with no available CPU fails the step.
If the step has fewer CPUs than its domains contain, it divides them among those domains.

`--mem-bind=local` allocates memory near the CPU that first touches each page.
`rank` cycles over the allowed memory nodes. `map_mem:2,5` and `mask_mem:0x24` use
physical NUMA memory node IDs within the effective cpuset. Add `prefer,` to use the
first selected node and allow fallback. The default `none` leaves the policy alone.
A forbidden memory node or a kernel refusal fails the launch.

Lists restart on each node and support repetitions such as `map:0*2,1*2`.
Use `verbose,` before a binding to see it on standard error. The corresponding
`SLURM_CPU_BIND`, `SLURM_MEM_BIND`, and `SLURM_TRES_BIND` variables supply defaults
to `srun`. Explicit options override them. A batch script keeps the job's full CPU and
GPU allocation, with any memory binding also reported through `SBATCH_MEM_BIND`.

## Share a card

The following describes sites with ordinary sharing settings. A site that
enables [managed pools](gpu-pools.md) reserves shared GPU access for those
pools and a matching `--gpu-sharing` request.

Shards divide a card among jobs as in Slurm: with `Gres=gpu:1,shard:96` a job that asks for
`--gres=shard:24` holds a quarter. Slurm only counts shards. With `EnforceShards=yes` in
`purr.conf`, purr ends a job when the meter reports that it exceeds its share.
The check is sampled. Leave headroom for allocations between readings.

## Fill what is idle

Mark a partition as spare, and its jobs become **guests**: they run on what others leave over, and
leave when it is needed. Everybody else is an **owner**.

```
# purr.conf
Partition=sweep  Spare=yes  GraceTime=60     # these jobs give way to all others
Partition=main   Lend=yes                    # these let guests use what they hold but do not use
```

```bash
sbatch -p sweep --gres=shard:40 --requeue sweep.sh
```

| | A guest may use | and gives it back |
|---|---|---|
| GPU time | while no owner on the card computes | within about a second: it is frozen, keeps its memory and goes on later |
| GPU memory | what nobody holds, and what owners **lend** | when somebody needs it: it is told to stop, has `GraceTime` to save its state, and goes back into the queue |
| Cores | the same | at once: the kernel runs a guest there only while the owner leaves the core idle |
| Memory and everything else | only what nobody holds | the same |

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/diagrams/guest-dark.svg">
  <img src="../.assets/diagrams/guest-light.svg" width="100%" alt="A guest waits in the queue and computes while the owners of a GPU rest. When an owner computes it stands still within about a second and keeps its memory. When somebody needs that memory it gets SIGTERM and its grace time to save, and goes back into the queue.">
</picture>

An owner that starts does not wait in line behind guests: it takes its place at once, and the guests
that are in its way leave. The jobs of a partition that does not lend are never touched, except that
a guest may sit on the shares of the card that nobody holds, and stops while they compute.

**For guests:** save your state on `SIGTERM`, or ask for another signal with `--signal`, and go on
from there when `SLURM_RESTART_COUNT` is above zero. The time a guest stands still does not count
against its time limit.

**For owners in a lending partition:** what you have never used may be in use when you suddenly
want it. `SpareMargin` stays free for that, and a guest that is in the way is sent off, but memory
that is needed faster than that is not there. That is the risk of lending. If you cannot take it,
ask for `--exclusive`, or use a partition that does not lend.

[Spare capacity](design/spare-capacity.md) has the exact rules, what is guaranteed, and what can go
wrong.

## End jobs that only hold GPUs

```
Partition=notebooks  IdleGpuWarn=30m  IdleGpuEnd=2h
```

After half an hour of inactivity the supervisor warns the job in its output. After
two hours of inactivity on all GPU nodes the controller ends the job with state
`TIMEOUT` and reason `InactiveLimit`. A batch job using
[`--save-and-yield`](preemption.md) gets a chance to save instead. It stays held
after the yield so it cannot immediately retake the idle GPU. The owner can inspect
`purr status JOBID` and use `scontrol release JOBID` when ready.

## Hosts with both GPU families

On a host with both GPU families, Purr enumerates NVIDIA cards and AMD
render devices. Slurm-compatible job and step lists keep the combined
indices. CUDA and ROCm masks use separate driver ordinals, so two devices
can both be named zero. A rank with no assignment for one of the configured
drivers receives an empty mask for it. RDMA selection uses the original
device paths. The job's kernel device fence is independent of these masks.
The [mixed-device VM](../tests/vm/hybrid.sh) checks opening the allowed
and denied device files after the workload unsets both variables.

## Slices (MIG)

An exclusive partition can request an [allocation-time slice layout](hardware-profiles.md)
from its site driver. The following configuration describes fixed devices.

A card that is divided into slices is several GPUs to purr. `slurmd -G` prints the lines for
`gres.conf`, a job can open only the devices that its slices need, and `CUDA_VISIBLE_DEVICES` names
them. This is built from NVIDIA's documentation and has not run on a divided card yet.
