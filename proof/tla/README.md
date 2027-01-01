# The protocol in TLA+

Models of how the controller, the nodes, the clients and the log behave under
crashes, lost messages, requeues and faults, checked with TLC, and a check that
the real controller (`crates/core`) behaves as the model says.

```
just model                   # or proof/tla/check.sh for the complete suite
proof/tla/check.sh quick    # without the largest: what every change has to pass on GitHub
proof/tla/check.sh NAME     # one configuration, NAME.cfg
```

Each line of output names a configuration, the verdict it must give and the one
it gave; for a mutant also the verdict of the same bounds without the mutation.
The logs of the last run are put into `logs/`. Passing verdicts are cached by
content hash (`tla2tools.jar`, scripts, transitive `.tla` dependencies, `.cfg`,
and `crates/core` for trace checks) under `TLA_CACHE_DIR` (default
`~/.cache/purr-tla`; pass `TLA_NO_CACHE=1` for a cold run or `TLA_CACHE_DIR=`
to disable caching). Needs Java and `tla2tools.jar` (`TLA2TOOLS`), and cargo
for the traces.

## Full Models workflow

The weekly and manual **Models** run starts from the same `.cfg` files as
`just model`. It runs TLC afresh, including all ten configurations marked
`\* slow` on line two. The regular pull request suite still uses `quick`.

| Work | Execution |
|---|---|
| 10 slow configurations | One runner per configuration, with four TLC workers for exhaustive positive searches. Each gets 3 GiB of heap and 9,000 seconds, except `Purr_3node` which gets 8 GiB and 18,000 seconds. |
| 668 other configurations | Four runners start the longest measured cases first. Each runs up to four single-worker TLC processes. The weights come from previous CI timings and only affect placement. |
| 15 trace checks | A separate runner uses the existing trace driver. It checks three real controller settings and twelve deliberately broken builds, with 300 traces per setting and the same seeds. |

`Purr_3node` can have more than eleven million pending states. TLC compresses
its disk queue and keeps removing consumed queue files by disabling periodic
checkpoints for this search. The runner discards its scratch directory after
each search and never resumes it. The workflow prints the end of the TLC log
to distinguish timeouts from counterexamples and show the final statistics.

The 678 configurations in this checkout include 472 mutants. Each mutant and its unmodified
control stay together, and both must return the expected verdict. The aggregate
job reads every runner's saved output, reconstructs the expected names from the
checkout, and rejects missing or repeated results, wrong counterexamples and
missing or failed controls. It also requires every runner to have succeeded.
The verdict files remain available as workflow artifacts for 30 days.
There are 693 named results and 1,165 TLC invocations including the controls.
The quick suite omits only the ten slow searches, leaving 683 named results.
These are inventory counts. The released 0.2.2 evidence covers the earlier
646 configurations and 15 traces.

[RecoveryGuard](RecoveryGuard.tla) models a backup made before another
commit, a same-boot restart, a stale generation, broken runtime files, and a
two-worker launch barrier. Its five mutants must each fail the named property.
The reachability check requires a healthy launch. StoreFiles retains separate
turn-early controls with zero and one intervening foreign writer, exercising
both the missing-commit and mixed-history counterexamples.

To inspect the plan, run `python3 -B scripts/model_shards.py matrix` at the
repository root. After downloading the verdict artifacts into one directory,
run `python3 -B scripts/model_shards.py verify DIRECTORY` on the same revision.
For local comparisons, `TLC_WORKERS` accepts one through four, defaulting to one.
It applies only to slow exhaustive configurations expected to pass. The cache
key includes the number of workers actually used. Simulation depth, walk
counts, mutant controls and trace generation remain unchanged.

| File | What it is |
|---|---|
| `Core.tla` | The controller as a function: inputs to events and effects, `State::apply`, recovery. Operators carry the names of the Rust functions |
| `Purr.tla` | The world around it, the invariants and the liveness properties |
| `Trace.tla` | Follows recorded runs of the real controller |
| `tools/` | `tracegen`, which drives `Core` with random faults, and `trace.sh` |
| `Purr*.cfg` | One per configuration; the first line says what it must give |

## Quorum acknowledgements during a failed scan

[QuorumScan](QuorumScan.tla) models the gap between a local write and a
confirmed replication scan. It starts with a known directory identity. The
scanner captures the requested generation before listing the key and WAL.
A new write can arrive before the scan finishes. Only evidence for the
captured generation can release a quorum wait. The asynchronous mode may
publish locally while the scanner retries.

The [safe search](QuorumScan_safe.cfg) explored 4,232 distinct states to
depth 27. It covers two generations, an extra write at counter exhaustion,
two eligible files and at most one injected fault. Progress assumes weak
fairness of the scan steps and recovery from a transient fault or shutdown.
The [missing-directory mutation](QuorumScan_mutant_missing.cfg) must produce
a publication without certified bytes. A [recovery witness](QuorumScan_reach.cfg)
requires a racing write, failure, retry and stale replay. A separate
[asynchronous witness](QuorumScan_async.cfg) reaches a local publication
without a quorum confirmation. All 13 mutations have unmodified controls.

The model assumes that a completed transfer stands for quorum confirmation
of its file contents. The [Rust bridge tests](../../crates/ctld/src/ha/daemon_bridge/tests/scans.rs)
exercise real directory replacement, a short read and restoration with a
two-controller fixture.

## Accounting and report order

Four models reproduce failures from the post-release checks and test the
boundaries of the corrections. Their safe configurations require progress
under weak fairness. Each mutation must violate its named invariant, then
pass with the mutation removed. A witness checks that a particular state is
reachable by asking TLC to refute the invariant that rules it out.

| Model | Bounds and intended outcome | Safe states / depth | Cases |
|---|---|---:|---:|
| [PlacementBounds](PlacementBounds.tla) | Enumerate node sets on four hosts, including the two-node preference in seed `75003619`. Enforce the width cap, distinguish per-node and group CPU charges, and try an affordable ordinary placement before waiting. | 3,986 / 2 | 7 |
| [HistoryWindow](HistoryWindow.tla) | Two array tasks, five clock values and an independent observation time. An immediate read must include a waiting task without inventing age. | 90 / 7 | 4 |
| [GuestReports](GuestReports.tla) | All six report orders for three ranks, five peer outcomes and two script exits. The terminal history record must include every rank and preserve natural failures. | 220 / 5 | 4 |
| [ClientReports](ClientReports.tla) | Two interactive ranks, both delivery orders, with or without an earlier controller disconnect. A spontaneous loss first means cancellation. A peer timeout outranks an acknowledgement. | 14 / 5 | 5 |

Run these 20 configurations and their 11 unmodified controls independently.
The five reachability cases are included in the 20.

