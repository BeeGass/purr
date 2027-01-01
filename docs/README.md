# Documentation

New here? [Getting started](getting-started.md) takes you to a first job in two minutes, without root
and next to an installed Slurm. Know Slurm already? [Coming from Slurm](migration-from-slurm.md) says
what stays as it is.

## Run jobs

| | |
|---|---|
| **[Commands](commands.md)** | `purr run` and the other plain commands, and what you can ask: why a job waits, what GPUs really do, where a job hangs |
| **[Slurm commands in depth](slurm-commands.md)** | Steps, array tasks, sockets, files for every node, and what a job used |
| **[Checking a request](request-checks.md)** | Find out before you submit: does it fit, do the paths exist, what did earlier jobs need? |
| **[Placement](placement.md)** | Say where a job may run: constraints, licences, deadlines, shorter runs that start earlier |
| **[Saving work](preemption.md)** | Jobs that make room when asked, and go on from their checkpoint |
| **[Pinned inputs](job-bundles.md)** | Run a job again with exactly the files it had |
| **[Job mail](job-mail.md)** | Be told when something starts, ends or fails |

### Many tasks, or several parts

| | |
|---|---|
| **[Parameter sweeps](sweeps.md)** | Workers that fetch the next task themselves |
| **[Warm workers](pools.md)** | Short requests without the start of a job for each |
| **[Services](services.md)** | Replicas that are kept running, with spares and batch work between requests |
| **[Heterogeneous jobs](groups.md)** | Different parts that start together, and jobs that grow and shrink |
| **[MPI programs](mpi.md)** | Which `--mpi` for which library, and what happens when a rank fails |
| **[Containers](oci.md)** and **[their images](image-staging.md)** | Rootless OCI bundles, and layers checked and spread before a step starts |

### From a program

| | |
|---|---|
| **[Coding agents](agents.md)** | Budgets, one-call runs, races between candidates, and what to write into an agent's instructions |
| **[JSON](command-json.md)** | The output of every command as versioned records |
| **[REST](rest.md)** | Slurm's paths, with TLS, tokens and client certificates |

## Use GPUs well

| | |
|---|---|
| **[Keeping GPUs busy](gpus.md)** | Start here: measuring them, sharing a card, lending what is idle, ending jobs that only hold them |
| **[Pairing](gpu-pairing.md)** | Find two jobs that get along on one card |
| **[Managed pools](gpu-pools.md)** | MPS and MIG for jobs that ask for them, with a [broker for MPS](mps-broker.md) and [layouts for MIG](mig-layout.md) |
| **[Clearing a card](gpu-scrub.md)** | Nothing of one job is left for the next |

## Look after a cluster

| | |
|---|---|
| **[Installation](installation.md)** | Packages for every system, several machines, a laptop, upgrades |
| **[Coming from Slurm](migration-from-slurm.md)** | Check, try side by side, switch with jobs and history, and go back if you must |
| **[Configuration](configuration.md)** | Which settings of `slurm.conf` count, and what `purr.conf` adds |
| **[Operations](operations.md)** | Day to day: nodes, reservations, ssh, backups, and what happens when something fails |
| **[A second controller](design/format-7.md#what-survives-a-controller-failure)** | What a standby protects, and how it takes over |
| **[Several sites](federation.md)** | One submission, placed at one of several clusters |
| **[Plugins](plugins.md)** and **[policies](policy.md)** | Your own rules for submissions and placement, in programs that cannot take the controller down |

### When you need it

| | |
|---|---|
| **[Credits](credits.md)** | Prices, budgets and cheaper hours |
| **[Tenants](tenant-isolation.md)** | Groups that must not see each other |
| **[Testing nodes](soak.md)** | New and repaired machines prove themselves before they get work |
| **[Hardware profiles](hardware-profiles.md)** | Power limits, GPU layouts and attached memory for the time of a job |
| **[Cores for the system](cpu-specialization.md)** | Keep some for everything that is not a job |
| **[Phase tracing](phase-tracing.md)** | Where the time goes between submission and the first line of output |

## Look inside

| | |
|---|---|
| **[Architecture](design/architecture.md)** | How it works, and why |
| **[Performance](performance.md)** | How fast it is next to Slurm, where it is not, and how that was measured |
| **[Controller experiments](controller-experiments.md)** | Compare 19 policies on queue latency, efficiency, estimation errors, and recovery after failures |
| **[Wide-job protection](controller-confirmation.md)** | See which jobs benefit, which wait longer, and why neither guarded policy passed the deployment gate |
| **[Correctness](correctness.md)** | Proofs, models, simulation and tests: what each of them covers, and what none does |
| **[Compatibility](compatibility.md)** | Every deliberate difference from Slurm, and everything that is missing |
| **[Contributing](../CONTRIBUTING.md)** | Please read it before you read any of Slurm's source code |

The reasons behind single parts: [spare capacity](design/spare-capacity.md),
[agent mode](design/agent-mode.md), [accounts](design/accounts.md), [access](design/access.md),
[outcomes](design/outcomes.md), [undo](design/undo.md), [plugins](design/plugins.md),
[what is stored](design/format-7.md), and [X11 and SPANK](design/slurm-bridge-adr.md).

For maintainers: [feature coverage](feature-coverage.md), the
[rules for interfaces and how CI works](API_AND_VERIFICATION.md), the
[comparison of the development builds](benchmarks/slurm-comparison.md), the
[archive of measurements](benchmarks/archive.md), and the checks of
[format 4](development-checks.md) and [format 5](format-5-checks.md).
