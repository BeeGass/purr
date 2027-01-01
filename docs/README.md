# Documentation

Start with a [private queue](getting-started.md), [install 0.2.2](installation.md) or
[check a Slurm site before migrating](migration-from-slurm.md). For an existing purr
deployment, read the [Format 7 upgrade and rollback guide](design/format-7.md).

### Use it

| | |
|---|---|
| **[Getting started](getting-started.md)** | Two minutes to a first job, without root and next to an installed Slurm |
| **[Commands](commands.md)** | `purr run` and the other plain commands, and what there is beyond Slurm: why a job waits, what GPUs really do, what happens in the cluster |
| **[Coding agents](agents.md)** | Scopes, budgets and JSON for programs that submit jobs |
| **[MPI programs](mpi.md)** | Which `--mpi` for which library, and what happens when a rank fails |
| **[Parameter sweeps](sweeps.md)** | Distribute independent work across workers with expiring leases |
| **[Warm workers](pools.md)** | Run short requests in disposable jobs or a trusted reusable backend |
| **[Elastic services](services.md)** | Start replicas, reserve spares, recover checkpoints and split batches |
| **[Heterogeneous jobs](groups.md)** | Place components together with `sbatch :`, target a component with `srun` and resize an allocation |
| **[Job mail](job-mail.md)** | Choose which events send mail and configure delivery |
| **[Request checks](request-checks.md)** | Check paths, resource shape and historical memory sizing |
| **[Pinned inputs](job-bundles.md)** | Capture and verify files, image manifests and reruns |
| **[Command JSON](command-json.md)** | Read versioned records and handle command and RPC errors |
| **[Scheduling credits](credits.md)** | Quote and limit spending on ordinary and spot work |
| **[Federation](federation.md)** | Route a submission to one site and reconcile retries |

### Run it

| | |
|---|---|
| **[Installation](installation.md)** | Packages, `purr init`, `purr doctor`, service units and upgrades |
| **[Migration from Slurm](migration-from-slurm.md)** | Check existing scripts and configuration, plan cutover and preserve rollback options |
| **[Slurm data transfer](migration-from-slurm.md#transfer-a-slurm-site)** | Rehearse `purr import-slurm` on Linux and reconcile IDs, accounting, logs and schedules |
| **[Configuration](configuration.md)** | Which settings of `slurm.conf` count, and what `purr.conf` adds |
| **[Hardware profiles](hardware-profiles.md)** | Daily power limits, dynamic GPU layouts, memory attachment and recovery |
| **[Managed GPU pools](gpu-pools.md)** | Require explicit consent for managed MPS or MIG placements |
| **[MPS broker](mps-broker.md) and [MIG layouts](mig-layout.md)** | Lease shared compute capacity or change the slice layout of a supported GPU |
| **[GPU clearance](gpu-scrub.md)** | Check a dedicated device before it returns to the queue |
| **[Pairing](gpu-pairing.md)** | Compare compatible workloads on shared devices |
| **[Node qualification](soak.md)** | Test and quarantine new or repaired nodes |
| **[Phase tracing](phase-tracing.md)** | Locate startup delays, waits and sustained low clocks |
| **[Policy workers](policy.md)** | Configure isolated submission checks, placement filters and accounting notifications |
| **[Image staging](image-staging.md)** | Distribute and check OCI content on participating nodes |
| **[OCI jobs](oci.md)** | Run a step in a rootless container bundle |
| **[CPU specialization](cpu-specialization.md)** | Set aside cores or threads on a compute node |
| **[Tenant isolation](tenant-isolation.md)** | Protected partitions, temporary identities, mutual TLS and fabric policy |
| **[Keeping GPUs busy](gpus.md)** | Measuring them, lending what is idle, ending jobs that only hold them |
| **[Placement](placement.md)** | Licences, and what a job may ask about where it runs |
| **[Preemption](preemption.md)** | Save and resume jobs, detect stalls and configure partition or QOS preemption |
| **[Operations](operations.md)** | Day to day: nodes, reservations, logging in with ssh, backups, and what happens when something fails |
| **[REST](rest.md)** | TLS, client certificates, tokens, accounting writes, YAML, events and clients |
| **[Controller failover](design/format-7.md#what-survives-a-controller-failure)** | See when a local write becomes durable and how a standby catches up |
| **[Compatibility](compatibility.md)** | Every deliberate difference from Slurm, and everything that is missing |

### Look inside

| | |
|---|---|
| **[Feature coverage](feature-coverage.md)** | Release behavior, development work, open requirements and acceptance criteria |
| **[Development checks](development-checks.md)** | Scheduler measurements, verification scope and remaining qualification work |
| **[Performance](performance.md)** | Format 7 plots, earlier results and measurement conditions |
| **[Slurm 25.11.2 comparison](benchmarks/slurm-comparison.md)** | Paired timings, CLI differences and links to the raw measurements |
| **[Correctness](correctness.md)** | Proofs, models, simulation and tests: what each of them covers and what it does not |
| **[API and verification](API_AND_VERIFICATION.md)** | Layered lint policy, API/layout/security contracts, guardrails, and external gates |
| **[Architecture](design/architecture.md)** | How it works, and why |
| **[Spare capacity](design/spare-capacity.md)** | The rules for using what is reserved but idle |
| **[Agent mode](design/agent-mode.md)** | The rules for scopes, keys and answers for programs |
| **[Accounts](design/accounts.md)** | What is kept, how limits hold jobs, and how usage and fair share are computed |
| **[Undo](design/undo.md)** | What a taken back cancellation brings back, and what it does not |
| **[Outcomes](design/outcomes.md)** | What a job records about its results, and waiting for it |
| **[Access](design/access.md)** | What the REST server, tokens and ssh logins allow, and what they do not |
| **[Plugins](plugins.md)** | Try site policies and command options without a running cluster |
| **[Slurm interfaces](design/slurm-bridge-adr.md)** | Forward X11 and port SPANK hooks to executables |
| **[Contributing](../CONTRIBUTING.md)** | Please read it before you read any of Slurm's source code |