```bash
cd proof/tla
configs=(PlacementBounds_*.cfg HistoryWindow_*.cfg GuestReports_*.cfg ClientReports_*.cfg)
TLA_CACHE_DIR= TLA_NO_CACHE=1 ./check.sh "${configs[@]%.cfg}"
```

See the [Lean statements and Rust comparisons](../README.md#accounting-and-event-order)
for the arithmetic assumptions and the exact cases compared with executable code.

## Resource and recovery models

These small models have their own initial states and fairness assumptions. They run
in both the quick and full suites. The separate controller trace tests target
`Core.tla`. A passing trace result does not check refinement to the models below.

| Model and safe configuration | Scope | Counterexamples that must be found |
|---|---|---|
| [Attempt recovery](AttemptRecovery.tla) · [bounds](AttemptRecovery_safe.cfg) | Hold, release, cancellation and crash after one completed attempt | Lost or reset eligibility time, inherited measurements or duplicate accounting |
| [Site summaries](SiteSummary.tla) · [bounds](SiteSummary_safe.cfg) | Advisory placement, stale site hints and a durable home decision | Stale hints, skipped validation, guessing, replay or an unapproved second destination |
| [Structured control](StructuredControl.tla) · [bounds](StructuredControl_safe.cfg) | Three administrative operations, denial and lost acknowledgements | Unauthorized action, optimistic success, masked failure or replay |
| [Group](Group.tla) · [bounds](Group_safe.cfg) | Atomic allocation and recovery of multiple components | Partial start, early launch, leaked or forgotten reservations |
| [Membership](Membership.tla) · [bounds](Membership_safe.cfg) | Surviving peer, leader, replacement, shrink and checkpoint recovery | Old or removed rank accepted, premature start, lost checkpoint |
| [Balance](Balance.tla) · [bounds](Balance_safe.cfg) | Rank reordering after a new save with current progress | Stale or expired plan, absent confirmation, old joins retained, plan survives a resize |
| [Relocation](Relocation.tla) · [bounds](Relocation_safe.cfg) | Saving, cleanup and placement on a different node | Early release, stale receipt, competing demand or lost checkpoint |
| [Pressure](Pressure.tla) · [bounds](Pressure_safe.cfg) | Reservations, live samples and controller recovery | Double charge, early release, forgotten reservations, stale telemetry |
| [Fanout](Fanout.tla) · [bounds](Fanout_safe.cfg) | Staging content through a relay, verifying all recipients and repairing a miss | Trusting unverified data or launching with missing receipts |
| [Launch relay](LaunchRelay.tla) · [bounds](LaunchRelay_safe.cfg) | Direct fallback racing delivery, disconnection and cancellation | Duplicate execution, mismatched payload, withdrawn or disconnected grant |
| [Cancellation relay](CancelRelay.tla) · [bounds](CancelRelay_safe.cfg) | Two non-root nodes, one disconnection and one controller crash. Progress assumes fair retries, reconnection and eventual supervisor completion. Three witnesses reach two-hop delivery, direct repair and recovery. | False or stale proof, repeated order, release on receipt, retained authority after disconnection, missing retry or missing reconciliation. |
| [Receipts](Receipts.tla) · [bounds](Receipts_safe.cfg) | Publication and journal continuity | Early acknowledgement, stale or reused receipt, false claim or gap |
| [Read batch](ReadBatch.tla) · [bounds](ReadBatch_safe.cfg) | Two viewers, filters and protocol versions with overlapping turns and delayed durability | Wrong viewer, filter, protocol, snapshot or premature reply |
| [Reader lifetime](ReaderLifetime.tla) · [bounds](ReaderLifetime_safe.cfg) | Three connections and two workers with concurrent dequeue, disconnect and shutdown. Fair workers eventually finish the finite queue. | Retained snapshots after disconnect or stop, dispatch after close, or a worker running an abandoned slot |
| [Guest reclaim](GuestReclaim.tla) · [bounds](GuestReclaim_safe.cfg) | An emergency notice races a checkpoint, cancellation or crash. Idle decisions require both nodes. | Stale or foreign notice, premature acknowledgement, missing receipt, lost cancellation |
| [Stragglers](Stragglers.tla) · [bounds](Stragglers_safe.cfg) | One device and one collective with pauses, retry and restart | Duplicate, lost, stale or paused warning, samples carried over a pause |
| [Sweep leases](SweepLease.tla) · [bounds](SweepLease_safe.cfg) | A retryable work item and competing claims | Duplicate, expired or obsolete receipt, reset claim generation |
| [Warm pool](WarmPool.tla) · [bounds](WarmPool_safe.cfg) | Reuse following a reset or retirement after a failure | Wrong owner, stale reply, skipped reset or invalid reuse |
| [Backing clearance](Attachment.tla) · [bounds](Attachment_safe.cfg) | A grant outlives its process, job entry and connection. Reconfiguration and new external effects wait for durable release. Recovery assumes the original generation, intact evidence, fair re-probes and successful readback. | Missing or stale authority, partial teardown, eviction, delayed launch, silent re-enrollment, volatile publication and moving a live profile, pool or host. The no-retry variant stalls forever after a busy reply. |
| [Memory scheduling](MemoryFabric.tla) · [bounds](MemoryFabric_safe.cfg) | Two jobs share three units, a shrink and a possible offline owner. | Width, debt, lost member, early capacity release and forgotten allocation. |
| [Node restart](Reboot.tla) · [bounds](Reboot_safe.cfg) | One ticket, duplicate delivery, receipt sync, independent kernel boot, one crash and a health result. Fair idle, durable sync and deadline handling eventually reach a decision. | Busy issuance, premature delivery, replay, delayed execution, same boot, superseded success, stale ticket and expired result. A lost command can end blocked. |
| [Reader publication](ReadBarrier.tla) · [bounds](ReadBarrier_safe.cfg) | A winner and loser, continuous readers, a possible restart and reconnect. | Early order or reply, stale cache and progress under eventual storage and transport service. |
| [Commit modes](CommitModes.tla) · [disk](CommitModes_disk.cfg), [crash](CommitModes_crash.cfg), [fast](CommitModes_fast.cfg) | Two submissions on two nodes, one crash of the controller and one power cut, in each `CommitMode`. A node keeps what it runs and what it has to report. | A number given to two jobs, an answer that the kernel does not have, an early order or confirmation, an attempt started twice after a power cut or a requeue, and a start before every node was heard. |
| [Files of the store](StoreFiles.tla) · [kept in memory](StoreFiles_early.cfg), [synced](StoreFiles_synced.cfg) | Five commits through the front files, the log, history files and a snapshot, with two crashes at any step, also of the recovery, one power cut, failed writes and an older program in between. | A file emptied too early or removed before the log has it, commits kept behind a gap or mixed with those of another program, and a snapshot that names history which is not synced. |
| [CPU reservations](Specialization.tla) · [bounds](Specialization_safe.cfg) | Two cores with SMT, a site reservation, override, a nested step and a competing allocation. | Check mask, accounting, interference and recovery after configuration change. |
| [Network lease](TenantNetwork.tla) · [bounds](TenantNetwork_safe.cfg) | Two generations of one UID with timed rules, a retained TCP session and a failed withdrawal. | Opening early, obsolete withdrawals, persistent sockets, established traffic after expiry and reuse before cleanup. |
| [Job notifications](Mail.tla) · [bounds](Mail_safe.cfg) | One durable message with three attempts. | A crash after delivery can lose the receipt. Provider idempotence is a separate assumption. |
| [Device layout](MigLayout.tla) · [bounds](MigLayout_safe.cfg) | Two allocations, a preserved instance and separately verified GPU and compute instance transitions. | Unrecorded operations, stale authority and deleting unrelated devices. |
| [Rootless OCI](Oci.tla) · [bounds](Oci_safe.cfg) | A protected runtime starts after cgroup and identity checks. | Host fallback, unsafe hooks, stale request, early launch, escape and debugger admission. |
| [GPU clearance](GpuScrub.tla) · [bounds](GpuScrub_safe.cfg) | Two owners and one card, a crash during entry, use or exit, a surviving process, recovery and quarantine. Progress assumes fair cleanup or failure detection. | Wrong owner, busy device, foreign host, stale challenge, incomplete readback, lost obligation and early return. Separate witnesses reach cross-owner recovery and quarantine. |
| [Soak](Soak.tla) · [bounds](Soak_safe.cfg) | Two members, two rounds of four stages, one restart and one fault. Progress assumes fair delivery and operator repair. | Early promotion, stale or duplicate votes, retaining progress across restart, and a resume bypass. The witness requires promotion after both a restart and a failure. |
| [Equipment](Equipment.tla) · [bounds](Equipment_safe.cfg) | Two successive owners, one peak transition, one crash and one operation failure. Progress assumes eventual repair and cleanup. | Premature release, a stale restore, unverified startup, lost durable intent and an ignored cap. Recovery must remain reachable after failure, crash and a peak change. |
| [Tenant](Tenant.tla) · [bounds](Tenant_safe.cfg) | Two attempts reuse one numeric identity with distinct generations. One crash is possible. Progress requires withdrawal and cleanup to finish. | Unconfined startup, accepting an old or expired credential, forgetting withdrawal on restart, and releasing an ID before reaping. The witness includes a fresh identity after a crash. |
| [Device affinity](DeviceAffinity.tla) · [bounds](DeviceAffinity_safe.cfg) | Two or three possible ports, partial registration evidence, intersected application masks, a link change before binding, a remapped physical device and a legacy supervisor. Fair refresh and resolution end in launch or refusal. | Ignoring masks or missing evidence, trusting stale ports, using the wrong driver ordinal, forcing an unrequested binding and silently downgrading on an old node. |
| [Rank shells](RankShell.tla) · [bounds](RankShell_safe.cfg) | Lookup races a retry, rank exit, job cancellation and shell cleanup. Under fair admission, job end, reaping and retirement, the child exits and the parent retires. | Losing owner authorization, admitting an old attempt or unsupported supervisor, retaining a live shell beyond the target, killing a sibling and retiring the parent early. |
| [Exact debugging](DebugRuntime.tla) · [bounds](DebugRuntime_safe.cfg) | One pinned runtime, one command, one orphan and a sibling. Fair admission, revocation and reaping eventually close a revoked session. Kernel checks are represented by their outcomes. | Ten controls cover owner, foreign runtime, host privilege, reused or stale identity, cgroup fallback, sibling loss, missed adoption, early completion and lingering after revocation. Separate witnesses reach launch and orphan adoption. |
| [Usage accounting](UsageAccounting.tla) · [bounds](UsageAccounting_safe.cfg) | One whole GPU, two owners, a shared or unknown state, two steps or ambiguous attribution, a cumulative counter, one redelivery after durable commit. Fair close, delivery and confirmation eventually retire the report. | Shared-device charging, stale baselines, counter regression, invented step ownership, applying a report twice and confirming before durability. |
| [MPS broker](MpsBroker.tla) · [bounds](MpsBroker_safe.cfg) | Two requests contend for one provisioned SM slot. Route and memory verification, socket loss, fencing, deletion and an uncertain cleanup can intervene. Fair processing eventually concludes both requests. | Double assignment, a premature grant without either readback, an early release, missed fencing and an interlock cleared after a failed cleanup. Both jobs using the same slot in turn is the witness. |
| [GPU mode](GpuMode.tla) · [bounds](GpuMode_safe.cfg) | One allocation, an existing MIG instance or a 50-unit MPS request, partial occupation, admission, suspension, daemon restart and broker withdrawal. Fair progress concludes the attempt. | Implicit consent, wrong user, distributed sharing, missing device fence, stale or absent measurements, oversubscription, forgetting the charge on reconnect and continuing on a revoked lease. The witness revokes a suspended run across restart. |
| [Socket groups](Sockets.tla) · [bounds](Sockets_safe.cfg) | Two packages, two devices, four CPU positions, changed registration and a narrowed step grant. A witness runs after reconnect with fewer CPU positions. | Seven controls cover missing evidence, missing fence, unequal GPU counts, occupied CPUs, widening a narrowed grant, exceeding a task cap and exposing a remote device. |
| [Policy](Policy.tla) · [bounds](Policy_safe.cfg) | One queued decision, a deadline, one lapse, reload and subject change, and an independent accounting sink. Fair time, expiry and commit deliver a decision even if a worker is silent. | Accepting malformed or late decisions, crossing an authorization lapse, reload or subject change, full-data projection and observing before commit. A witness leaves the sink unresponsive after commit. |
| [Candidates](Candidates.tla) · [bounds](Candidates_safe.cfg) | Two filters, three original nodes, a new node at reload, a possible profile change, hard restrictions and arbitrary availability. A fair evaluation either places or waits. | Combining approvals by union, losing the subset on recovery, including a new or changed node, dropping hard or live constraints or using a free fallback. A witness places across recovery and reload. |
| [Undo](Undo.tla) · [bounds](Undo_safe.cfg) | One pending or running batch job, optional cleanup, one restart, one repeated cancellation and a zero or two-tick window. Fair time and cleanup eventually finish. | Repeating a cancellation, restarting or finishing cleanup must not renew the window. A missing timestamp and an exact-cutoff request must not restore a job. The witness includes a successful restoration. |
| [Phase traces](Phases.tla) · [bounds](Phases_safe.cfg) | Two successive attempts with two ranks, a controller observation, one replay, one stale report and one duplicate. The first attempt has room for one rank, the next for two. Fair progress archives both attempts. | Accepting stale or duplicate reports, carrying observations across attempts, ignoring the opt-in or capacity and losing durable evidence on replay. The witness covers a restart, stale report and duplicate in a complete recorded history. |
| [Budget](Budget.tla) · [bounds](Budget_safe.cfg) | Three jobs, a shared storage rail and a rack. The model permits a restart and licence edits. Fair closure, release requests and final reports empty the pools. | Ignoring a floor, releasing early, dropping reservations at a licence edit or forgetting a claim on restart. The witness needs every job to finish and a restart. |
| [Credits](Credits.tla) · [bounds](Credits_safe.cfg) | Two users of one balance, five credits, two prices, two ticks per attempt and up to one retry per job. Fair closure, cancellation and final reports empty outstanding reservations. | Checking a stale quote, releasing before cleanup or forgetting a hold at restart. The witness includes a retry, restart, a debit and both terminal jobs. |
| [Pairing](Pairing.tla) · [bounds](Pairing_safe.cfg) | Two device candidates, a learned job type, an optional fresh sample and one restart. Given a fair choice, the scheduler selects an eligible candidate. | Cross-user profiles, stale messages, exceeding capacity and losing history on restart. The witness reaches the complementary device after restart. |
| [Federation](Federation.tla) · [bounds](Federation_safe.cfg) | One immutable authenticated job, two sites, repeated deliveries, a break and a crash. Fair retries after healing eventually reach admission or a cancellation fence. A charge represents one admission reservation. | Moving a pin, losing a receipt, accepting past a fence, charging again or skipping staging. The witness needs admission, a crash, healing and fencing. |
| [Provenance](Provenance.tla) · [bounds](Provenance_safe.cfg) | One selected input set, a changed workspace, a restart, damage and repair. Fair capture, save, repair and launches eventually reach two executions. | Rescanning at save time, using live files, accepting stale verification, following a link or printing private fields. The witness reaches a replay with an edited workspace, verification, repair and a restart. |
| [Sizing](Sizing.tla) · [bounds](Sizing_safe.cfg) | Two identities, five successes, a quote racing an error, a restart and one submission. Time remains inside the veto window. Fair admission eventually decides. | Implicit consent, crossing templates, incomplete data, stale quotes, lost vetoes and ignored floors. Witnesses exercise reduction and full-size admission after an out-of-memory event. |
| [BatchNodes](BatchNodes.tla) · [bounds](BatchNodes_safe.cfg) | Two required nodes and one ineligible candidate. Start hooks finish separately, with a possible requeue or termination during observation. Fair responses eventually yield a decision. | Bypassing a node minimum, accepting stale or early replies, checking one node only, and succeeding after termination. Witnesses recover on a new attempt and stop after cancellation. |
| [Accrual](Accrual.tla) · [bounds](Accrual_safe.cfg) | Three jobs and two users, a common maximum tightened once, one restart, a retry and three ticks. Fair release and launch drain the queue. | Ignoring user, group or eligibility checks, forgetting age at restart, carrying age to a retry or crediting a wait outside the grant. The witness includes a start without an age slot. |
| [Journal](Journal.tla) · [bounds](Journal_safe.cfg) | Six log positions, five visible changes, three retained entries, one subscriber and at most one crash. Fair appends, commits and reads eventually catch up. | Publishing before durability, dropping filters, silently skipping lost history and forgetting the journal after a crash. The witness delivers every permitted position. |
| [Continuous replay](Timeline.tla) · [bounds](Timeline_safe.cfg) | Two policies on three jobs, one slot, a drain and one dependency. Both reach a complete comparison window. A witness moves the first owner's release from clock 4 to 8. | Applying a factual release to a new grant, charging usage twice, starting on a drained slot, skipping the dependency or charging an idle interval. |
| [Lending](Lending.tla) · [bounds](Lending_safe.cfg) | One GPU and a fixed measured budget. Pending returns stay charged, invalidation prevents admission, and fair close, request and return actions empty the GPU. | Early subtraction of retiring claims, rounding before multiplication, stale admission. The reuse witness needs both a return and a refresh. |
| [Checkpoint](Checkpoint.tla) · [bounds](Checkpoint_safe.cfg) | Three attempts, one save in flight and at most one crash. Under weak fairness of request, finish and restart, the chain terminates or is held. | Early release, stale evidence and dropped cancellation. The reachability case requires recovery through a crash. |
| [Preempt](Preempt.tla) · [bounds](Preempt_safe.cfg) | One request for two units, one protected job, two small jobs and one larger exempt job. The exemption can expire, a reservation clears and the controller can lose volatile orders once. Progress assumes eventual unlock and fair dispatch, reporting and start. | Premature reuse, insufficient or excessive displacement, and a protected victim. The witness requires both small jobs to report after a decision across a restart. |
| [HA failover](HaFailover.tla) · [bounds](HaFailover_safe.cfg) | Three-node active/standby WAL replication with `Epochs == {1, 2}` and `Indices == {1}` (`32,163` states, `pass`). | Stale-epoch node acceptance (`NodeRejectsStaleEpoch`), split leaders (`SingleLeaderPerEpoch`), and non-majority commit (`CommittedMajority`). All three mutants fail TLC with `without: pass`. |
| [Dynamic nodes](DynamicNodes.tla) · [bounds](DynamicNodes_safe.cfg) | Bounded dynamic node join, drain, safe eviction, power-save suspend/resume, burst-buffer staging, and remote license checks (`41` states, `pass`). | Unsafe remove, launch on draining/suspended node, and double reservation. All three mutants fail TLC with `without: pass`. |
| [Read replicas](ReadReplica.tla) · [bounds](ReadReplica_safe.cfg) | Primary writes (`seq` 0..3) and backfill `planned` updates (0..2), two asynchronous read replicas with out-of-order/duplicate snapshot delivery, client `ReadRouter` health marks + causal `min_seq` barrier with primary fallback, and `ReadBatch` `(seq, planned)` cache reuse (`69,960` states, `pass`). | Stale replica reads (`CausalReadYourWrites`), regressed snapshot publication (`ReplicaSeqMonotonic`), and ignoring `planned` updates in cache reuse (`PlannedCacheSound`). All three mutants fail TLC with `without: pass`; reachability witness verified. |
| [Burst buffers & power](BurstBufferPower.tla) · [bounds](BurstBufferPower_safe.cfg) | Two jobs contending for a burst-buffer pool (`PoolCap = 2`) across `Reserved -> StagingIn -> Ready -> StagingOut -> StageOutFailed` teardown fencing + operator `force` override, node `PowerSaveTracker` sleep/wake/down cycle, and `RemoteLicenseCache` outage floor (`4,356` states, `pass`). | Automatic teardown after stage-out failure (`NoUnforcedStageOutDataLoss`), pool overallocation (`BurstPoolConserved`), launch on suspended node (`OnlyReadyNodeRunsJob`), and ignoring expired remote licenses (`LicenseFloorRespected`). All four mutants fail TLC with `without: pass`; reachability witness verified. |
| [Store batch queue & lazy workers](WireBatchQueue.tla) · [bounds](WireBatchQueue_safe.cfg) | Bounded FIFO commit queue (`QueueCap = 3`, `GroupCap = 2`), urgent vs absorbed normal commits across snapshot boundaries, lazy `Readers` worker pool startup, Dekker `WakeGate` coalescing, durability release barrier, lazy `Remover` cleanup thread, and `EventuallyDrained` fairness (`26,439` states, `pass`). | Absorbing normal commits past an urgent boundary (`UrgentNotDelayedByNormalAbsorb`), releasing reader answers before durable ticket (`NoAnswerBeforeDurable`), and dropping queued work before lazy worker spawn (`EventuallyDrained`). All three mutants fail TLC with `without: pass`; reachability witness verified. |
| [NOCOW group-commit WAL](NocowGroupCommit.tla) · [bounds](NocowGroupCommit_safe.cfg) | Pre-zeroed `FS_NOCOW_FL` WAL slots (`NumSlots = 2`, `MaxTickets = 3`, `MaxCrashes = 1`) with group-commit coalescing, in-place `UnfencedData` writes (clean or torn CRC-32C), `fdatasync` promotion to `DurableFrame`, and strict prefix recovery from slot 1. | Early acknowledgement before `fdatasync` (`AckedAlwaysDurable`), skipping CRC-32C checks on non-zero torn frames (`RecoveredNeverTornOrZero`), and dropping a middle commit during group-commit absorb (`TicketContiguity`). Reachability witness covers coalesced batch recovery with at least two acked tickets. |
| [Live HA socket cluster](LiveHaCluster.tla) · [bounds](LiveHaCluster_safe.cfg) | Three-node cluster (`c1`, `c2`, `c3`, `MaxEpoch = 2`, `MaxSeq = 2`, `MaxCrashes = 1`, `MaxHops = 2`) with primary lease fencing, quorum WAL replication, compute-node `LeaderFence` stale-epoch rejection, standby `ReadReplica` causal `min_seq` barrier, and client `RedirectTracker` hop budget plus visited set. | Standby promotion before lease expiry (`SingleActiveLeaderPerEpoch`), ignoring the causal `min_seq` barrier on standby reads (`CausalReadMonotonicity`), and omitting visited-set/hop checks on redirects (`BoundedRedirectTermination`). Reachability witness spans epoch-1 commit, failover to epoch 2, epoch-2 commit, and causal standby read. |
| [TLS, SPANK, and X11 relay](TlsSpankX11.tla) · [bounds](TlsSpankX11_safe.cfg) | Concurrent TLS 1.3 handshake (`ClientHello` version/keyshare, `ServerFlight`, client `Finished` MAC check, AEAD data), five-hook out-of-process SPANK plugin execution (`Init`, `UserInit`, `TaskInitPriv`, `TaskInit`, `TaskExit`) with timeout `SIGKILL`/crash abort, and per-job `0700` X11 proxy-cookie relay keeping the real cookie off disk with exit cleanup. | Accepting unverified client `Finished` into `Established` (`AppDataRequiresVerifiedTlsFin`), checking proxy cookie without `SO_PEERCRED` owner UID (`DisplayRelayStrictUidAndCookie`), and launching a user task after a required SPANK timeout (`SpankFaultNeverRunsRequiredJob`). Reachability witness covers verified TLS 1.3 data, five-hook SPANK run, authorized X11 relay, and clean socket teardown. |
| [Live step X11 and SPANK](StepX11AndSpankLive.tla) · [bounds](StepX11AndSpankLive_safe.cfg) | Live `srun` step execution with out-of-process SPANK hook gate, two multiplexed X11 channels (`1`, `2`) with proxy-cookie-only node state, and step-exit teardown closing channels and proxy socket. | Bypassing SPANK before launch (`NoLaunchWithoutSpank`), cross-channel X11 delivery (`X11ChannelIsolation`), and exiting with an orphaned open socket (`StepExitClosesX11Socket`). Reachability witness covers both isolated X11 channels completing before clean socket teardown. |
| [HetJob, resize, and burst buffers](HetJobResizeAndEcosystem.tla) · [bounds](HetJobResizeAndEcosystem_safe.cfg) | Two-component atomic `HetJob` placement across `n1`/`n2`, live `NumNodes` shrink allowing a background job to reuse `n2`, and burst-buffer `StageOutFailed` teardown fencing. | Unforced teardown on `StageOutFailed` (`NoUnforcedBbDataLoss`), partial `HetJob` hold on component-2 failure (`HetJobAllOrNothing`), and double-freeing `n2` during resize (`NodeCapacityConserved`). Reachability witness covers shrink, background reuse, stage-out failure, forced teardown, and clean completion. |
| [Daemon HA CLI failover](DaemonHaCliFailover.tla) · [bounds](DaemonHaCliFailover_safe.cfg) | Three-daemon HA cluster (`d1`, `d2`, `d3`) with single-primary-per-epoch quorum failover, pre-zeroed `FS_NOCOW_FL` WAL segment rotation, and CLI causal `minSeq` Read-Your-Writes barrier. | Dual primary in the active epoch (`SinglePrimaryPerEpoch`), dropping committed active frames across WAL rotation (`WalRotationPreservesCommitted`), and ignoring `minSeq` on a lagging standby read (`CliCausalReadYourWrites`). Reachability witness covers epoch-1 commit, WAL rotation, failover, epoch-2 commit, and causal primary read. |
| [Pipelined tree broadcast](PipelinedTreeBcast.tla) · [bounds](PipelinedTreeBcast_safe.cfg) | Encode-once `FileRelay` broadcast (`TargetNodes = {1, 2, 3, 4}`, `TreeWidth = 2`, `Chunks = {1, 2}`, `MaxFaults = 1`) where node `1` streams chunks to `<<3, 4>>`, staging to `.purr-tmp` before atomic publish and cleaning staging on fault (`16,749` states, `pass`). | Re-compressing payload for a second subtree root (`SingleClientEncodeBound`), publishing a partial staging file (`NoPartialFilePublished`), and duplicate client delivery bypassing the assigned subtree parent (`UniqueParentDelivery`). All three mutants fail TLC with `without: pass`; reachability witness covers two-wave encode-once delivery on all four nodes. |
| [Event-driven quorum HA](EventDrivenQuorumHa.tla) · [bounds](EventDrivenQuorumHa_safe.cfg) | Primary (`epoch = 1`) `RWF_DSYNC` WAL commits (`Tickets = 1..3`) with atomic `replicatorWake`, `AsyncPush` vs `Quorum` mode, optional primary disk loss, `ECONNREFUSED` failover disabling `acceptSync` before promoting to `epoch = 2`, late epoch-1 `PHSF` fencing, and post-promotion epoch-2 commit (`413` states, `pass`). | Early Quorum acknowledgement before standby persistence (`QuorumAckSurvivesPrimaryLoss`), promoting to `epoch = 2` with `acceptSync` still open (`PromotedStoreFencedFromLateSync`), and committing to primary WAL without waking the replicator (`DirtyWalAlwaysWakesReplicator`). All three mutants fail TLC with `without: pass`; reachability witness covers Quorum ack, primary disk loss, fenced late frame, and epoch-2 commit. |
| [Shared GPU energy meter](SharedGpuEnergyMeter.tla) · [bounds](SharedGpuEnergyMeter_safe.cfg) | Shared GPU proportional attribution over a cumulative NVML counter (`0..6`), two managed shard jobs, an unmanaged stranger process (`strangerWeight \in {0, 1}`), mid-interval join/leave, counter reset faults, and warm-meter reuse within `MaxIdleTicks = 2` (`14,617` states, `pass`). | Billing each present job the full device delta (`DeviceEnergyConserved`), omitting `strangerWeight` from the denominator (`StrangerShareExcluded`), and charging mid-interval arrivals using `presentAtEnd` (`NoMidIntervalArrivalCharge`). All three mutants fail TLC with `without: pass`; reachability witness covers warm-meter reuse, idle expiry to `Off`, stranger exclusion, mid-interval join, and counter reset recovery. |

Each `*_mutant_*` configuration is also run with the mutation removed. A wrong
violation, an error while loading or checking the model, or a broken control fails
the suite. The reachability configurations deliberately assert the negation of a
target state. A counterexample demonstrates the behavior is reachable.

### Signalling a task during startup

[StartSignal](StartSignal.tla) models the interval between creating a
child and registering it in the step cgroup or its own process group.
An early order must reach the exact leader when the first membership
observation misses it. A second membership observation can race the
child and lose delivery. The five controls also cover dropping either
fallback, duplicate leader delivery and targeting the parent's group.
The model assumes a live child, a pinned handle and permitted system
calls. It does not assert when a user signal handler runs.

### A peer failure does not prove non-execution

[AttemptEnd](AttemptEnd.tla) explores both report orders for a batch
script with automatic requeue disabled. A peer reports its own launch
failure. The script node can report a completed step, fail cleanup,
disappear after running, or never start. The lost-leader control finds
a four-state failure. Keeping the peer result after losing the script
host would grant a launch retry despite possible execution. The
[controller](Core.tla) now retains the loss in this case. The smaller
model also checks early decisions and loss of recorded step evidence
across recovery. Explicit operator retries are outside its scope.

## What is modelled

The controller is volatile state plus a log. An input gives a batch of events
and effects; a batch reaches the disk at some later step and only then are its
effects carried out, in order, up to `MaxPend` batches waiting. A crash keeps
what is on disk and any number of the whole batches still waiting.

Each node has one connection to the controller. It delivers in order; a break
loses what the controller had not read, while the node may still read what was
on the way to it until it notices. A node daemon keeps a spool, which survives
the daemon and can be lost (a new epoch); shepherds outlive the daemon and die
with a reboot. Clients submit, cancel, requeue, suspend, vanish and reattach;
operators drain, take down and resume nodes.

A node does not wait for its disk before it starts a run. A crash of the daemon
loses nothing, but a reboot may lose any of the records and exit records written
shortly before, so the controller takes a new boot time for lost records: a run
of that node that the node does not list, running or finished, is lost and never
launched again under the same attempt. That includes a run whose order to launch
had not arrived, which is accepted.

A client's job is of one of three kinds, as in the core. An `salloc` allocation
ends when the command gives it back (`Relinquish`) or when the controller loses
the client, including a client that does not come back after a restart. The
nodes of a running `srun` watch its client themselves and report it gone, and a
restarted controller arms no timer for it. A tied batch job, one of `purr agent run`, ends
with its client too; one that is queued again after it had ended is tied to
nobody.

Processes that end by themselves succeed or fail. When the controller ends a run
because its client has gone, a node reports the client gone only if it had
something left to end; a run that was over keeps the job's own result, and a
lost node, which cannot say, counts as gone. Only a cancellation (or the end of
a scope, the same to the model) replaces the cause of a run that is ending
already, because a node acts on the first order to end a run and its report
answers that one. A client that goes while its run is ending for something else
is remembered in memory only: once the run is over, a job that would be queued
again is cancelled instead. A restart forgets it, and the grace for clients
after the restart ends the job.

A guest may be told to leave at any time, or be sent away by a node. Only the
node that speaks for the job (the script's, or any node of a client's job) says
that it left, and only if something was left to end. The first report of a node
that sent a guest away makes the controller tell the others to leave the same
way, so that the script's node says whether the script was over first.

Left out of the controller: the scheduler's choice (any waiting job may start
wherever it fits, any guest may be told to leave), priorities, dependencies,
holds, arrays, partitions, reconfiguration, time, memory and GPU limits and
their changes (a run that hits one ends like any other), the ending of jobs with
idle GPUs, reservations, grace times and warning signals, exit codes beyond
success and failure, unkillable processes, signals, purging, `PrologSlurmctld`
holding back launches, steps and the client's own connection to the node,
`purr undo` (`NoRestartAfterCancel` speaks of a cancellation that stands), and everything between
hosts but the loss of messages.

