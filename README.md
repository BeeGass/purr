<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".assets/banner-dark.svg">
    <img src=".assets/banner-light.svg" width="100%" alt="purr: a cat has curled up in the one gap of a schedule where it fits">
  </picture>
</p>

<p align="center">
  <b>A small, fast workload manager that tells you what it is doing.</b><br>
  For one workstation or a whole cluster. Your Slurm scripts run as they are.
</p>

<p align="center">
  <a href="https://github.com/BeeGass/purr/actions/workflows/ci.yml"><img src="https://github.com/BeeGass/purr/actions/workflows/ci.yml/badge.svg?branch=main" alt="State of the checks"></a>
  <a href="https://github.com/BeeGass/purr/releases/latest"><img src="https://img.shields.io/github/v/release/BeeGass/purr?color=dd5b1c" alt="Latest release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/licence-MIT-dd5b1c" alt="MIT licence"></a>
</p>

<p align="center">
  <a href="#try-it-in-a-minute">Try it</a> ·
  <a href="#install-it">Install</a> ·
  <a href="docs/README.md">Documentation</a> ·
  <a href="docs/migration-from-slurm.md">Coming from Slurm</a> ·
  <a href="docs/performance.md">Measurements</a>
</p>

Several people, or several programs, want the same CPUs and GPUs. purr decides who gets what and
when, holds every job to what it asked for, and starts the next one as soon as there is room. When
something has to wait, you can ask why, and the answer is one you can act on:

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".assets/terminal/why-dark.svg">
  <img src=".assets/terminal/why-light.svg" width="100%" alt="A session in a terminal. Job 3 waits. purr why 3 says that it would start now with a time limit of at most 01:59:00. After scontrol update job=3 timelimit=1:30:00 the queue shows it running at once.">
</picture>

