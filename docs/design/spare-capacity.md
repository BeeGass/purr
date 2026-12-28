# Using what is reserved but idle

A cluster that is fully allocated is often far from busy. A job holds a GPU and computes on
it a tenth of the time; another asked for all of its memory and touches a quarter. This
document describes how purr measures that, fills it, and gives it back.

## The promise

**What a job was given stays its own, unless its partition says `Lend`.** Everything below is
off until an administrator names partitions for it.

There are two kinds of jobs. The jobs of partitions marked `Spare` are **guests**: they run on
what is left over, and leave when it is needed. All other jobs are **owners**.

| Resource | What nobody holds | What an owner holds | How it is taken back |
|---|---|---|---|
| Cores | For guests | For guests if the owner's partition lends | The kernel runs a guest there only when no process of the owner wants the core (`cpu.idle`) |
| GPU memory | For guests | Lent: what the owner has never used, less a margin | The guest has to leave, which takes time; see *What can go wrong* |
| Main memory and other counts | For guests | Never | The guest has to leave before an owner gets it |

GPU *compute* is not on this list because Slurm never divided it: jobs that hold shares of the
same GPU share its compute already. Here owners come first. A guest on a card is stopped while
an owner computes, whether that owner lends or not.

A job that was submitted with `--exclusive` never lends. If an administrator takes `Lend` away
from a partition again, guests leave what its jobs hold, within their grace time.

What an owner can notice:

- It may wait for guests to leave, at most their grace time and the time it takes to end them.
- A guest is a neighbour like any other job: it uses shared caches, memory bandwidth, and the
  second thread of a core that both are on.
- If its partition lends: when it needs more GPU memory than it ever used before, that may not
  be there in time.

## Configuration

In `purr.conf`, since Slurm would reject unknown words in `slurm.conf`:

```
# Jobs here run on what others leave idle, and leave when it is needed.
Partition=eval,sweep  Spare=yes  GraceTime=30

# Jobs here let guests use what they hold but do not use.
Partition=main  Lend=yes

# Jobs here may not sit on idle GPUs for ever.
Partition=interactive  IdleGpuWarn=30m  IdleGpuEnd=2h

SpareBelow=20      # percent of a GPU its owners may be using while a guest computes
SpareMargin=4G     # GPU memory that stays free on a card where memory is lent
LendAfter=5m       # how long a job has to run before what it does not use is lent
```

## Deciding who runs where

**Owners.** Whether an owner can start now is decided without looking at guests at all. If it
can, and guests are in its way, it goes to other nodes where none are, unless those have a
higher `Weight` than the ones it would have got. If there are no such nodes, it holds its place
from this moment on, as if it had started, so that no job behind it can take what it waits
for. Then as many guests as necessary are told to leave: the last to come first, but none
whose leaving would not help. It starts when they are gone.

A job that would start ahead of its turn has to be over before its place is needed. If guests
have to leave first, that includes the time they may take: the longest `GraceTime` of any spare
partition and two seconds. If there is no room for that, it does not start now, although it
might without guests. Otherwise the first job in the queue would pay for the time that guests
take to leave, again and again.

An owner whose partition lends has guests in its way less often. Their cores do not matter to
it, nor does their GPU memory as long as the measurements leave room for everybody's share.

**Guests** are considered after all owners, in the order of their priority. A guest starts if
there is room for it at this moment:

- *Main memory and counted resources:* what neither an owner nor another guest holds.
- *GPU memory:* the same, or what all owners of the card lend, whichever is more. On a card
  whose owners compute right now (`SpareBelow`) there is no room.
- *Cores:* what nobody holds; if that is not enough, cores of owners that lend. Two guests never
  share a core.
- Nothing that an owner is planned to use within the next minute.

Guests go to the nodes with the highest `Weight` first, and among equals to the emptiest. Owners
do the opposite, so the two meet late.

There are no plans for guests, and nobody can say when one will start. A guest that needs much
may be passed by smaller ones again and again.

