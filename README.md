<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".assets/banner-dark.svg">
    <img src=".assets/banner-light.svg" width="100%" alt="purr: a cat has curled up in the one gap of a schedule where it fits">
  </picture>
</p>

<p align="center">
  <b>A Rust workload manager for a workstation or a cluster.</b><br>
  Run jobs with <code>purr</code> or its Slurm-compatible commands. Both use the same queue.
</p>

<p align="center">
  <a href="https://github.com/BeeGass/purr/releases/tag/v0.2.2">Download v0.2.2</a> ·
  <a href="#try-it">Try it</a> ·
  <a href="docs/README.md">Documentation</a> ·
  <a href="docs/migration-from-slurm.md">Moving from Slurm</a> ·
  <a href="docs/performance.md">Benchmarks</a> ·
  <a href="https://github.com/BeeGass/purr/actions/workflows/ci.yml">CI</a> ·
  <a href="LICENSE">MIT</a>
</p>

---

A single Linux machine can run purr with one binary, one daemon and no external database.
Submit a `#SBATCH` script, ask `purr why` what is holding it up, then follow its output
with `purr logs`. On a cluster, the same binary can run the controller, compute nodes
and login services separately.

## Install purr 0.2.2

| Platform | Installation | What runs there |
|---|---|---|
| [Ubuntu](docs/installation.md#ubuntu) | Download the [amd64](https://github.com/BeeGass/purr/releases/download/v0.2.2/purr_0.2.2_amd64.deb) or [arm64](https://github.com/BeeGass/purr/releases/download/v0.2.2/purr_0.2.2_arm64.deb) DEB, verify it, then run `sudo apt install ./purr_0.2.2_$(dpkg --print-architecture).deb`. | Controller, worker and client. Debian packages also cover ppc64el and riscv64. |
| [NixOS](docs/installation.md#nixos) | `nix profile add 'github:BeeGass/purr/main?dir=packaging/nix#purr'` | Static Linux binaries for x86-64 and Arm64. The guide also covers declarative installation. |
| [macOS](docs/installation.md#macos) | `brew tap beegass/purr https://github.com/BeeGass/purr` then `brew install beegass/purr/purr-bin` | Apple Silicon and Intel clients submit jobs to Linux. A [Universal2 archive](https://github.com/BeeGass/purr/releases/download/v0.2.2/purr-0.2.2-macos.tar.gz) is also available. |
| [Windows](docs/installation.md#windows) | Extract the [x64](https://github.com/BeeGass/purr/releases/download/v0.2.2/purr-0.2.2-windows-x86_64.zip) or [Arm64](https://github.com/BeeGass/purr/releases/download/v0.2.2/purr-0.2.2-windows-arm64.zip) ZIP and run `.\install.ps1` from its folder in PowerShell. | Windows commands call purr inside WSL 2. |
| [Docker](docs/installation.md#docker) | `docker pull ghcr.io/beegass/purr:0.2.2` | A disposable Linux cluster for amd64 and arm64. |

Check `purr version` after installing. The [release page](https://github.com/BeeGass/purr/releases/tag/v0.2.2)
has the versioned downloads and checksums. Package managers follow the latest published pins.

## Try it

For a disposable single-node queue, start a shell in the [container](packaging/container/Dockerfile).

```bash
docker pull ghcr.io/beegass/purr:0.2.2
docker run -it --rm ghcr.io/beegass/purr:0.2.2
```

Inside the container, run a foreground job and then follow a batch job by its ID.

```bash
purr run --cpus 1 --mem 256M --time 1m -- hostname
job=$(purr batch --cpus 1 --mem 256M --time 1m -- sh -c 'sleep 5 && echo done')
squeue -j "$job"
purr wait "$job"
purr logs "$job"
```

The default container demonstrates scheduling without enforcing host cgroup limits.
For a private Linux trial, follow [Getting started](docs/getting-started.md).
[Installation](docs/installation.md) covers Linux packages, the macOS client, Windows
through WSL 2, and a [Compose cluster](packaging/container/compose.yaml) with two compute nodes.

## What's new in 0.2.2

- **File distribution.** `sbcast` can prepare chunks once and relay them to
  the rest of an allocation. During a rolling upgrade, use `--treewidth=off`
  until all forwarding nodes and job shepherds support the new operation.
- **Controller recovery.** With replication configured, an operator can choose
  local or quorum acknowledgement. An incomplete scan cannot confirm a quorum
  write. The default remains asynchronous replication.
- **Job results and GPU accounting.** A yielding guest retains a peer's
  timeout regardless of report order. Shared GPU accounting keeps the sum of
  the attributed energy within the measured device total.

The release also includes the tools to [try purr alongside Slurm or switch schedulers](#bringing-slurm-history-with-you)
and import completed jobs and steps into an offline purr store.

## Run jobs and manage a cluster

| Task | Where to start |
|---|---|
| Check a host or prepare a cluster | [`purr doctor` and `purr init`](docs/installation.md#check-a-host-and-prepare-configuration) report readiness and generate starter files. |
| Run different components together | [Heterogeneous jobs](docs/groups.md) reserve all components in one decision. Change a job's node count with [`scontrol update`](docs/groups.md#changing-the-node-count). |
| Launch distributed programs | [PMI-2 and PMIx](docs/mpi.md) connect MPI ranks. [Step commands](docs/commands.md#run-and-watch-a-step) can broadcast files with LZ4 or forward X11. |
| Keep work running | [Services](docs/services.md) can keep spare workers. [Checkpoint and yield](docs/preemption.md) lets a job save progress and give back capacity. |
| Automate jobs and accounting | Use [versioned JSON Lines](docs/command-json.md), [REST over TLS with optional client certificates](docs/rest.md), or the [Python client](sdk/python/purr_client.py). |
| Operate several controllers or sites | [Controller failover](docs/design/format-7.md#what-survives-a-controller-failure) protects one queue. [Federation](docs/federation.md) routes work across independent clusters. |

**Upgrading an existing queue?** Back up the whole state directory first.
Like 0.2.0 and 0.2.1, purr 0.2.2 writes [store format 7](docs/design/format-7.md) and uses
[protocol 6](docs/installation.md#older-local-clients). It reads formats 1–6.
Rolling back to one of those formats requires the old backup.

Moving from Slurm starts with `purr check --config /etc/slurm/slurm.conf`.
The [command comparison](docs/benchmarks/slurm-comparison.md#cli-compatibility) recorded
185 matches and 23 deliberate differences in 208 cases. See [compatibility](docs/compatibility.md)
for the limits on flags, plugins and protocols.

## Bringing Slurm history with you

[Download and verify the installers](docs/installation.md#side-by-side-trials-and-automated-cutover)
or use the scripts in the v0.2.2 source tree. Preview either option on Linux.

```sh
sh install-coexist.sh --version 0.2.2 --user --cpus 8 --mem 16G --gpus 0 --dry-run
sh install-transition.sh --version 0.2.2 --dry-run
```

[`install-coexist.sh`](install-coexist.sh) sets up a separate queue. Use
`with-purr sbatch train.sh` to opt in while `sbatch` still targets Slurm.
[`install-transition.sh`](install-transition.sh) can drain Slurm, export
accounting, restore accounts, reservations and schedules, and resubmit waiting
batches with new IDs. The [migration guide](docs/migration-from-slurm.md#transfer-a-slurm-site)
maps the source database, job records and logs to their destinations.

For history alone, `purr import-slurm` reads a `sacct -P` export and keeps
the original job IDs. Stop the controller that owns the destination store
before importing. Keep the original output files accessible for `purr logs`.

**Before switching**, verify the backups, check the controller's actual state
directory and rehearse the [history import](docs/migration-from-slurm.md#rehearse-the-history-import)
on a private store. Leave `--purge-slurm` off while you verify the new queue.

## What a job waits for

purr schedules when resources or requests change. It reserves the cores and memory
a waiting job needs, so a smaller job can use the rest of the node without moving the
first job's planned start.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".assets/format7/latency-dark.svg">
  <img src=".assets/format7/latency-light.svg" width="100%" alt="Median command times. Running true took 2.40 ms with purr and 26.80 ms with Slurm. Listing 10,000 jobs took 7.19 and 32.13 ms, and broadcasting 1 MiB to 64 nodes took 26.16 and 39.29 ms. Slurm acknowledged a single NVMe submission in memory sooner.">
</picture>

The [Format 7 measurements](docs/performance.md#format-7-measurements) compare
development builds through Revision 13 with Slurm 25.11.2. All 64 node daemons
ran on **one host**.
The [full comparison](docs/benchmarks/slurm-comparison.md) includes tail latency, memory,
startup time and the raw tables.

### Ask the scheduler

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

| Command | What it tells you or does |
|---|---|
| `purr top` | The queue, the GPUs and the nodes on one screen |
| `purr undo` | The job you cancelled by mistake, back where it was |
| `purr why JOBID` | Find the blocker and a change that would let the job start now, or see how a finished job ended. |
| `purr gpus` | Every GPU, who holds it, and since when it has been idle |
| `purr fit` | Who asks for much more than they use |
| `purr events --follow` | Everything that happens, as lines of JSON |
| `purr shell JOBID` | A shell inside a running job |
| `purr stacks JOBID` | Where every process of a hanging job stands |
| `purr rerun JOBID` | Run a [saved bundle](docs/job-bundles.md) again with its pinned inputs |
| `purr replay` | What another configuration would have done with last month's jobs |

[More about these commands](docs/commands.md)

## Sharing a GPU

A shard reserves a fraction of a GPU. On a card configured with 96 shards, this
request asks for a quarter of the card.

```bash
purr run --cpus 4 --mem 8G --time 30m --shards 24 -- python train.py
```

With `EnforceShards=yes`, purr monitors memory use and ends jobs that exceed their
share. Separately, a partition can [lend idle capacity](docs/gpus.md#fill-what-is-idle)
to guest jobs. A guest can be frozen while the owner computes or asked to release
memory. Leave headroom for owners whose allocations grow suddenly.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".assets/format7/gpu-dark.svg">
  <img src=".assets/format7/gpu-light.svg" width="100%" alt="Four CUDA jobs finished in 1.667 s on purr shards, 2.005 s on Slurm shards and 10.006 s with sequential whole-card access. Slurm had lower single-step p95 latency.">
</picture>

In a [separate lending test](docs/performance.md#gpus) on the same RTX PRO 6000,
the owner kept 99.33% of its solo kernel rate while guests were frozen.

## What survives a restart

<img src=".assets/architecture.svg" width="100%" alt="Commands and REST share a controller. Its scheduler records events locally before dispatching work. A shepherd on the compute node supervises the job. An optional standby receives a background copy.">

The controller syncs the local write-ahead log before `sbatch` returns a job ID.
That adds work to a single submission. Under load, several submissions can share one sync.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".assets/format7/durability-dark.svg">
  <img src=".assets/format7/durability-light.svg" width="100%" alt="The paired NVMe test measured 2.96 ms per single durable submission for purr and 2.01 ms in memory for Slurm. After a controller kill purr recovered 200 of 200 acknowledged jobs and Slurm recovered zero.">
</picture>

The [crash test](docs/performance.md#durability-on-nvme) restarted the controller on
its original disk. A [standby with its own disk](docs/design/format-7.md) receives
event-driven commit pushes (`PURR_HA_SYNC_MODE=async`) or synchronous quorum-fenced
writes (`PURR_HA_SYNC_MODE=quorum`).

## Workflows and coding agents

Use a [sweep](docs/sweeps.md) to let workers claim tasks as they finish, or a
[warm pool](docs/pools.md) for repeated short requests. An [agent scope](docs/agents.md)
limits a session's budget and cleans up jobs when its lease expires. Repeating the
same request with the same key lets the caller recover from an interrupted reply.

```bash
eval "$(purr agent start fix-issue-7 --gpu-hours 4 --jobs 20 --lease 5m --while $$)"
purr agent run -c 8 --mem 16G --time 10m --key test-1f3a -- cargo test
```

## How it is checked

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".assets/format7/checks-dark.svg">
  <img src=".assets/format7/checks-light.svg" width="100%" alt="Recorded Format 7 results include 5,298 Lean theorems, 615 expected TLA+ verdicts, 2,404 workspace tests passed with 29 ignored, 208 CLI comparisons and 92 MPI checks.">
</picture>

[Lean proofs](proof/README.md) cover scheduling rules under stated assumptions.
[TLA+ models](proof/tla/README.md) explore bounded failure scenarios. Tests compare
the models with Rust, and a simulator drives the controller through failures.
[Correctness](docs/correctness.md) explains the recorded results, including 22 VM
suites and the limits of tests on a single physical GPU.

The 0.2.2 checks also cover a failure found after v0.2.1. If a guest job
is yielding when another node reaches its time limit, the order of the three
node reports should not change the timeout into a script failure. CI tries
all six orders, compares the controller with Lean and makes TLC reproduce
the old behaviour. A separate model checks that an incomplete replication
scan cannot advance a quorum acknowledgement.

## Documentation

| Use it | Run it | Look inside |
|---|---|---|
| [Getting started](docs/getting-started.md) | [Installation](docs/installation.md) | [Performance](docs/performance.md) |
| [Commands](docs/commands.md) | [Configuration](docs/configuration.md) | [Correctness](docs/correctness.md) |
| [Coding agents](docs/agents.md) | [Keeping GPUs busy](docs/gpus.md) | [Architecture](docs/design/architecture.md) |
| [Compatibility](docs/compatibility.md) | [Operations](docs/operations.md) | [Contributing](CONTRIBUTING.md) |
| [API & verification](docs/API_AND_VERIFICATION.md) | [Development checks](docs/development-checks.md) | [Slurm 25.11.2 comparison](docs/benchmarks/slurm-comparison.md) |
| [Feature coverage](docs/feature-coverage.md) | [Changelog](CHANGELOG.md) | [Security](SECURITY.md) |

## The name

A machine that runs well purrs. The letters stand for what a scheduler does all day: **P**lacement of
jobs, measuring **U**tilization, planning **R**eservations, and **R**eclamation of what sits idle.
(On POWER processors, PURR is the register that counts how much of the processor a thread has
really used.)

## Licence

[MIT](LICENSE). purr contains no code of Slurm and is not affiliated with its makers.