- **It starts short jobs quickly.** In the [0.2.2 single-host run](docs/performance.md#waiting),
  `srun true` took 5 ms. For jobs submitted back to back, the time from submission
  to the first command in the job script was about 4 ms.
- **It explains itself.** Why a job waits, what would let it start, where its processes hang, who
  holds a GPU and does nothing with it.
- **It keeps GPUs busy.** Jobs can share a card, and guests can use one while its owner is away.
- **It records jobs before answering by default.** The released controller retained all acknowledged
  jobs across [24 process-crash trials](docs/performance.md#after-a-crash).
- **It is one program.** No database, no second daemon for accounts, 7 MiB of idle memory in our test. On a single
  machine it needs no configuration.
- **Programs can use it too.** JSON everywhere, a REST interface, and budgets for coding agents.

## Try it in a minute

With Docker, and nothing to clean up afterwards:

```bash
docker run -it --rm ghcr.io/beegass/purr:0.2.2
```

You are now on a cluster of one machine. Say what a command needs, and run it:

```bash
purr run --cpus 2 --mem 512M --time 1m -- echo hello   # waits, and shows the output
job=$(purr batch --cpus 1 --mem 256M --time 5m -- sh -c 'sleep 20; echo done')
purr queue            # what runs, and what waits
purr logs -f "$job"   # what it prints, until it is over
```

Know Slurm already? Then you know the rest. `sbatch`, `srun`, `squeue`, `scancel`, `sinfo` and
`sacct` work on the same jobs, and so do `#SBATCH` lines. To try purr on your own machine, without
root and next to an installed Slurm, follow [Getting started](docs/getting-started.md).

## Ask it anything

| | |
|---|---|
| [`purr why 42`](docs/commands.md#purr-why) | Why a job waits and what would let it start now, or how it ended |
| [`purr top`](docs/commands.md#purr-top) | The queue, the GPUs and the nodes on one screen |
| [`purr gpus`](docs/commands.md#purr-gpus) | Every GPU, who holds it, and since when it has been idle |
| [`purr fit`](docs/commands.md#purr-fit) | Who asks for much more than they use, and what would have been enough |
| [`purr stacks 42`](docs/commands.md#purr-stacks) | Where every process of a hanging job stands |
| [`purr shell 42`](docs/commands.md#purr-shell) | A shell inside a running job |
| [`purr undo 42`](docs/commands.md#purr-undo) | The job you cancelled by mistake, back where it was in the queue |
| [`purr rerun 42`](docs/commands.md#purr-rerun) | A job again exactly as it was, with [its input files](docs/job-bundles.md) if you kept them |
| [`purr replay`](docs/commands.md#purr-replay) | What another configuration would have done with last month's jobs |

There is more: [parameter sweeps](docs/sweeps.md) whose workers fetch the next task themselves,
[warm workers](docs/pools.md) for short requests, [services](docs/services.md) that are kept running,
and [jobs that save their work](docs/preemption.md) when asked to make room.

## Fast where you notice it

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".assets/figures/latency-dark.svg">
  <img src=".assets/figures/latency-light.svg" width="100%" alt="How long six everyday things take with purr 0.2.2, with Slurm 25.11.2 tuned for quick starts, and with Slurm as it comes. The table on the performance page has the numbers.">
</picture>

We ran the released 0.2.2 and Slurm 25.11.2 on the same eight hardware threads and XFS volume.
Each point averages two or three round medians. [Changing the storage setup](docs/performance.md#your-disk-decides)
reversed the submission result. With Btrfs on a different drive, `sbatch` took 4.66 ms with purr
and 1.26 ms with tuned Slurm. [Performance](docs/performance.md) covers admission, completion,
resource use and how to repeat the measurements. On Linux with Docker,
`just bench-slurm` runs the [strict comparison](bench/README.md#test-against-stock-and-tuned-slurm).
One slower observation in any paired round fails the test.

We also [compared 19 ways to schedule the same work](docs/controller-experiments.md).
On the mixed synthetic workload, one feedback policy cut mean wait by 8.8%.
The [six-policy follow-up](docs/controller-confirmation.md) protected wide
jobs but increased overall tail wait. Neither candidate qualified for
deployment. Run the experiments offline with `just controllers`.

## GPUs that do not sit idle

A notebook holds a GPU all day and computes for an hour of it. Mark a partition as spare, and its
jobs become guests: they compute while the owner rests, stop within about a second when the owner is
back, and go on later.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".assets/figures/lending-dark.svg">
  <img src=".assets/figures/lending-light.svg" width="100%" alt="A real GPU, second by second. Its owner computes a third of the time, and a guest most of the rest.">
</picture>

Nothing is lent unless an administrator says so. To share a card on purpose, ask for a part
of it, here a quarter of 96 shards:

```bash
purr run --cpus 4 --mem 8G --time 30m --shards 24 -- python train.py
```

purr can also [end jobs that exceed their part](docs/gpus.md#share-a-card), which Slurm only counts.
[Keeping GPUs busy](docs/gpus.md) explains all of it, and what an owner may notice.

## How it works

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".assets/diagrams/overview-dark.svg">
  <img src=".assets/diagrams/overview-light.svg" width="100%" alt="Commands and programs ask the controller. By default it syncs its log before answering. It plans and sends orders to nodes, which run jobs in control groups. An optional standby holds a copy of the log.">
</picture>

The scheduler is a pure function of what has happened: no clock, no threads, no input or output. That
makes it quick, and it makes it testable. Everything else in the program writes events to its log and
acts on them. [Architecture](docs/design/architecture.md) tells the whole story.

Each job has a small process of its own that looks after it, so jobs go on while the controller is
restarted or [upgraded](docs/installation.md#upgrades). If one controller is not enough, a
[standby](docs/design/format-7.md#what-survives-a-controller-failure) keeps a copy and takes over.

## For programs, and for coding agents

Every command can [answer in JSON](docs/command-json.md), and there is a [REST interface](docs/rest.md)
that speaks Slurm's paths, with TLS and tokens. For a coding agent, open a scope. It has a budget, and
ends with whoever opened it, together with all of its jobs:

```bash
eval "$(purr agent start fix-issue-7 --gpu-hours 4 --jobs 20 --lease 5m --while $$)"
purr agent run --cpus-per-task 8 --mem 16G --time 10m --key test-1f3a -- cargo test
```

The answer is one JSON object with the result, what the job used and the end of its output. Asking
again with the same key waits for the same job instead of starting another.
[Coding agents](docs/agents.md) has a paragraph to paste into your agent's instructions.

## How do we know that it works?

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".assets/figures/checks-dark.svg">
  <img src=".assets/figures/checks-light.svg" width="100%" alt="0.2.2 verification included 5,386 Lean theorems, 287 million states in 661 TLA+ checks, 2,595 workspace tests on each Linux architecture, 50,000 fault histories per dev PR and 208 command comparisons with Slurm.">
</picture>

A scheduler that loses jobs, or hands out the same GPU twice, is worse than none. So the rules are
[proved in Lean](proof/README.md), the protocol between controller and nodes is
[explored in TLA+](proof/tla/README.md), and a simulator drives the real controller through crashes,
lost messages and restarts. Most of the models contain a planted mistake and have to find it.
[Correctness](docs/correctness.md) says what each of these covers, and what none of them does.

## Install it

| | |
|---|---|
| **[Debian, Ubuntu](docs/installation.md#ubuntu)** | `sudo apt install ./purr_0.2.2_amd64.deb`, from the [release](https://github.com/BeeGass/purr/releases/latest) |
| **[Fedora, Rocky, openSUSE, Arch, Alpine](docs/installation.md#get-it)** | Packages for each, for x86-64 and Arm; most also for POWER and RISC-V |
| **[Nix](docs/installation.md#nixos)** | `nix profile add 'github:BeeGass/purr/main?dir=packaging/nix#purr'` |
| **[macOS](docs/installation.md#macos)**, to use a cluster from there | `brew tap beegass/purr https://github.com/BeeGass/purr && brew install beegass/purr/purr-bin` |
| **[Windows](docs/installation.md#windows)**, by way of WSL 2 | Unpack the [ZIP](https://github.com/BeeGass/purr/releases/latest) and run `.\install.ps1` |

Then start it, and let it look at the machine:

```bash
sudo systemctl enable --now purr
purr doctor
```

[Installation](docs/installation.md) goes on with several machines, checksums and upgrades.

## Coming from Slurm

Ask first what would become of your configuration. Nothing is changed:

```bash
purr check --config /etc/slurm/slurm.conf
```

You can run both [side by side](docs/installation.md#side-by-side-trials-and-automated-cutover), and
when you are ready, a script drains Slurm, takes waiting jobs, accounts and history along, and
[says how to go back](docs/installation.md#going-back). Of 208 command lines that we ran against both,
185 gave the same result, and [the other 23 are explained](docs/compatibility.md). The
[migration guide](docs/migration-from-slurm.md) leads you through it.

## Before you rely on it

purr is young. It runs a real workstation with a real GPU, and has been tried with 64 node daemons
on one machine, but nobody has told us yet about a large cluster of real ones. MIG, AMD cards and
InfiniBand are built from documentation and simulated tests. purr does not load Slurm's C plugins and
does not speak its network protocol, so the two cannot form one cluster.
[Compatibility](docs/compatibility.md) lists what is missing. If you try it on something bigger, please
[tell us](https://github.com/BeeGass/purr/issues) how it went.

## Documentation

| Use it | Run it | Look inside |
|---|---|---|
| [Getting started](docs/getting-started.md) | [Installation](docs/installation.md) | [Architecture](docs/design/architecture.md) |
| [Commands](docs/commands.md) | [Configuration](docs/configuration.md) | [Performance](docs/performance.md) |
| [Keeping GPUs busy](docs/gpus.md) | [Operations](docs/operations.md) | [Correctness](docs/correctness.md) |
| [MPI programs](docs/mpi.md) | [Accounts and fair share](docs/configuration.md#accounts-and-fair-share) | [Changelog](CHANGELOG.md) |
| [Coding agents](docs/agents.md) | [Coming from Slurm](docs/migration-from-slurm.md) | [Contributing](CONTRIBUTING.md) |

[All guides](docs/README.md), sorted by what you want to do.

## The name

A machine that runs well purrs. The letters stand for what a scheduler does all day: **P**lacement of
jobs, measuring **U**tilization, planning **R**eservations, and **R**eclamation of what sits idle.
(On POWER processors, PURR is the register that counts how much of the processor a thread has
really used.)

## Licence

[MIT](LICENSE). purr contains no code of Slurm and is not affiliated with its makers. Please read
[how we keep it that way](CONTRIBUTING.md#do-not-read-slurms-source-code) before you contribute.
Found a security problem? [Tell us privately](SECURITY.md).