## What the other parts must do

The model assumes the following of `ctld`, `store` and `node`. Each is also a
mutation that TLC must reject, so the list is not folklore.

| Assumption | Without it (mutant) |
|---|---|
| Effects leave only when their events are durable | a node runs a job the log does not hold; an acknowledged job or end is lost (`early_release_*`) |
| ... and in batch order, also batches without events | an end is acknowledged before it is durable (`confirm_jumps_queue`) |
| A batch is appended whole or not at all | a job holds nothing, is not over and never will be (`torn_batches`) |
| History is derived from the log again on recovery, keyed by (job, attempt) | a crash between sync and effect loses the record (`history_from_effects`) |
| The daemon never reads an old connection after saying hello on a new one | a launch order is carried out twice (`keep_old_connection`) |
| A hello lists as running every recorded run without an exit record | a cancelled run is started after its cores were given away (`hello_omits_unstarted`) |
| A restarted daemon reports a record without a process as lost | a run is started twice, never ends, or is recorded as completed (`restart_*`) |
| A node reports a new boot time after a reboot, and the controller heeds it | a run whose record went with the reboot is launched again (`ignore_reboot`) |
| A daemon with an empty spool kills leftover job cgroups before its hello | two attempts at once (`spool_loss_keeps_processes`) |
| A run is forgotten only on `Confirm` | a result is lost (`forgets_on_send`) |
| A node ends a run of `srun` and reports it when `srun` goes or does not come | after a controller restart an abandoned run is never ended (`no_client_watch`) |
| A node told to end a run for a gone client says so only if something was left to end | a job whose processes ran to their end is recorded as cancelled (`node_blames_when_over`) |

