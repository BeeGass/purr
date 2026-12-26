# Keeping GPUs busy

A cluster that is fully allocated is often far from busy. A notebook holds a GPU and computes for
five minutes an hour; an evaluation asked for the whole card and uses a tenth of its memory. purr
measures that, lets other jobs use it, and gives it back when it is wanted.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/gpu-dark.svg">
  <img src="assets/gpu-light.svg" alt="A reserved GPU, second by second: its owner computes a third of the time, and a guest nearly all of the rest">
</picture>

**Nothing here happens unless you ask for it.** What a job was given stays its own, unless the
administrator says otherwise for its partition.

- [See what GPUs do](#see-what-gpus-do)
- [Share a card](#share-a-card)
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

## Share a card

Shards divide a card among jobs as in Slurm: with `Gres=gpu:1,shard:96` a job that asks for
`--gres=shard:24` holds a quarter. Slurm only counts shards. With `EnforceShards=yes` in
`purr.conf`, a job that uses more GPU memory than its shards stand for is ended and told why, so
that it does not take its neighbours down.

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

After half an hour in which none of its GPUs has done anything, a job finds a line in its output
that says so, and when it will be ended. After two hours it is ended, with the state `TIMEOUT` and
the reason `InactiveLimit`.

## Slices (MIG)

A card that is divided into slices is several GPUs to purr. `slurmd -G` prints the lines for
`gres.conf`, a job can open only the devices that its slices need, and `CUDA_VISIBLE_DEVICES` names
them. This is built from NVIDIA's documentation and has not run on a divided card yet.
