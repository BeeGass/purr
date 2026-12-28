# Feature coverage

This is the project requirements register. The historical baseline is [0.1.0](https://github.com/BeeGass/purr/releases/tag/v0.1.0). The development work below lives in one source tree. Installing the release leaves that work out. A passing configuration check, a prototype in another checkout and a documented proposal each answer different questions from an end-to-end test.

## Development since 0.1.0

The [format 5 checks](format-5-checks.md) and [earlier measurements](development-checks.md) include a matched comparison
with the release and the scope of the formal and process-level tests.

| Area | Implementation | Evidence and limits |
|---|---|---|
| A55 · Joint admission | [Heterogeneous components](groups.md) share one initial allocation decision and receive distinct job IDs. | Restart, mixed CPU/GPU shapes, licences, cancellation and deadlines are checked. The bounded placement search can miss a feasible combination. |
| A24, A48, B12 · Membership | [Services and elastic workers](services.md) support warm standby, promotion, retry backoff, checkpoint handoff and resize. [Batch balancing](services.md#balancing-an-elastic-batch) orders ranks by measured throughput. | A private three-node service restored a checkpoint and resized across restart. A second service lent GPU units, froze its guest and reclaimed memory with a scripted meter and real guest processes. External writers must enforce their own fence. Physical GPU behavior remains unqualified. |
| C10, E29 · Prices | [Spot pricing and quotes](credits.md) reserve the full requested cost with a ceiling and settle on charged elapsed time. | Concurrent clients, arrays, failed admissions, requeue and restart are checked. Prices are site-defined internal credits over UTC time windows. |
| A47, C11 · Hardware checks | [Soak and quarantine](soak.md) gate new or repaired nodes on host memory, thermal and collective checks. | Private daemons and simulated failures cover refusal, timeouts, bad evidence and restart. The collective goes over controller connections. GPU and multi-host interconnect qualification remain open. |
| D29 · Pull scheduling | [Leased sweep tasks](sweeps.md) let available workers pull array elements and retry abandoned claims. | Checks include an expired live worker, late receipt, worker death, concurrent tasks and restart. The controller fences results. Application side effects require idempotency. |
| B30 · Coalescing free capacity | [Checkpoint moves](preemption.md#checkpoint-defragmentation) require both site and job consent and a trial placement for the whole set. | An actual two-node batch script saved and resumed on the other node. Tests cover stale acknowledgements, restart and unavailable destinations. Only cooperative single-node jobs can move. No physical accelerator island has been benchmarked. |
| A73, B29 · Hardware management | [MIG layouts](mig-layout.md) and [CXL pools](hardware-profiles.md#shared-cxl-memory) belong to the selected attempt. Width and backing constrain placement. A verified attachment increases usable memory within the grant. | Linux guests used simulated device libraries and real cgroups. An unsettled attempt survives eviction and bars conflicting reconfiguration. Physical power, MIG and CXL operation remain unqualified. |
| A78 · Image staging | [Layer fan-out](image-staging.md) verifies content, uses peers and repairs missing copies. [Rootless OCI execution](oci.md) consumes an explicitly selected local bundle. | A four-node test exercised relay loss and repair. A guest ran rootless `runc`. Publisher authentication and general OCI runtime compatibility remain outside these mechanisms. |
| D10, D11 · Pairing and headroom | [Workload profiles](gpu-pairing.md) compare measured per-device counters. [Managed pools](gpu-pools.md) and the [MPS broker](mps-broker.md) check ownership, fresh headroom, limits and static SM partitions. | A real daemon received scripted samples. The optional broker was tested with kernel cgroups and driver stand-ins. Full per-process hardware counters depend on the driver or site meter. Throughput and tail behavior on physical cards remain open. |
| D14, E10 · Warm workers | [Worker pools](pools.md) support fresh overlays, disposable tenant jobs or explicit reuse of a trusted program. [GPU clearance](gpu-scrub.md) gates dedicated whole-card partitions on independent erase and readback. | Tests cover separate UIDs, generations, death, false readback and a simulated replacement GPU. Protected tenant workers use CPUs. Physical sanitization and end-to-end GPU latency remain unqualified. |
| A72, B11, D26, D27 · Data and power | [Storage budgets and measured placement](placement.md#data-traffic-and-temperature) include metadata rates, NVMe MiB, dataset affinity, active link reservations, inlet and GPU temperature, queue delay and power profiles. | A two-node job chose the cached input and held a competing metadata request. Controlled reports check switch occupancy, reconnect, expiry, replay and learned peaks. Physical throughput, network paths and temperature improvements are unmeasured. |
| A25, E27 · Configuration and commands | [One validated TOML document](configuration.md#one-toml-file) and [versioned JSON Lines](command-json.md) with operation names, typed refusals and remediation. | Structured control failures preserve reasons and report a lost acknowledgement without retrying the order. Real command and schema tests cover redaction and scopes. Selected response fields are projected. Legacy output, application streams and private helper protocols keep separate contracts. |
| B23 · Federated routing | [Federation](federation.md) combines peer summaries of capacity, queue pressure and data locality with a durable home binding, authenticated receipt, staging and cancellation. | Two-site tests cover simultaneous admission, stale data, restarts, one-way failure and reconciliation. Direct authenticated observations expire in six seconds. Only the home can change the binding. There is no automatic failover. |
| B24, E31 · Tenant isolation | [Tenant declarations](tenant-isolation.md) default to mandatory partition coverage. Separate UIDs, namespaces, ephemeral SPIFFE identities, mutual TLS, cgroup eBPF and timed packet rules restrict access. | Two trust domains in a Linux guest exercised live withdrawal, expiry and UID reuse. The built-in provider is for IP gateways. Physical InfiniBand PKeys, external gateways and deployment remain site responsibilities. |
| A79, E30 · Pinned inputs | [Job bundles](job-bundles.md) can carry selected files and directories with a manifest and checked rerun, including dirty inputs. | The submitting user chooses the inputs. A full machine state, container runtime and external services remain outside that selection. |
| A84 · Recorded placement | [Paired windows](operations.md#comparing-recorded-dispatches) compare policy choices at the same state. [Continuous mode](operations.md#continuous-event-replay) carries decisions forward and computes wait, fairness and allocated CPU and fractional GPU time. | A 512-job simulation and private WAL cases cover dependencies, drains and limits. Admissions and observed service durations are fixed. Missing durations, imputed times and unsupported histories are explicit. It cannot predict physical GPU busy time on an untried policy. |
| C9 · Verified results | [Small immutable artifacts](commands.md#purr-artifact) support dependent jobs that require a verified digest, byte count or row count. | Scope, ownership, replay, requeue and manual field forgery are tested. Ordinary outcome fields still rely on the job's own reports. |
| A10, A13, A15 · Accounts and policy | [Associations, QOS, priority, usage, limits and fair share](design/accounts.md), `sacctmgr`, `sshare`, `sprio`, `sreport` and [preemption](preemption.md) by partition or QOS. | Tests cover holds, scope stops, requeue, inheritance and age slot transfer. Priority age limits leave a job runnable. Suspension as a displacement policy and gang scheduling remain open. |
| A11, A14 · MPI and steps | [PMI-1/2 and PMIx](mpi.md), `KillOnBadExit`, `sstat`, `sattach`, multi-program steps, task hooks, node selection, `sbcast` and `srun --bcast`. | Real MPICH and Open MPI ranks ran in three Ubuntu containers. A three-node process test checked failure of a rank and the command override. Physical multi-host hardware, X11 and dynamic spawn remain open. |
| A12, D13 · Task placement | [CPU, NUMA memory and GPU binding](gpus.md#binding-tasks-to-gpus-cpus-and-memory) plus [NIC locality](placement.md#cpu-gpu-and-rdma-locality), PCIe paths, NVLink, per-task masks and optional HCA binding. | Sparse steps and kernel memory policy are covered. Synthetic VM devices exercised cross-switch selection, active port loss, remapped ranks and denial of an adjacent MIG device. Physical vendor and fabric checks remain open. |
| A10, A13, A54 · Placement | [Layered location limits](placement.md#limits-on-distinct-locations), switches, blocks, licences, feature constraints, deadlines, per-node CPU and temporary space minima, [physical package limits and GPU groups](commands.md#physical-socket-placement). | Small exhaustive checks, restart, backfill and changed topology tests. Direct and nested VM steps checked physical CPU masks and reversed synthetic device ordinals. Socket reservations conservatively protect all CPUs on a node. |
| A10 · Batch and array controls | [Retry and holds](configuration.md#retrying-a-batch-script), [dependencies](commands.md#wait-for-array-tasks), [task and step selectors](commands.md#select-array-tasks-and-running-steps), [process listings and notices](commands.md#find-a-process-or-notify-a-job) and [queue order](commands.md#reorder-pending-jobs). | Tests cover task updates, retry cancellation without duplicate usage or step records, release clocks across restart, a remote prolog and atomic priority adjustments. |
| A23, D28 · Launches and reads | [Relay trees](operations.md#launch-forwarding) forward launch data and [owner cancellation](operations.md#cancellation-forwarding). Readers share a per-turn snapshot and bounded listing cache, look up known arrays by ID and discard abandoned queries. | Three-node tests cover disrupted relays and direct recovery. Older participants and other signals use direct delivery. [Repeated 50,000-query trials](development-checks.md#concurrent-reads-and-cancellations) cover up to 5,000 unrelated tasks. No hard isolation or 10,000-host result. |
| A72, B11, D26 · Shared capacity | [Partition domains](placement.md#shared-power-and-bandwidth-budgets) reserve declared power, storage and network demand, including per-job floors. | Tests cover overlapping budgets, reload, held charges through release, licences and backfill. Physical switch programming remains site-specific. |
| A14, A20, A22, B35 · Recovery | Format 5 can recover stores 1–4. [Earlier clients](installation.md#older-local-clients) retain limited local batch, queue and control operations. [Event cursors](commands.md#purr-events) survive restart. | Four earlier clients and store generations have fixtures. Unsupported requests and unrepresentable answers return version errors. Unknown frames can close the connection. Development snapshots sharing a format number can differ. Back up state before upgrading. |
| A15, A22, E31 · Access | [REST and JWT](rest.md), [accounting reads](rest.md#accounting), licence usage, fair shares, scoped tokens and [SSH adoption](operations.md#logging-in-to-nodes-with-ssh). | Tests exercise scoped, local and peer rights. Ordinary jobs retain Unix user rights. Tenant partitions have a separate identity policy. Native REST TLS and Slurm wire compatibility remain open. |
| A37 · Extensions | [Isolated filters and validators](policy.md), socket RPC, committed accounting notifications, [site plugins](plugins.md) and an [optional Lua adapter](../packaging/lua/README.md). | Four VM cases exercised fresh Wasm instances, approval subsets, timeouts and reload. Isolated checks follow trusted rewrites and sizing. Socket peers and executable plugins are trusted. Accounting delivery is best effort. |
| B17, B18, D12 · Progress and yielding | [Progress, checkpoint intervals, stalls, save acknowledgements, restart and idle reclaim](preemption.md). | A real batch script saves, releases its resources for a higher tier and resumes. Monitoring excludes explicit suspension and reported guest freezes. The controller trusts application reports and cannot verify saved bytes or useful work independently. |
| C9, C12, C16–C18, C20, C21 · Job tools | [Preflight and sizing](request-checks.md), [selectors](commands.md#select-array-tasks-and-running-steps), outcomes, [exact rank debugging](commands.md#debug-in-the-live-runtime), stacks, undo and dashboards. | Exact debugging pins the live owner, process, cgroup, filesystem root and supported namespaces. Remapped OCI roots, foreign namespaces, scoped or privileged jobs and inaccessible state are refused. |
| C19, A49, A66, A67, A79, E30 · Diagnosis and replay | Indexed logs, [phase traces and provenance](phase-tracing.md), [resource counters](commands.md#resource-counters-in-sacct) and [pinned bundles](job-bundles.md). Branch evidence includes program, scope generation and assigned device profiles even without phase timing. | VM cgroup tests, real PMI waits, replacement during recovery and simulated GPU measurements are covered. A host toolkit can differ from the one the application loads. A matching profile does not prove the same physical board or equal clocks. |
| D10, D12, D33 · GPU policy | [Borrowing and idle reclaim](design/spare-capacity.md), [explicit managed pool selection](gpu-pools.md) and active MPS lease checks. | VM tests exercise a silent broker, suspended workers and synthetic MIG device permissions. Sites without a managed pool keep the existing ownership policy. Physical MPS and MIG, tenant sanitization and owner growth under load remain unqualified. |
| E10 · Temporary storage | [Private per-job temporary directories](configuration.md#private-temporary-storage) with a shared size limit on each node. | Disposable VM tests cover same-user jobs, forced process death, namespace cleanup and quotas. No pre-warmed VM or general cross-run device sanitization guarantee. |
| E14 · Races | [Outcome conditions](agents.md#winning-on-a-measured-outcome) and `--race-group` with `--cancel-losers-on` bind to an existing owner, opening and winning rule. | [Process measurements](agents.md#race-cancellation-latency) cover the last of 15 exits, reader contention and restart. Storage stalls and disconnection prevent an unconditional deadline. |
| E11, E30 · Reuse and provenance | [Agent content cache](agents.md#sharing-a-successful-check) for clean Git inputs or a specified directory, with an explicit context identifier. | Checks include concurrent callers, scope separation, retries, dirty trees, changes while queued and restart. Success reuse expires at one hour or job eviction. External tools and data must be versioned by the caller. This is a result cache for pure work, without artifact restoration. |

In the detailed inventory below, the **Development** column describes this source tree. The last column preserves the evidence behind the release assessment. Use this development table and the follow-up table for newer behavior. No production switch, site-policy change or release is implied by an entry here.

## Operational distinctions

- Device fencing, counting shards, enforcing a per-job GPU memory threshold, and lending an owner’s unused reservation are separate controls. A spare partition alone can use unreserved capacity. Borrowing reserved capacity requires consent from the owner partition. Exclusive jobs do not lend.
- An owner can grow faster than a guest releases memory. Size the safety margin for the workload. Separate a test with an emulated GPU from [measurements on a physical GPU](performance.md#gpus).
- A healthy configuration check reports settings the program understands. It cannot establish command parity or real hardware enforcement. In 0.1.0 the launch parser refuses PMI-2, PMIx, licences, task counts per GPU, multi-program launches, broadcast, OCI containers and X11. It warns that QOS, GPU and memory binding, and switch count requests have no effect.
- Peer selection routes a job to one cluster. Federation pins one permanent logical key to one destination. Elastic workers can replace a rank. An automatically elected hot standby remains open.

## Reading the tables

The five groups cover all 67 bullets from the original inventory. Each ID combines the group and original source line. **Yes** means the primary behavior is implemented for the documented scope. **Part** means a substantive requirement is missing. **No** means the feature is absent. Historical source references refer to the release or the named development branch at the time of the audit. The development column is an implementation assessment. Real hardware, performance and deployment acceptance are separate.

The release has 9 Yes, 29 Part and 29 No entries. The current source has 63 Yes, 4 Part and 0 No entries. These categories measure coverage of this inventory only. The features overlap and differ greatly in scope. The counts cannot estimate a percentage of Slurm parity, implementation effort, throughput or defect detection.

## A. Compatibility, architecture and operations

| ID | Request | 0.1.0 | Development | Release evidence and original gaps |
|---|---|---|---|---|
| A10 | Slurm commands and batch semantics | Part | Part | Nine command aliases, directives, job variables, arrays and dependencies. Option, reservation and array-selector gaps remain. See `docs/compatibility.md` lines 40–52 and 112–144. |
| A11 | MPI launch and rank lifecycle | No | Yes | The release launches tasks and forwards I/O and signals, but refuses PMI-2 and PMIx. The `pmi` branch adds these paths with library and failure-mode limits. |
| A12 | Linux cgroup v2 and hardware isolation | Part | Yes | CPU sets, memory and device fencing are available with privileges and configuration. Socket/NUMA binding and full vendor coverage are missing. Existing MIG slices were tested with synthetic data. |
| A13 | Backfill, topology, priority and preemption | Part | Yes | Event-driven reservations, generic constraints and GPU locality ship. Fair share and fabric placement are separate local changes. General policy preemption is missing. |
| A14 | Rolling upgrades with jobs alive | Yes | Yes | Per-run shepherds let jobs and sessions survive daemon replacement. Three mixed-version cases passed locally from the release to the accounts implementation, including a new step in an existing job. |
| A15 | Accounting and authentication integration | Part | Yes | Durable history and `sacct`, local kernel credentials and encrypted peer links ship. JWT and SSH adoption are on the access implementation. No general Munge authentication replacement for Slurm clients, full billing or Slurm wire interoperability. |
| A19 | Controller write ownership and read snapshots | Yes | Yes | One state machine applies mutations. Copy-on-write snapshots and worker threads serve large queries. Queue load still affects latency. See `crates/ctld/src/reader.rs` and `docs/performance.md` lines 65–81. |
| A20 | Transactional storage and replay | Yes | Yes | Write-ahead log, snapshots, durability before acknowledgement, recovery and versioned history. See `crates/store/src/{writer,snapshot,recover,format}.rs`. Replicated consensus remains separate. |
| A21 | Memory-safe message handling | Yes | Yes | Rust types, bounded framing and typed decoding in `crates/net/src/{wire,conn}.rs` and `crates/core/src/ids.rs`. A security certification would require separate evidence. |
| A22 | Typed protocol and native API | Part | Yes | Typed messages and version checks exist. The command JSON interface has exceptions. HTTP is local to the access implementation. No released gRPC service. |
| A23 | Asynchronous fan-out and backpressure | Part | Yes | Nonblocking connections and bounded buffering ship. Adaptive tree relays, degraded-path routing and measured performance at 10,000 physical nodes are absent. |
| A24 | Elastic allocation and GPU failure handling | No | Yes | No live shrink, growth or replacement of a failed member. Requeue starts a new attempt. |
| A25 | Unified validated configuration | Part | Yes | `purr check` and the typed parser validate multiple files. No unified TOML or YAML alternative with complete cross-file checks. |
| A37 | Isolated, programmable site extensions | No | Yes | Built-in executable hooks ship. The plugin implementation adds an out-of-process JSON protocol, with no delivered node plugin runtime or sandboxed policy language. A process boundary alone does not confine plugin privileges. |
| A47 | Node and fabric health assessment | Part | Yes | `HealthCheckProgram` runs at registration and periodically if enabled. The site program must handle the findings. No full launch and post-failure fabric assessment. See `crates/node/src/health.rs`. |
| A48 | Automatic spare-node replacement | No | Yes | No live membership replacement or `--spares`. A spare partition runs lower-priority jobs on idle capacity. |
| A49 | Stragglers and degraded hardware | Part | Yes | GPU slowdown and clock telemetry and node timeouts exist. No general Xid/ECC, collective-stall or fabric diagnosis and remediation. |
| A54 | Fabric domain constraints | Part | Yes | Feature expressions and local GPU scoring ship. The placement work adds static switch, block and counted constraints. Full multi-layer NIC, fabric and power-rack placement is missing. |
| A55 | Atomic heterogeneous job groups | No | Yes | Only ordinary allocations get all their nodes together. Multi-component admission and joint placement are missing. |
| A60 | Read-only scheduling explanation | Yes | Yes | `purr why` runs scheduling logic on a copy. See `crates/core/src/sched/explain.rs` lines 101–156. |
| A61 | Actionable bottleneck suggestions | Yes | Yes | The scheduler can suggest concrete resource and time changes. See `crates/core/src/sched/explain.rs` and `crates/cli/src/why.rs`. |
| A66 | Distributed tracing for the job lifecycle | No | Yes | The usability work adds OTLP attempt spans and metrics. End-to-end spans through prolog, MPI startup and collectives are missing. |
| A67 | Per-job CPU, memory and GPU accounting | Part | Yes | CPU time, RSS and memory peaks, OOM outcomes, GPU memory, busy time, slowdown and clock samples. No complete page-cache split, CPU throttling and energy accounting. See `crates/core/src/job.rs` lines 277–349. |
| A72 | Facility power budgets | No | Yes | No rack, row or cluster wattage ledger or admission rules. |
| A73 | Time-dependent power caps | No | Yes | No policy-driven RAPL or GPU cap control. |
| A78 | Peer image distribution | No | Yes | No node-to-node image transfer or shared layer cache. Shipping purr as a container is independent of OCI job launch. |
| A79 | Reproducible job bundles | No | Yes | The usability work retains scripts, options, environment and a commit label. It does not preserve the code or an immutable container image and all resolved site state. |
| A84 | Historical policy replay | Part | Yes | `purr replay` compares wait times from job history. Dependencies, constraints and user limits are omitted. Full event-by-event policy, fairness and GPU replay is missing. See `docs/operations.md` lines 80–93. |

## B. Services, resilience and federation

| ID | Request | 0.1.0 | Development | Release evidence and original gaps |
|---|---|---|---|---|
| B11 | I/O bandwidth and data locality | No | Yes | No dataset placement, NVMe cache residency or shared storage-rail scheduling. Generic resource counts and the local licence branch can model a fixed token pool only. |
| B12 | Services co-scheduled with batch work | No | Yes | No native deployment lifecycle with capacity lent between service requests. Long-lived jobs and external server reservations do not provide this. |
| B17 | Checkpoint-confirmed save and yield | No | Yes | A guest may receive a signal and a grace interval. No checkpoint ID, acknowledgement, durable validation or restart contract. |
| B18 | Progress-aware scheduling | No | Yes | No job progress channel feeding verified iterations per second, stall action or checkpoint-aware preemption. |
| B23 | One federated queue | No | Yes | `-M` selects a destination among independent peers. No shared job identity, data staging or routing by fabric and dataset across sites. See `docs/design/architecture.md` lines 293–309. |
| B24 | Tenant identities and isolation | No | Yes | No per-job ephemeral network identity, SPIFFE or InfiniBand partition isolation. The local access tokens control requests and do not isolate submitted code. |
| B29 | On-demand hardware partitioning | No | Yes | Static MIG configuration exists. No runtime MIG profile creation, CXL pool attachment or disaggregated accelerator allocation. |
| B30 | Live defragmentation | No | Yes | No checkpoint migration to coalesce topology domains for a waiting job. |
| B35 | Resumable typed event feed | Part | Yes | `purr events --follow --since` exposes cursors and job, node, partition and scope changes. Only the latest 16,384 entries since controller startup are buffered. A gap requires resynchronizing. See `crates/ctld/src/feed.rs` and `docs/commands.md` lines 195–203. |

## C. Economics and everyday use

| ID | Request | 0.1.0 | Development | Release evidence and original gaps |
|---|---|---|---|---|
| C9 | Outcome-based dependency graph | No | Yes | The usability work adds `purr outcome` and `afterif` using job-reported values. It does not independently verify the files, checksums or metrics behind them. |
| C10 | Dynamic credits and spot pricing | No | Yes | No credit market or time-sensitive pricing. Scopes budget resource time. |
| C11 | Fleet chaos and soak state | No | Yes | Fault simulation and health hooks exist. No repair-to-burn-in workflow controlling when real nodes can rejoin. |
| C12 | Submission-time right-sizing | Part | Yes | `purr fit` shows usage retrospectively. The usability work adds terminal hints after submission for memory and time. No automatic resizing or comprehensive CPU/GPU recommendation policy. |
| C16 | Human-readable units, host lists and globs | Part | Yes | Durations, decimal and binary sizes and bracketed host ranges ship. No universal glob handling or identical grammar for every option. |
| C17 | Interactive debugging and rank stacks | Part | Yes | The release opens an overlapping step. It cannot enter the selected rank’s exact live runtime. |
| C18 | Preflight checks | Part | Yes | Local path and executable checks, CRLF refusal and impossible request checks exist. Remote paths, policy waiting and strict plain commands differ. See `crates/cli/src/{launch,sbatch}.rs` and `crates/core/src/machine/submit.rs`. |
| C19 | Indexed, searchable logs across ranks | No | Yes | `purr logs` reads batch files and `srun` can label lines. Live `sattach` on the step tools does not provide retained indexing or rank, node, severity and regex queries. |
| C20 | Undo cancellation | No | Yes | Development adds `scancel --undo JOBID`, `purr undo` and a configurable `UndoWindow`. A waiting batch retains its position and priority. A cancelled running batch starts from scratch. |
| C21 | Interactive terminal dashboard | No | Yes | The usability work implements `purr top` with queue, resource and GPU views. The released client has separate listing commands. |

## D. GPU use and load balancing

| ID | Request | 0.1.0 | Development | Release evidence and original gaps |
|---|---|---|---|---|
| D10 | Placement on measured GPU headroom | Part | Yes | Per-process memory and busy samples, margins and opt-in lending exist. Tensor-core and HBM-bandwidth models, MPS and dynamic MIG packing are absent. See `crates/node/src/{meter,cards}.rs`. |
| D11 | Pair complementary workload profiles | No | Yes | No historical compute, memory, PCIe or NVLink profile matching. |
| D12 | Idle allocation reclamation | Part | Yes | `IdleGpuWarn` and `IdleGpuEnd` can warn and end inactive jobs. No checkpoint handshake or automatic downgrade. Neither timer is set in the proposed site configuration. |
| D13 | NUMA, PCIe and NVLink affinity | Part | Yes | `crates/core/src/sched/locality.rs` scores links, PCI and NUMA proximity, nearby cores and slowdowns. Exact GPU, CPU and NIC binding across sockets remains incomplete. |
| D14 | Pre-warmed GPU workers | No | Yes | No persistent clean CUDA contexts, model warm-up pools or verified reset between short jobs. |
| D26 | Congestion-aware fabric placement | No | Yes | Static fabric constraints can express placement preferences. Live bandwidth reservations and routing over cooler paths are missing. |
| D27 | Thermal and power-balanced packing | Part | Yes | Slowdown flags affect device scoring. No rack-level power, inlet temperature, heat and load model for fleet placement. |
| D28 | Read/write split under query load | Part | Part | Large queries run on local snapshot workers. No read replicas or evidence of isolation under the suggested 50,000-query storm. See `docs/performance.md` lines 65–81. |
| D29 | Work-stealing sweeps | No | Yes | Job arrays are scheduled centrally. No worker pull queue with rebalanceable task leases. |
| D33 | Opt-in GPU sharing | Part | Yes | Spare and lending decisions are opt-in by partition. Exclusive jobs do not lend. No automatic policy-selected MPS or MIG packing. See `crates/core/src/cluster.rs` lines 198–220. |

## E. Agent workloads

| ID | Request | 0.1.0 | Development | Release evidence and original gaps |
|---|---|---|---|---|
| E10 | Ephemeral sandbox pools | Part | Part | `--throwaway` overlays a working directory per job. No pre-warmed VM pool, cross-run GPU/RAM scrubbing guarantee or general isolation. User namespaces can be unavailable. |
| E11 | Idempotency and content caching | Part | Yes | A user-supplied `--key` deduplicates within retention and capacity limits. No automatic immutable result cache keyed by input contents. See `docs/design/agent-mode.md` lines 57–67. |
| E12 | Hierarchical budgets and circuit breakers | Yes | Yes | Nested CPU/GPU-hour budgets, partitions, job limits, a rolling one-minute rate limit and an identical-failure stop. The rate algorithm differs from the token-bucket example. |
| E13 | Orphan cleanup through leases | Yes | Yes | A connection or watched PID keeps a scope present. Expiry cancels its jobs. Presence leases restart when the controller restarts. See `docs/design/agent-mode.md` lines 39–52. |
| E14 | Speculative races | Part | Part | `--first-wins` cancels the other jobs on success. No arbitrary metric or latency predicate, or verified millisecond cancellation bound. |
| E27 | Universal versioned JSON and errors | Part | Yes | Selected paths expose `purr/1`, error codes and remedies. Explicit formatting, some commands, application streams and RPCs have different contracts. See `docs/agents.md` lines 78–94. |
| E28 | Submit, wait and return bounded output | Yes | Yes | `purr agent run` gives a single CLI call with job result, resource use and an output tail of 8 KiB by default and 64 KiB at most. Internally it submits and watches, without a single-RPC guarantee. |
| E29 | Dry-run queue and cost quote | Part | Yes | Agent `--test-only` reports estimated start, wait, resource-seconds and remaining budget. No monetary or credit burn rate. |
| E30 | Reproducible per-branch audit trail | Part | Yes | Scope, key, command, commit label and hardware or driver data are available. No guaranteed source snapshot, dirty-tree digest, full toolkit inventory or identical-hardware replay. |
| E31 | Enforceable scope-limited credentials | No | Yes | Release scopes and the gate guard against accidents. The access implementation adds scope-limited JWTs for controller access. Submitted code still has the Unix user’s rights. See `docs/agents.md` lines 113–127 and the access implementation design lines 50–66. |

## Requests expressed in tables and follow-up messages

The first list’s architecture table (lines 28–32) maps to A19–A25 and A37. The fourth list’s table (lines 20–23) adds [telemetry-guided rank mapping and elastic batch-size hints](services.md#balancing-an-elastic-batch). This requires an elastic service whose workers report the same unit of work. Its other rows map to A23 and D26–D28. The fifth list’s comparison (lines 17–21) maps to E10–E14 and E27–E31. Thousands of simultaneous agents and 10,000 physical nodes remain unqualified.

The original project goals include a smaller, faster Rust scheduler, Lean proofs, TLA+ models, MIT distribution, peer clusters, optional agent mode, benchmarks, documentation and packages. See [performance](performance.md), [correctness](correctness.md), [installation](installation.md) and [compatibility](compatibility.md).

The second milestone adds the following requirements and details. This explicitly includes items beyond the 67 bullets. The open-ended request for “the rest of Slurm” has no exhaustive option-by-option or plugin-by-plugin acceptance inventory. The release’s [known differences](compatibility.md) alone disprove complete parity.

| Area | Current development behavior | Remaining scope |
|---|---|---|
| Accounts and priority | Import, export, account trees, limits, QOS, multifactor priority, accrual limits and decay. | Full reporting, node-state history and general energy billing. |
| General preemption | `preempt/partition_prio` and `preempt/qos` with requeue or cancellation. Trial placement checks actual constraints before a victim is signalled. | Suspension and gang scheduling, broader queue selection, large victim sets and performance under load. |
| MPI | PMI-1/2 and PMIx through libpmix. A site can enable step-wide termination after rank failure. | Physical multi-host testing, dynamic spawn and jobs connecting to each other. |
| Step commands | `sstat`, `sattach`, `squeue --steps`, `scontrol wait_job`, multi-program steps, task hooks, placement, `sbcast` and `srun --bcast`. | X11, more attachment modes and compression, `scrontab` and `strigger`. |
| Plugins | Trusted executable hooks, isolated Wasm filters and validators, socket policy, accounting notifications, offline tests and Lua. | Broader callback and field coverage, durable accounting delivery and native SPANK compatibility. |
| Licences and placement | Local licences, static and measured fabric placement, per-node CPU floors, GPU task shapes, CPU, GPU, memory and HCA binding. | Remote licence providers, in-place resizing of arbitrary jobs, physical qualification and burst buffers. |
| REST and SSH | Selected REST reads and job actions, account, QOS, association, TRES, licence and fair-share queries, scoped tokens and SSH adoption via `pam_exec`. | Additional write endpoints, native TLS, SSH namespace integration and X11. |
| Operator and user tools | Top, undo, rank shells, stacks, pinned bundles, artifact gates, conditional outcomes, size hints, OTLP export and indexed logs. | Application-specific instrumentation, arbitrary container namespaces and causal replay of changing workloads. |
| Availability and execution | Controller recovery, job supervisors, peer commands, private temporary storage, CPU-only rootless OCI bundles and static configuration. | Standby, federation authority failover, cloud and dynamic nodes, power saving, broader container specifications and device integration. |
| Command additions | [Core and thread reservations](cpu-specialization.md), [delegated batch identity](commands.md#submit-for-another-identity), [mail](job-mail.md), [configuration export](commands.md#export-the-accepted-configuration) and [operator restart](commands.md#controlled-node-restarts). | See [documented differences](compatibility.md#not-supported). These features have site and authorization requirements. Notification delivery and physical restart still require site qualification. |

The original design deferred Raft, gRPC, a Wasm-only plugin policy, tree fan-out, credit markets, inter-node image distribution, power budgets and network-level eBPF or InfiniBand isolation. The development tree offers optional Wasm and socket policies, forwarding, credits, peer layers, power limits and tenant controls. It has no replicated consensus or gRPC service.

## Acceptance checks for new implementations

These checks preserve the original acceptance targets, including measurements or hardware trials still outstanding. The evidence table above records which parts have been exercised.

| ID | Acceptance check |
|---|---|
| A24 | Grow, shrink and replace a device in an active allocation. A client using an expired membership view must be unable to use a device that has changed owners. |
| A48 | Fail one node during a multi-node run. Reserve and validate the spare, update every affected rank and restore a confirmed checkpoint without a second allocation of the failed node's resources. |
| A55 | Admit a heterogeneous group with separate CPU, GPU and memory requests. All components must acquire their resources in one decision or none can launch, including after a crash. |
| B12 | Supervise a long-lived service, replace a failing replica, lend its idle capacity and reclaim it under rising demand. Measure service response time while guests yield. |
| C10 | Quote and settle credits at varying prices. Concurrent reservations, partial completion, cancellation and replay must conserve the balance. |
| C11 | Keep repaired and new nodes out of production while memory, collective and thermal checks run. Failures and restarts must preserve quarantine until all required probes pass. |
| D29 | Let workers pull array tasks. Kill a worker, expire its lease, redistribute the task and reject a stale completion from the former holder. Compare the completion tail under skew. |
| B30 | Coalesce a fragmented topology by checkpointing and moving smaller jobs. Lost acknowledgements or unavailable destinations must preserve the old checkpoint and prevent duplicate execution. |
| A73 | Exercise time-of-use GPU and CPU caps in a controlled hardware test. Restore prior caps after cancellation or failure and measure the impact on the protected workload. |
| A78 | Stage a content-addressed image across nodes with a failed relay and corrupted layer. Verify the content before any task can run and measure duplicate transfers. |
| B29 | Change the hardware partition or memory attachment at allocation time, observe the requested layout, and recover from a failed reconfiguration without affecting a neighboring job. |
| D11 | Compare complementary GPU workload pairing to a matched baseline. Use measured compute, memory and interconnect profiles, and report both utilization and tail latency. |
| D14 | Reuse warmed workers for short jobs. Prove isolation of the next tenant after crashes, verify cleared memory and compare startup latency with a cold process. |
| B23 | Submit one identity to two independent sites through a network partition. Check routing, data staging, cancellation and reconciliation without double execution or double charging. |
| B24 | Issue temporary identities to mutually untrusted tenants and exercise network and fabric isolation. Revocation must prevent access even if a process outlives its allocation. |

## Follow-up on the seven format 4 gaps

The original seven partial entries are retained here to make changes auditable. B24, B29 and C17 now implement the primary behavior within the stated Linux profiles. Their wider hardware and runtime acceptance checks are still required. The [additional requests](#requests-expressed-in-tables-and-follow-up-messages) remain separate.

| ID | Current boundary | Evidence needed to close it |
|---|---|---|
| A10 | The [command differences](compatibility.md) include refused options, deliberate changes and settings with no effect. | Map each remaining workflow to its options, exit status, environment, resources, refusal and retry behavior. Compare public command behavior on matched configurations, including overlapping arrays, reservations and dependent jobs across upgrades. |
| B24 | [Linux tenant gateways](tenant-isolation.md#linux-tenant-gateways) bind a generation to one isolated address, timed ports and a pinned cgroup. New connections and existing sessions were tested separately. | Repeat on separately administered sites, including external credential withdrawal. An InfiniBand site needs a generation-aware subnet manager provider and physical PKey tests. |
| B29 | [Allocation-time MIG](mig-layout.md) on already enabled devices and [pooled memory](hardware-profiles.md#shared-cxl-memory) on already provisioned Linux regions. The adapter can online blocks and roll back its own verified prefix. | Verify actual layouts and usable bytes, interrupted writes, recovery, isolation of neighboring allocations, hot-remove failures and hardware limits. No fabric decoder or switch provisioning is supplied. |
| C17 | [`sdebug --exact`](commands.md#debug-in-the-live-runtime) works for a live task leader, including a supported rootless child namespace. The original alongside mode is distinct. | A launcher whose payload lives in another process, including the restricted OCI runtime, needs its own authenticated runtime integration. There is no fallback to a guessed PID or a host shell. |
| D28 | [Snapshot reads](performance.md#reader-handoff-and-reuse) reuse immutable job tables, move query work off the scheduling path and bound publication. Loaded measurements still show scheduling impact. | Repeat with client churn, many independent users, slow storage and varying cache temperature. Report scheduler and reply distributions separately. No universal zero-impact claim. |
| E10 | [Disposable workers](pools.md) get fresh storage. Tenant workers also get independent credentials. A [dedicated GPU](gpu-scrub.md) requires a site erase and verification pair. An attestation can only report what that pair measures. | Check physical RAM, mapped memory and GPU state across real cross-user reuse. Exercise all interruption points and measure cold, warm and replacement latency for the actual workload. |
| E14 | [Race measurements](agents.md#race-cancellation-latency) include the last of 15 losers under reader traffic, restart and delayed sync. No permit to reuse resources is inferred from an order being sent. | State a service objective and fault model. Measure durable decision, delivery and process exit during congestion and link loss. An unbounded storage or connection delay cannot satisfy a fixed end-to-end deadline. |

## Behavior still absent

Every original bullet now has a development implementation covering at least part of the request. The **Part** entries remain open. The acceptance checks above stay in force, including those requiring real hardware or a production workload.

## Acceptance criteria

A development entry is ready for release when the same binary accepts the command and configuration, enforces the requested behavior, reports refusals and produces the intended result after restart. Tests should cover failure, cancellation and concurrent use. For stored records, exercise old fixtures through recovery, append and a second restart. For messages, check a mixed-version deployment with old supervisors still running.

For a scheduling change, state the objective and its constraints explicitly. Use a small exhaustive reference to check choices, prove the mathematical claim in Lean and explore interleavings and failure paths in TLA+. Give bounds and assumptions with every result. Check throughput, tail latency, memory and utilization on representative workloads before claiming an improvement. A proof of a model does not measure performance or establish equivalence to an entire compiled program.