Also assumed, without a mutant: `ctld` sends to the connection of the last
released `Accept`, reports `NodeLost` for every node connection that ends (also
one whose `Accept` it has not carried out) after the messages read from it, and
hands a node's hellos to the core in the order the node sent them; a node told
to make room says that the guest left only where it speaks for the job and only
if something was left to end.

As read in the code when this was written: `store` writes each commit group as
one checksummed frame and cuts off a torn one, and writes history records in the
same frame as their events; `ctld` releases batches in order once durable,
answers queries only from durable state, reports `NodeLost` as above and sends a
launch it held for a prolog only if the run still wants it; `node` records
before it starts, ignores a second launch, lists unreported records as running,
reports a dead shepherd as lost, forgets only on `Confirm`, and if it finds its
spool empty ends what an earlier daemon with this spool left running in a scope.
One point is not met: a daemon that systemd does not run has no scope for its
jobs, and one whose `SlurmdSpoolDir` was changed does not know of the old one. If
the spool is lost in the first case, or in the second while jobs run, they are
requeued while they still run.

## What is checked

Safety, in every passing configuration unless said otherwise:

| Invariant | Meaning |
|---|---|
| `NoFatal` | no event the controller emits contradicts its state |
| `RunsOnlyIfLogged` | a node acts on a run only if the durable log holds its start |
| `AckedSubmitDurable` | a job id a client was told is durable |
| `AckedEndStable` | an acknowledged end (reply or accounting record) is durable and changes only by a requeue someone asked for |
| `OneAttempt` | at most one attempt of a job executes at a time |
| `NeverOverbooked` / `NotOversubscribed` | the controller never books a node twice, and a new run starts on a node only when the old one is gone from it |
| `LaunchedOnce` | no order to launch is carried out twice |
| `OneRecord` | every attempt that ended has exactly one history record |
| `NoReportLost` | a node forgets a run only when its end there is durable |
| `NoZombie` | a job that is neither waiting nor over holds something |
| `NoRestartAfterCancel` | a job whose cancellation was accepted is not run again |
| `NoRestartAfterClientGone` | a tied job whose client went during a run is not queued again (a restart may forget that it went, and the grace then ends the job) |
| `ScriptNotRerun` | a batch script that finished by itself is not run again: not for what happened to a node afterwards, and not because another node sent the job away first |
| `CompletedIsReal` | a job is recorded as `COMPLETED` only if what speaks for it ran to a successful end: the script, every task of an `srun`, the allocation of an `salloc` unless its command gave it back |
| `NotBlamedWhenOver` | a job whose processes all ended by themselves, on nodes that could still say so, is never recorded as cancelled because of its client, unless a node failed the run and nobody waits for another attempt |
| `BlameFounded` | a job is recorded as cancelled because of its client only if a node ended it for that reason or to make room, was lost or never had it, or it was to be queued again and its client had gone |
| `UnrunHasNoResult` | a run that was ended for its client keeps a result only if it ran on all of its nodes |
| `OwnResultKept` | a result that is kept is the job's own, `COMPLETED` or `FAILED` |