**How much GPU memory is lent.** The capacity of the card, less

- the peak use so far of every owner. For the first minutes of an owner (`LendAfter`), and as long
  as nothing has been measured, its whole share counts;
- for every guest its whole share, whatever it uses;
- what processes outside of any job use;
- `SpareMargin`.

If one owner of a card does not lend, nothing on that card is lent.

**What is guaranteed,** as long as guests leave within their grace time:

- The first job in the queue gets its place when it would get it without guests, and never later
  than it was promised.
- An owner that has its place starts as soon as the guests are gone that were told to leave for
  it or for one that got its place before. That is at most one grace time, whoever comes later.
- In every pass of the scheduler the owners that start or hold a place are exactly those that
  would start without guests. There are three exceptions. Jobs ahead of their turn for which there
  is not enough time, as described above. Jobs behind one that has gone to other nodes than it
  would have without guests: those find a different cluster, for better or worse, as with any
  other choice between nodes of equal weight. And a job that names several partitions whose
  defaults differ: what is planned for it under one of them can be in its way under the next.

This is checked with random histories against a scheduler without guests
(`crates/core/src/sched/tests/hospitality/`) and in the simulator. It is not part of the Lean model.

## Measuring

One process per node, the **meter**, asks the driver what the GPUs are doing. It is a process of
its own because calls into a GPU driver may hang when a card fails, and it exists only
while there are jobs that hold GPUs. Once a second it writes a few lines of text to the node
daemon:

```
gpu /dev/nvidia0 memory 97887 used 2338 busy 37 temp 65
use /dev/nvidia0 pid 12345 used 1800 busy 30
end
```

`busy` is the percentage of the last second in which kernels ran. A line may lack what the
driver cannot tell. Two more words may follow in a `gpu` line: `clock 2400` in MHz, and `slowed` if heat
or a power limit slows the card down. `blind /dev/nvidia0` says that nobody can tell which process computes
there. NVIDIA cards are measured with NVML, AMD cards with what the kernel says in `/sys` and `/proc/<pid>/fdinfo`. A site can put a program of its own in the place of the
meter (`GpuMeter=/path/to/program`).

The node daemon finds the job of each process by its cgroup. It passes to the shepherd of each
job what that job uses, and the shepherd keeps the totals, since it lives as long as the job: GPU
time, peak memory on each card, and since when the GPUs have been idle. Every five seconds, and
at once when guests may or may not compute any more, the daemon sends a summary to the
controller.

The figures are shown where Slurm shows them (`gres/gpuutil` and `gres/gpumem` in `sacct`), in
`scontrol show job` and `show node`, and all together by `purr gpus`. The record of a finished
job keeps its GPU time and peak memory.

## Rounding and measurement

For a GPU of `M` MiB split into `P` shards, a job with `k` shards can use
`floor(k M / P)` MiB. If `F` MiB remain after the margin, other processes and
owner charges, the largest aggregate offer that can be split in any way is
`min(P, floor(((F + 1) P - 1) / M))`. The strict inequality
`k M < (F + 1) P` gives the subtraction by one. Rounding each job down cannot
increase the total. A single guest taking the whole offer realizes the bound.
With 10,000 MiB, 96 shards and 4,992 MiB available, only 47 shards fit.
The next shard would allow 5,000 MiB.

The controller disables measured lending for zero shards or less than one MiB
per shard. Only current allocations on that device can identify memory as
already charged. A duplicate report cannot create credit. A new connection
must supply fresh measurements. The [proof](../../proof/PurrProofs/Lending.lean)
assumes a fixed budget. Owners can increase their usage between samples.

## Giving back

On the node, once a second for every card with a guest:

- **Owners compute.** The guest is frozen (`cgroup.freeze`) as soon as the owners of one of its
  cards are busy for more than `SpareBelow` percent, divided by one more than the number of
  guests that computed there, since the driver gives each process an equal turn. It keeps its
  memory and loses no work. It goes on when the owners have been quiet for ten seconds. Each
  time they come back within a minute of that, the wait doubles, up to ten minutes. Frozen time
  does not count towards the time limit of the guest.
