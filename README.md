<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/banner-dark.svg">
    <img src="docs/assets/banner-light.svg" width="100%" alt="purr: a cat has curled up in the one gap of a schedule where it fits">
  </picture>
</p>

<p align="center">
  <b>A small, fast workload manager with the commands of Slurm.</b><br>
  Your scripts and your <code>slurm.conf</code>, on a new core written in Rust,<br>
  with its scheduling rules proven in Lean and its protocol checked with TLA+.
</p>

<p align="center">
  <a href="https://github.com/BeeGass/purr/actions/workflows/ci.yml"><img src="https://github.com/BeeGass/purr/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/licence-MIT-dd5b1c" alt="Licence: MIT"></a>
  <a href="proof/README.md"><img src="https://img.shields.io/badge/scheduler-proven_in_Lean_4-257de0" alt="Scheduler: proven in Lean 4"></a>
  <a href="proof/tla/README.md"><img src="https://img.shields.io/badge/protocol-checked_with_TLA%2B-257de0" alt="Protocol: checked with TLA+"></a>
</p>

<p align="center">
  <a href="#try-it">Try it</a> ·
  <a href="docs/README.md">Documentation</a> ·
  <a href="docs/performance.md">Performance</a> ·
  <a href="docs/gpus.md">GPUs</a> ·
  <a href="docs/compatibility.md">Compatibility</a> ·
  <a href="docs/feature-coverage.md">Feature coverage</a> ·
  <a href="docs/agents.md">Coding agents</a>
</p>

---

`sbatch`, `srun`, `salloc`, `squeue`, `scancel`, `sinfo`, `scontrol`, `sacct`, `#SBATCH` lines, job
arrays, dependencies, `slurm.conf` and `gres.conf` work as you know them. Behind them is one binary.
A single machine needs one daemon and no database, no munge and no configuration file. A cluster
needs one shared key, and several clusters can use each other.