Liveness, under weak fairness on every step that is not a fault, a request or a
new submission, with finitely many of those:

| Property | Meaning |
|---|---|
| `EveryJobEnds` | every job a client was told about ends or is cancelled |
| `CancelledEnds`, `CancelledGone` | a cancelled job ends, and its run disappears from its nodes |
| `ClientGoneEnds` | an interactive or tied job whose client is gone ends |
| `Agreement` | in the end the nodes run what the controller thinks they run, stopped or not |

Each invariant and property is violated by at least one mutant.

## Bounds

The configurations below use at most two jobs and two nodes, one run per node
unless stated, and attempts bounded by the fault budgets. `Purr_3node` also
checks two jobs on three nodes with a controller crash and a broken link.
Every configuration names the faults it combines. No symmetry is used.
`check.sh` runs up to eight configurations at once by default. Set `TLC_JOBS`
to match local CPU and memory limits, accounting for each JVM's heap and workers.

| Configuration | Jobs / nodes | Faults and requests | Distinct states |
|---|---|---|---|
| `Purr` | 2 / 2 | controller crash, broken connection, 2 batches in flight | 7,763,312 |
| `Purr_node` | 2 / 2 | daemon crash, reboot, spool loss | 5,292,883 |
| `Purr_requests` | 2 / 1 | cancel, requeue, operator, broken connection, failed launch | 8,449,208 |
| `Purr_client` | 2 / 1, one `salloc` | client vanishes or gives the allocation back, one failing run, controller crash, broken connection | 494,510 |
| `Purr_srun` | 1 / 2, an `srun` on both | `srun` goes, one failing run, controller crash, cancel | 2,632,305 |
| `Purr_wide` | 1 / 2, a batch job on both | controller crash, reboot | 2,335,084 |
| `Purr_wide_two` | 2 / 2, one job on both | reboot | 129,502 |
| `Purr_reboot` | 1 / 1, a batch job, `ReturnToService=2` | 2 reboots, one failing run, controller crash, broken connection | 1,132,617 |
| `Purr_reboot_client` | 1 / 1, an `srun`, the same | 2 reboots, one failing run, `srun` goes, controller crash | 219,657 |
| `Purr_suspend` | 1 / 1 | 2 suspend or resume, crash, broken connection | 11,432 |
| `Purr_guest` | 1 / 2, a guest on both | 2 evictions, failed launch, cancel | 1,732,754 |
| `Purr_guest_reboot` | 1 / 2, a guest on both | eviction, reboot, cancel | 1,415,449 |
| `Purr_tied` | 1 / 2, a tied job on both | client vanishes, controller crash | 517,670 |
| `Purr_tied_requeue` | 1 / 2, a tied guest on both | client vanishes, user requeue, eviction, failed launch | 5,159,697 |
| `Purr_cutoff` | 2 / 2, live nodes may be declared down | broken connection, daemon crash (all but `OneAttempt`) | 1,504,358 |
| `Purr_cutoff_single` | 2 / 1, same | broken connection, daemon crash (with `OneAttempt`) | 26,815 |
| `Purr_live` | 2 / 1 | crash, broken connection, cancel | 139,626 |
| `Purr_live_node` | 1 / 2 | daemon crash, reboot, spool loss | 351,581 |
| `Purr_live_client` | 2 / 1 with 2 slots, one `salloc` that never ends by itself | client vanishes, crash, broken connection | 370,517 |
| `Purr_live_srun` | the same with an `srun` | the same | 245,721 |
| `Purr_live_tied` | the same with a tied batch job | the same | 388,944 |
| `Purr_live_suspend` | 1 / 1, job never ends by itself | suspend, resume, cancel, crash, broken connection | 19,121 |
| `Purr_live_guest` | 1 / 1, a guest | 3 evictions, crash, cancel | 54,667 |