- **Somebody else computes.** Processes that belong to no job have been promised nothing, but a
  model server that runs beside the scheduler should not suffer. Guests stop for one that has
  used more than `SpareBelow` percent, or most of its turn, over the last three seconds. A
  desktop does not reach that: a browser in use was measured at 10 to 20 percent beside two
  jobs that keep the card busy, and at 1 percent beside none.
- **Memory is short.** Less than half of the margin is left on a card where more has been given
  out than there is: the last guest to come has to leave.
- **A guest uses more GPU memory than its share**: it is ended, as with `EnforceShards`.

A guest that has to leave is thawed if it was frozen, and gets its `--signal` if it asked for one,
otherwise `SIGTERM`. After `GraceTime` it is killed. The attempt is recorded as `PREEMPTED`, and
the job goes back to its place in the queue if it is a batch job that may be requeued;
`SLURM_RESTART_COUNT` tells it that it has run before. That does not depend on its exit code: a
script that saves its state and leaves with 0 wants to go on later. Only a guest that was over before
it heard keeps its own result.

## Idle GPUs

A job has idle GPUs while none of its processes runs a kernel on any of its GPUs and its GPU
memory does not change. After `IdleGpuWarn` it gets a line in its output that says so, and
what will happen when. After `IdleGpuEnd` on all GPU nodes an ordinary job
times out with reason `InactiveLimit`. A [cooperative job](../preemption.md)
is asked to save and yield, then held for release. A frozen guest cannot
trigger reclamation from that sample.

The controller publishes `gpu_idle_warning` when every GPU node reports
the same active attempt idle. `idle_ms` is the shortest reported idle time.
`warning_ms` and optional `limit_ms` give the thresholds, and `observed_ms`
timestamps the decision. `purr status` shows the last warning until another
report clears it or the attempt changes. A report that no longer establishes
job-wide inactivity emits `gpu_idle_cleared`. The node still prints its own
warning at `IdleGpuWarn`. When only the end threshold is configured, the
controller uses half of it for the structured warning. Reports normally
arrive every five seconds. Use a longer warning interval if the application
needs time to respond. An initial report can cross both thresholds.

Missing, duplicate, busy or frozen readings, or readings older than
15 seconds on any participating node, prevent idle reclamation. A warning
is historical evidence and cannot authorize reclaim on its own. Restart
requires fresh observations on every node.

## Choosing cards and nodes

- Cores are taken near the GPUs of the job (the same NUMA node), then by shared cache as before.
- Several GPUs of one job are chosen close to each other: NVLink, then the same PCIe switch, then
  the same NUMA node.
- Among nodes of equal weight, one whose free GPUs are slowed down comes last.

## What can go wrong

| Case | What happens |
|---|---|
| The driver does not answer | No guests on cards that have an owner, no lending, no idle limits. Guests that are there are frozen until it answers |
| The driver cannot tell which process computes (MIG, virtual GPUs) | The same, for as long as an owner is on the card |
| The connection to a node is lost | The node goes on freezing guests and sending them away by itself |
| The node daemon is restarted | Guests stay as they are until the first measurement, about a second |
| A guest ignores `SIGTERM` | It is killed after its grace time |
| A guest cannot be killed | As for any job: the node is drained |
| A lending owner suddenly needs more than ever before | The margin covers the first part. If the guest does not leave fast enough, the owner's allocation fails. This is the risk that `Lend` accepts |
| A partition stops lending | Guests leave what its jobs hold, within their grace time, and no new ones come |

## Not covered

MPS for running several jobs at the same time on one card, dividing cards into MIG slices as jobs
need them (slices that exist are cards of their own, see
[compatibility.md](../compatibility.md)), network and rack power as schedulable resources, and
moving running jobs. The rules above do not stand in their way.