**Development tree.** The [requirements register](docs/feature-coverage.md) separates the
published 0.1.0 package from features verified on `dev` ([Format 7](docs/design/format-7.md) and
the [Purr vs Slurm 25.11.2 scorecard](docs/benchmarks/slurm-comparison.md)). The source includes
[checkpoint-aware preemption](docs/preemption.md), [shared budgets](docs/placement.md),
[MPI launch](docs/mpi.md) (`Open MPI`, `MPICH`, `MVAPICH2`, and `libpmi.so`/`libpmi2.so`),
replicated controller HA failover, enterprise TLS 1.3 / mTLS REST, `HetJob` `:` & live job resize,
and [site policies](docs/plugins.md). Use separate state
directories for trials. Back up an existing store before upgrading. The development
format reads stores 1–6 (`fixture-v1..v6`), while 0.1.0 cannot read new records.
The [format 5 checks](docs/format-5-checks.md) cover earlier clients, hardware
recovery and private Linux guests. The [format 4 checks](docs/development-checks.md#format-4-verification)
preserve the earlier measurements and their limits.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/latency-dark.svg">
  <img src="docs/assets/latency-light.svg" width="100%" alt="How long six common things take with purr, with Slurm tuned for quick starts and with Slurm as it comes">
</picture>

<sub>Medians on one machine, purr and Slurm 25.11 by turns. <a href="docs/performance.md">All measurements, and how to repeat them</a></sub>

> [!NOTE]
> **purr is young.** It has run on one workstation, in virtual machines and in a simulator, not yet
> on a large cluster. [What is missing](docs/compatibility.md#not-supported) is listed, and
> `purr check` says which settings of your `slurm.conf` it does not honour.

## Try it

A cluster in a container, on anything that runs Docker:

```bash
docker run -it --rm ghcr.io/beegass/purr
```

Or on a Linux machine, without root, next to an installed Slurm and without touching it:

```bash
git clone https://github.com/BeeGass/purr && cd purr
cargo build --release -p purr
target/release/purr daemon --state-dir ~/.local/state/purr-trial &
target/release/purr links ~/.local/lib/purr-trial
export PATH=~/.local/lib/purr-trial:$PATH

purr run --cpus 2 --mem 1G --time 5m -- hostname
srun -c2 --mem=1G hostname                              # the same, as in Slurm
```

[Getting started](docs/getting-started.md) goes on from here. [Installation](docs/installation.md)
has the packages for Debian, Ubuntu, Fedora, RHEL, openSUSE and Arch, the client for macOS, and
Windows through WSL; and it shows how to replace Slurm on a machine, how to go back, and how to run
several nodes and several clusters.

## Say what it needs, and run it

You do not have to know Slurm to use purr:

```bash
purr run --cpus 8 --mem 16G --time 1h -- pytest tests/       # waits, and returns its exit status

job=$(purr batch --cpus 16 --mem 32G --time 1d --gpu -- python train.py)
purr queue                                                   # what runs, what waits, and for what
purr logs -f $job                                            # what it prints
purr wait $job && purr batch --cpus 4 --mem 8G --time 1h -- python eval.py
```

If you do know it, `sbatch`, `srun` and the others are there with all that belongs to them, and work on the
same jobs.

## If it fits, it sits

A job starts at the moment something changes that lets it start, not at the next turn of a timer.
What a large job waits for is kept for it core by core and gigabyte by gigabyte, not node by node,
so small jobs run beside it for as long as they do not delay it.

## GPUs that work

A reserved GPU is often idle. purr measures what every card really does. If you say so for a
partition, its jobs lend what they do not use. Whoever computes on it stops within a second when the
owner is back, and leaves when its memory is needed. Sessions that only hold a GPU can be warned
and ended.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/gpu-dark.svg">
  <img src="docs/assets/gpu-light.svg" width="100%" alt="A real GPU, second by second: its owner computes a third of the time, and a guest nearly all of the rest">
</picture>

```
# purr.conf
Partition=main   Lend=yes
Partition=sweep  Spare=yes  GraceTime=60
```

[Keeping GPUs busy](docs/gpus.md) has the rest: shares of a card, memory that is lent, limits for
idle sessions, and what an owner can notice of all that.

## It explains itself

```console
$ purr why 3
Job 3 (prep, alice) is waiting.
  It waits for room in partition main.
  1 waiting job is considered before it.
  It is expected to start at 2027-01-11T22:24:32 (in 06:59:58) on n1, if nobody submits anything
  more important and every job takes as long as it may.
  That becomes possible when job 2 (report, alice) ends.
  Any one of these would let it start now:
    - a time limit of at most 05:59:00 (it asks for 08:00:00)
```

| Ask | and you hear |
|---|---|
| `purr top` | The queue, the GPUs and the nodes on one screen |
| `purr undo` | The job you cancelled by mistake, back where it was |
| `purr why JOBID` | Why a job waits, when it starts, and what would let it start now; or how it ended, and what to ask for next time |
| `purr gpus` | Every GPU, who holds it, and since when it has been idle |
| `purr fit` | Who asks for much more than they use |
| `purr events --follow` | Everything that happens, as lines of JSON |
| `purr shell JOBID` | A shell inside a running job |
| `purr stacks JOBID` | Where every process of a hanging job stands |
| `purr rerun JOBID` | The same job again, as it was, months later |
| `purr replay` | What another configuration would have done with last month's jobs |

[More about these commands](docs/commands.md)

## An accepted job stays accepted

`sbatch` answers when the job is on disk. The controller can be killed at any instant, and jobs and
their sessions go on while daemons are restarted or upgraded.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/durability-dark.svg">
  <img src="docs/assets/durability-light.svg" width="100%" alt="Of a hundred accepted jobs, how many are left when the controller is killed and started again">
</picture>

## Small

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/footprint-dark.svg">
  <img src="docs/assets/footprint-light.svg" width="100%" alt="Memory, wakeups, daemons and lines of code of purr and Slurm">
</picture>

Site [plugins](docs/plugins.md) run as separate programs.
The [measurements](docs/performance.md) are for version 0.1.0. See
[Compatibility](docs/compatibility.md) for the commands and features in this tree.

## Safe for programs

Coding agents and workflow managers submit thousands of jobs, try again when an answer is late, and
forget what they started. In [agent mode](docs/agents.md) a session gets a scope with a budget, a
lease that cleans up after it, submissions that can be repeated without running twice, and answers
in JSON. Nobody else notices any of it.

```bash
eval "$(purr agent start fix-issue-7 --gpu-hours 4 --jobs 20 --lease 5m --while $$)"
purr agent run -c 8 --mem 16G --time 10m --key test-1f3a -- cargo test
```

## How it is checked

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/checks-dark.svg">
  <img src="docs/assets/checks-light.svg" width="100%" alt="How purr is checked, in numbers">
</picture>

The scheduler is proven never to hand out anything twice and never to delay the first job in line,
and the Rust code is compared with the proven model. The protocol between controller, nodes and
clients is searched for mistakes with crashes and lost messages at every step. A simulator plays
random disasters through the real controller. What needs root runs in virtual machines, and lending
GPUs was tried on a real one. [Correctness](docs/correctness.md) says what each of these covers, and
what it does not.

## Documentation

| Use it | Run it | Look inside |
|---|---|---|
| [Getting started](docs/getting-started.md) | [Installation](docs/installation.md) | [Performance](docs/performance.md) |
| [Commands](docs/commands.md) | [Configuration](docs/configuration.md) | [Correctness](docs/correctness.md) |
| [Coding agents](docs/agents.md) | [Keeping GPUs busy](docs/gpus.md) | [Architecture](docs/design/architecture.md) |
| [Compatibility](docs/compatibility.md) | [Operations](docs/operations.md) | [Contributing](CONTRIBUTING.md) |
| [API & verification](docs/API_AND_VERIFICATION.md) | [Development checks](docs/development-checks.md) | [Slurm 25.11.2 comparison](docs/benchmarks/slurm-comparison.md) |
| | | [Security](SECURITY.md) |

## The name

A machine that runs well purrs. The letters stand for what a scheduler does all day: **P**lacement of
jobs, measuring **U**tilization, planning **R**eservations, and **R**eclamation of what sits idle.
(On POWER processors, PURR is the register that counts how much of the processor a thread has
really used.)

## Licence

[MIT](LICENSE). purr contains no code of Slurm and is not affiliated with its makers.