The exhaustive bounds are small. `Purr_random` adds 40,000 random walks of
the whole model with five jobs (an `salloc`, an `srun` on two nodes, a batch job
on two nodes, one `--no-requeue`, a tied one; two of them guests), two nodes and
every fault at once (about 5 million states).

`OneAttempt` does not hold when a node that is only cut off is declared down and
its job is started elsewhere (`mutant_false_down`): the design says so. On one
node it does hold (`Purr_cutoff_single`), because the node gets no new work
until the runs the controller gave up are gone.

## Traces of the real controller

`tools/tracegen` runs `Core` in an environment that follows the rules of the
model's nodes, network, clients and faults, including crashes of the controller,
and writes every step. `Trace.tla` requires each step to be a step of the model
that produces exactly the events and effects the core produced, with the same
scheduling decisions, and checks the invariants along the way. Each run has a
batch job, an `salloc`, a batch job on both nodes, an `srun` on both, an `srun`
on one and a tied batch job on both. A reboot in a trace loses random records and
exit records; nodes send jobs away by themselves. 300 traces of up to 150 steps
each are checked under `ReturnToService` 0, 1 and 2 (the last with a
`--no-requeue` job). Half of them never declare a live node down and must also
satisfy `OneAttempt`.

To show that the check has teeth, the same is done with copies of the core that
have one fault each, and every one must be rejected: no `Confirm`, a lost spool
or a reboot not noticed, strays ignored, four of the fixes below taken out, and
the rules for gone clients undone in four places (a job cancelled although it was
over, a client's going forgotten during an ending run, an exit code dropped, a
run that never arrived recorded as `COMPLETED`). All of it is built from one copy
of the core, taken when the check starts.

The daemons in the traces are the driver's, not `node`: what the check tests is
the controller. The driver's cluster has no spare partition, so the controller
never tells a guest to leave on its own; only nodes send jobs away. The driver's
environment is also written separately from the model's, so a disagreement can be
the driver's: one rejection was (the core keeps the timer of a lost link that has
since come back, which decides the order in which two silent nodes are failed).

## Faults found in the core

Fixed. Each has a test in `crates/core/src/machine/tests` that failed before
the fix and a mutant here that shows it.

1. **A cancel could be dropped.** `scancel` of a job being requeued, or being
   ended because its node was set down, answered success and did nothing; the
   job ran again. Found by reading the code and confirmed by TLC.
   (`cancel_lost`; `Request::Cancel` in `requests.rs`, `State::apply` accepts a
   cancellation over another cause.) The simulator later found the same for a
   run that a node had sent away or failed to launch (`cancel_lost_yielded`,
   `cancel_lost_badnode`).
2. **A lost suspend, resume or time limit was never sent again.** A connection
   that broke at the wrong moment left a resumed job stopped for ever, or a
   suspended one running. (`orders_not_resent`; `reconcile` now says again how
   each run should be.)
3. **A late report could queue a job again.** A two-node job whose script had
   finished successfully ran again if the other node was lost while being
   cleaned up; and a `--no-requeue` job ran again after its accepted cancel
   when a launch failure arrived after the node had been set down. The second
   was found by the trace check. (`completed_requeued`,
   `late_failure_restarts_cancelled`; `State::node_done` no longer lets `Lost`
   or `BadNode` reports change why a run that is already ending ends.)
4. **A job that never ran could be recorded as `COMPLETED`.** An `srun` (or
   `salloc`) whose launch order was lost with the connection, and whose client
   then went, was concluded by `reconcile` with a report `Ended`: exit code 0,
   `COMPLETED`, and `afterok` dependencies satisfied; `ctld` did the same for a
   launch it still held for `PrologSlurmctld`. (`unrun_completes`; both now use
   `Report::never_ran`, which says `ClientGone`.)
5. **A finished script ran again when another node sent the job away first.**
   If the report of a node that sent a guest away by itself came before the
   report that the script had ended, the run was ended as done, the script did
   not count as over and the job was queued again (a tied job whose client had
   gone was recorded as `CANCELLED` instead). The other nodes are now told to
   leave too, and the script's node says whether it was over. Found by the trace
   check. (`sent_away_ends_done`; `node_done` in `runs.rs`.)
6. **A cancel could be lost to a failed launch.** A `--no-requeue` guest
   cancelled while it was on its way out was not marked cancelled, because it
   would not have been queued again; a launch failure reported afterwards queues
   a job whatever it asked for, and it ran again. Found by the random walks.
   (`cancel_misses_launch`; `requeues` in `runs.rs`.)
7. **A tied job's successful script could be recorded as `CANCELLED`.** With the
   client gone and two nodes, the result depended on which node reported first.
   (`sibling_blames_script`; `State::node_done`.)

A returning node given new work before the runs the controller had given up were
gone from it was fixed in the core (`Link::strays`) while this model was being
written; `no_hold` shows why it is needed. Two more in the eviction of guests,
found by reading and confirmed with scratch tests, were fixed in the core
meanwhile: an evicted guest was recorded as `COMPLETED` if its node never got it,
or was lost before reporting (`unrun_guest_completes`, `yield_lost_too_late`).
The held launches that `ctld` sent after their runs were over are dropped now, a
job that is suspended while its launch is held stands still when it starts, and a
node whose spool was cleared ends what it still runs before it registers.

### Commits kept behind a gap

The first version of the front files kept a commit whether or not the one before it could be
kept. `StoreFiles` then reached a log with two pasts in six steps: the write of commit 1 fails,
commit 2 is kept, the controller crashes, an older program makes its own commit 1, and the next
start puts commit 2 behind that. A commit is now only kept if nothing before it is missing
(`StoreFiles_mutant_gap`, `a_gap_mixes_two_pasts` in
[FrontFiles.lean](../PurrProofs/FrontFiles.lean)).

## Not checked

The scheduler's choices (that is the Lean model's part), anything listed as left
out above, more than two jobs and nodes exhaustively, liveness under unbounded
faults, byzantine peers, damaged disks, clocks, and the wire format.
