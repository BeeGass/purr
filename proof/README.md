# Proofs about the scheduler

A Lean 4 model of the scheduler in `crates/core/src/sched`, proofs about the model, and a
test that the model and the Rust code decide the same. The proofs are about the model. That
they hold of the code rests on the test and on the assumptions listed below.

The [TLA+ models](tla/README.md) cover message ordering and failures.

## Accounting and event order

[AccountingBounds.lean](PurrProofs/AccountingBounds.lean) uses the existing
`Node.coresFor` and `Accrual.earned` definitions. [The executable model](Conform/Main.lean)
accepts the commands below. [The proof check](check.sh) supplies that executable
to four Rust tests, which send a request and compare each answer with the
result computed by the corresponding Rust path.

| Command | Checked statement and scope | Rust comparison |
|---|---|---|
| `cpu-bounds` | For a nonexclusive request, a positive task distribution and one or two threads per core, the total covers either feasible feature expression. Each other node takes at least one task, so increasing the required width cannot put every extra task on one node. The theorem assumes the documented task ceiling and no extra device or partition charge. | [1,000 request combinations](../crates/sim/src/world/check/limits/tests.rs), including an exclusive request for which the observer declines to give a bound. |
| `history-window` | A pending job with an explicit clock appears only when submitted strictly before the upper bound. Changing that bound leaves credit based on the observation time. | [240 combinations](../crates/ctld/src/query/tests.rs) of active or paused clocks, banked credit, query endpoints and observation times. |
| `guest-reports` | For the three reports in seed `70047331`, a timeout survives every permutation. The previous rule has an explicit order-dependent counterexample. | [All six permutations](../crates/core/src/machine/tests/guests.rs). The Rust test also covers the other peer outcomes and exit codes in the bounded TLA+ model. |
| `client-reports` | When a client loss arrives before a timeout, the result depends on whether the controller had already ordered a disconnect. | [Two causes](../crates/core/src/machine/tests/clients.rs) for the same reports, with the reverse orders checked in Rust too. |

Together these tests compare 1,248 inputs with Lean. The [TLA+ regressions](tla/README.md#accounting-and-report-order)
also require reachable examples of the old failures. A missing accounting row
and a present row containing zero have different responses in the protocol.

## What an answer waits for

[CommitModes.lean](PurrProofs/CommitModes.lean) proves inequalities under
explicit cost assumptions. A measured p50 gives no per-request lower bound.
The table of wait counts models a path with sufficient queue space and
reserved IDs. Failed writes, backpressure and the cost of keeping extra state
can reverse the predicted order. `early_break_even` shows exactly how much
extra work and waiting an early answer can afford. The split-array lemmas
separate acknowledgement from first start. Measure both and total completion
before drawing conclusions about performance.

[FrontFiles.lean](PurrProofs/FrontFiles.lean) relates the retained prefix to
the durable log. It requires intact runtime memory and an operating system
that distinguishes live directory and boot identities. The
[Rust checks](../crates/store/src/front.rs) compare rotation, recovery and
eight combinations of ownership, file integrity and generation with Lean.
The [snapshot regression](../crates/store/tests/backup.rs) opens independent
copies on the same host and verifies the contents of both stores.

[CommitModes.tla](tla/CommitModes.tla) and [StoreFiles.tla](tla/StoreFiles.tla)
cover bounded failures. [RecoveryGuard.tla](tla/RecoveryGuard.tla) covers
snapshot isolation, stale cleanup, damage and reconnects. In its two-node
model a silent node may still be executing the old attempt. A timeout alone
cannot clear the barrier. This model assumes fixed membership and does not
establish general exactly-once execution in a network partition.

## Replication scans

[QuorumScan.lean](PurrProofs/QuorumScan.lean) proves that a fresh wait is
covered after a finite sequence of scans exactly when a valid scan captured
at least its generation. A failure preserves the previous confirmation.
A later notification needs its own covering scan. Old results cannot undo
new progress, and a counter at its maximum cannot issue a fresh ticket.

The Rust scanner supplies the observations that the proof takes as inputs.
These include complete enumeration, the same store, a nonempty WAL,
leadership, continued operation and confirmed file transfers. The proof
does not establish network delivery or filesystem behaviour. The
[comparison](../crates/ctld/src/ha/daemon_bridge/tests/scans.rs) checks
50 generation updates against the Lean executable, including both outcomes
at the 64-bit boundary. The [bounded model](tla/QuorumScan.tla) exercises
interleavings with a concurrent notification, a failed scan and a retry.

## Decisions checked separately

| Lean source | Claim | Link to the implementation |
|---|---|---|
| [Restart](PurrProofs/Reboot.lean) | A reconnect on the same boot cannot qualify. An expired observation stays expired as time advances. Arbitrary later tickets cannot lower a saved receipt or make an accepted ticket fresh. | [Restart predicates](../crates/core/src/reboot.rs) across 441 identity, deadline, ticket and admission cases. Receipt persistence and clocks are assumptions. |
| [Request publication](PurrProofs/ReadBarrier.lean) | A saturated completion queue waits, exhausted work quotas wake the next turn, and publication is monotone in the durable ticket. | [Controller comparisons](../crates/ctld/src/server/flow.rs) exercise 272 boundary cases. They impose no storage latency bound. |
| [Specialization](PurrProofs/Specialization.lean) | CPU selection stays in range without aliasing. Reservation and application charges use the requested units. | [Scheduler comparisons](../crates/core/tests/lean_conformance.rs) check core order, counts and refusal across 7,060 cases. Guest cpuset checks are separate. |
| [Layout recovery](PurrProofs/MigLayout.lean) | A deletion requires ownership and an expected inventory. Reversing the exact owned prefix retains unrelated instances. | The trusted [MIG manager](../crates/node/src/equipment/mig.rs) verifies readback after every change. The driver is outside the proof. |
| [GPU clearance](PurrProofs/GpuScrub.lean) | An accepted readback matches the user, attempt, device and generation. It covers every byte, with no remaining data, clients or host mappings. | [Count predicate](../crates/core/src/gpu_scrub.rs) compared across 3,125 boundary tuples. The [guest](../tests/vm/gpu-cleanup.sh) tests the real protocol with simulated memory. Physical counts are trusted inputs. |
| [Site summary](PurrProofs/SiteSummary.lean) | A site observation must be current to affect an offer. | [Peer summary checks](../crates/net/src/sites.rs) and historical age comparisons. A site still has to make a strict offer and obtain a binding. |
| [Structured results](PurrProofs/StructuredResult.lean) | A successful diagnostic query cannot erase an earlier refusal. Ambiguous administrative delivery remains explicit. | [Result selection](../crates/cli/src/agent/structured/rpc.rs), checked separately with the 54-case CLI conformance test. |
| [Heterogeneous groups](PurrProofs/Heterogeneous.lean) | A complete ordered plan has all its IDs exactly once. A scalar reservation transaction removes exactly the sum of the requests or leaves capacity unchanged. | [Group placement](../crates/core/src/sched/group.rs) tries bounded combinations of nodes. The theorem does not assert that the search finds every feasible multi-resource plan. |
| [Service membership](PurrProofs/Membership.lean) | Attempt and epoch must match. Elastic permission requires all active workers to join. | [Controller](../crates/core/src/machine/service.rs) and [worker](../crates/cli/src/service/worker.rs). An external writer must check authority when it writes. |
| [Elastic balance](PurrProofs/Balance.lean) | Positive integral shares exist exactly when the per-rank capacities and total permit them. Greedy allocation meets the total. Failure at the preceding millisecond certifies a minimum. | [Minimax solver](../crates/core/src/service/balance.rs). The comparison checks 1,080 returned splits and 1,080 perturbed time bounds under the constant-rate model. |
| [Domain constraints](PurrProofs/Domains.lean) | Every feasible group subset extends to the enumerated width. Filtering by the resulting locations satisfies each bound. | [Request expansion](../crates/core/src/sched/domains.rs). Small finite tests independently enumerate all masks up to nine groups. |
| [Checkpoint moves](PurrProofs/Relocation.lean) | Only an unexpired immediate successor qualifies. A feasible two-node move preserves capacity and creates sufficient room. | [Controller decisions](../crates/core/src/machine/compact.rs) recheck real grants after cleanup. |
| [Relay tree](PurrProofs/Fanout.lean) | Each non-root rank has one strictly smaller parent. Verified launch requires a complete set of successful receipts. | [Tree arithmetic](../crates/core/src/fanout.rs) and [receiver](../crates/net/src/relay.rs). The digest comparison is a runtime check. |
| [Cancellation relay](PurrProofs/CancelRelay.lean) | A valid opening applies to the bound attempt on a live connection with the correct sender role. Consumption excludes replay. An invalid opening preserves the slot. | [Admission predicate](../crates/core/src/fanout.rs) compared on 2,304 cases. The digest result and transport identity are inputs to the proof. [Receiver](../crates/node/src/daemon/relay/cancellation.rs) and [controller](../crates/ctld/src/server/cancellation.rs) implement disconnection and direct retry. |
| [Queue reordering](PurrProofs/Reorder.lean) | Tie-aware ceilings respect the former occupant and the preceding job. Each accepted adjustment respects the ceiling and its nice budget, so the sum of nice values cannot decrease when the caps fit the original total. | [Queue arithmetic](../crates/core/src/machine/top.rs) compared on 400 slot and 750 adjustment cases. Selection and effects are exercised in controller and restart tests. These are ordering bounds, with no claim about realized throughput. |
| [Power and traffic](PurrProofs/Pressure.lean) | Measured and reserved traffic use the greater value. The bounded score respects a cache hit and cannot improve from extra heat alone. | [Placement scores](../crates/core/src/pressure.rs). The site supplies observations. |
| [Artifact and journal receipts](PurrProofs/Receipts.lean) | Line counting includes a final partial line. Adjacent replay segments compose when sequence checks pass. | [Rows](../crates/core/src/artifact.rs) and journal replay. Application claims and data authenticity require separate checks. |
| [Delay warnings](PurrProofs/Stragglers.lean) | Zero disables warnings. Clock frequency must be known. The first alert requires two qualifying observation gaps. | [Thresholds and cadence](../crates/core/src/work.rs) with 2,520 comparisons, including rollback, duplicates and saturation. |
| [Sweep claims](PurrProofs/SweepLease.lean) | Only a current, unexpired worker ticket can complete a claim. | [Sweep state](../crates/core/src/sweep.rs). External writes must be idempotent. |
| [Warm pool](PurrProofs/WarmPool.lean) | Reset confirmation is bound to the worker, owner and challenge. A crash or failed reset retires the worker. | [Pool protocol](../crates/core/src/pool.rs). A trusted program must actually clear its application state. |
| [Soak](PurrProofs/Soak.lean) | Every stage in a completed history requires a current receipt from each cohort member. Repeating one rank cannot fill a missing slot. | The [controller's quorum predicate](../crates/core/src/soak.rs) is compared over 896 combinations, including duplicates and out-of-range ranks. Membership, ticket uniqueness and sensor validation are separate runtime checks. |
| [Memory fabric](PurrProofs/Equipment.lean) | The total attachment fits available backing and the selected width, with a positive and representable charge. | [Grant calculation](../crates/core/src/equipment.rs) compared across 1,000 boundary cases. Physical release has a separate [model](tla/Attachment.tla). |
| [Endpoint isolation](PurrProofs/Tenant.lean) | UID slots do not overlap. The packet timeout cannot extend a lease within the callback budget. Tightening the port set cannot add destinations. | 264 slot and expiry cases, plus 288 comparisons executing [connection program instructions](../crates/sys/src/bpf.rs) against the Lean decision. Actual kernel attachment and real socket verdicts run in a Linux guest. |
| [Equipment](PurrProofs/Equipment.lean) | UTC windows equal a forward clock distance test. Peak caps cannot relax the starting or base limit. | [Cap and window functions](../crates/core/src/equipment.rs), compared over 343 time tuples and 125 cap tuples. Driver execution and timing are separate checks. |
| [Unified configuration](PurrProofs/UnifiedConfig.lean) | Exactly the positive representable CPU layouts matching any declared count and leaving positive usable memory are admitted. Intermediate products fit and usable plus reserved memory equals declared memory. | [Node capacity](../crates/core/src/cluster.rs), compared across 3,000 input combinations. Parsing and reload are checked with configuration and two-node tests. |
| [Tenant](PurrProofs/Tenant.lean) | A valid lease matches the current generation, is unrevoked and strictly precedes expiry. A surviving process cannot use a newer generation with its old credential. | [Lifecycle gate](../crates/core/src/tenant.rs), compared over 900 combinations, including 128-bit generation boundaries. A relying party must enforce this gate separately. |
| [Device affinity](PurrProofs/DeviceAffinity.lean) | Valid common-prefix path distances are symmetric, bounded and charge the last shared switch once. The two-port decision selects the nearest allowed equal-class port and breaks ties in stable order. | [Topology scoring](../crates/core/src/affinity.rs), compared over 1,458 path calculations and 100 two-port cases. Kernel discovery and full placement use separate synthetic tests. |
| [Rank shell](PurrProofs/RankShell.lean) | Launch requires a live task, owner authorization and equality of the full eight-field identity. A replaced attempt or a reused PID with a different serial or start time fails the check. | [RankSlot::accepts](../crates/core/src/step.rs), compared across all 1,024 identity mismatch, ownership and liveness combinations. Actual pidfd and cgroup checks use real tasks in the cluster and VM tests. |
| [Exact debugging](PurrProofs/RankShell.lean) | Exact admission additionally requires a matching observed runtime, mapped non-root owner, system supervisor and no incompatible isolation or hooks. | [Admission policy](../crates/core/src/step.rs) compared across 80 cases. The runtime identity is an opaque input. Namespace ownership, descriptor identity, privilege dropping, limits and cleanup have separate [VM tests](../tests/vm/README.md). |
| [Usage accounting](PurrProofs/UsageAccounting.lean) | Accepted energy intervals are contiguous counter differences with a positive duration of at most five seconds. Adjacent intervals add exactly. The peak memory pair is an actual sample with maximal sum and deterministic tie breaking. | [Measured counters](../crates/core/src/job/measurements.rs), compared across 150 energy intervals and 625 pairs of samples. The caller checks ownership separately. |
| [Managed GPUs](PurrProofs/GpuMode.lean) | Managed pools need consent, MPS requires its service UID, and stale data, insufficient memory or exceeding the card's remaining units rules out broker admission. | [Pool and headroom checks](../crates/core/src/gpu_mode.rs), compared on 40 consent cases and 2,625 boundary tuples. The broker is assumed to serialize and enforce the commitments it reports. |
| [Sockets](PurrProofs/Sockets.lean) | Each package's rank capacity exactly characterizes its cap and minimum placement units. Two capacities admit a split exactly up to their sum. Normalizing equal GPU groups preserves their count. | [Package arithmetic](../crates/core/src/sockets.rs) with 4,032 boundary comparisons. CPU masks, device locality and effective permissions are checked separately. |
| [Isolated policy](PurrProofs/Policy.lean) | Queue charges never wrap within the configured bound, an exact response of one is necessary for approval, and filtering preserves all prior restrictions. | [Queue, reply and profile predicates](../crates/core/src/plugin.rs), compared on 1,296 queue and verdict cases and 2,275 candidate membership and profile cases. The model assumes a sorted, unique roster and abstracts each profile as a value. |
| [Uniform partitions](PurrProofs/Uniform.lean) | On equal empty nodes, the larger of the minimum node count and the ceiling of tasks per available slot gives the smallest sufficient node count. | [Request construction](../crates/core/src/sched/request.rs). The comparison covers 729 triples plus zero-capacity refusal. The full scheduler test compares 1,260 CPU, memory, task and node combinations with the general calculation. |
| [Undo](PurrProofs/Undo.lean) | Restoration needs a known timestamp and must precede the strict cutoff. Waiting for cleanup cannot renew an expired window. | [Controller clock predicate](../crates/core/src/time.rs), compared over 576 boundary combinations. Authorization, key reuse and budget checks are separate. |
| [Phase traces](PurrProofs/Phases.lean) | A capped prefix accounts for every valid observation. Splitting the offer preserves both counts. Saturating OTLP conversion preserves time order and exact elapsed nanoseconds up to overflow. | The [Rust recorder and interval](../crates/core/src/trace.rs) are compared over 1,800 cases including capacity boundaries and maximum timestamps. The model assumes valid intervals and a diagnostic counter with room. |
| [Flexible grants](PurrProofs/Flexible.lean) | If feasible durations form a prefix ending at a known bound, binary search returns the longest feasible duration in the requested range. | [Actual search loop](../crates/core/src/sched/flexible.rs), compared at 729 boundary triples up to the largest signed millisecond value. For a non-monotone placement heuristic only the successful probe at the returned grant is guaranteed. |
| [Budget](PurrProofs/Budget.lean) | Charging the larger of the request and the floor is minimal. If each pool has room for that charge, simultaneous reservation preserves its bound and release restores its residual. | [Budget code](../crates/core/src/budget.rs). The comparison checks 729 boundary tuples. Mapping jobs to domains and updating charges at reload require controller tests. |
| [Credits](PurrProofs/Credits.lean) | Affordability preserves funding. Settlement caps the debit and returns the unused reservation. A retry requires room for its previous debit alongside the hold. | [Credit arithmetic](../crates/core/src/credits.rs). Rust and Lean compare 1,512 debit and uncommitted balance cases, including integer extremes. The price schedule and event ordering require separate tests. |
| [Pairing](PurrProofs/Pairing.lean) | The overlap score is bounded for percentages. Swapping two unequal intensities reduces their overlap, and ranking two alternatives preserves eligibility. | [Pairing code](../crates/core/src/pairing.rs). The comparison checks 1,250 score cases. Meter accuracy, workload changes and physical performance require separate tests. |
| [Federation](PurrProofs/Federation.lean) | A fixed binding admits only at its target. An expired or cancelled permit is refused and an existing receipt can never admit again. | [Receiving decision](../crates/core/src/federation.rs) compared on 864 combinations. Authentication, login mapping and retention are assumptions of this decision. |
| [Provenance](PurrProofs/Provenance.lean) | Entry, depth and size bounds, explicit pin comparison, and abstract descent under a selected directory. | [Bundle checks](../crates/core/src/bundle.rs) compared on 216 boundary tuples and all 12 verification decisions. Path classification, file descriptors and digest comparison require separate tests. |
| [Sizing](PurrProofs/Sizing.lean) | Every reduction obeys consent bounds, sample count, minimum and measured headroom. The candidate is least among the amounts meeting all four lower bounds. | [Sizing decision](../crates/core/src/sizing.rs), compared on 8000 tuples including unsigned limits. Actual future demand and measurement validity are outside this theorem. |
| [BatchNodes](PurrProofs/BatchNodes.lean) | Every chosen node meets every requested lower bound. Additional capacity preserves eligibility. An abstract readiness decision needs one reply per node for the current attempt. | [Node minima](../crates/core/src/spec.rs) compared on 6561 boundary tuples. The private two-node test separately exercises the live handshake. |
| [Accrual](PurrProofs/Accrual.lean) | Joint admission respects each selected maximum. Pausing conserves earned age, resumption never backdates it, and repeating a decision at the same time is harmless. | [Clock and group checks](../crates/core/src/accrual.rs) compared on 10,368 examples. Nonnegative time below the duration sentinel is assumed. Group selection and counter display have separate runtime tests. |
| [Selectors](PurrProofs/Selectors.lean) | The rounded duration is least among covering seconds or minutes. Successful resolution covers every pattern and selects exactly matching entries in the supplied inventory. For a single array whose selected rows have assigned ordinal IDs, restricting the scanned interval preserves the ordered rows after any purge. | [Host selectors](../crates/core/src/hostlist.rs) checked on 4,112 small cases. [Reader tests](../crates/ctld/src/reader.rs) compare encoded frames with a full scan. The store invariant, viewer authorization, parser syntax and execution costs are separate. [Decimal parser tests](../crates/conf/src/grammar/tests/readback.rs) check rounding. |
| [Journal](PurrProofs/Journal.lean) | A cursor is unchanged exactly inside the covered range. With a valid cursor, deleting the expired prefix preserves the visible suffix, and consecutive disjoint reads cannot deliver the same position. | [Cursor rule](../crates/core/src/news.rs) and [subscriber](../crates/ctld/src/feed.rs). The comparison checks 288 boundary triples. Crash recovery and authorization are tested separately. |
| [Continuous replay](PurrProofs/Timeline.lean) | A delayed uncapped start shifts the release equally. A grant bounds the simulated release, missing demand cannot succeed, and adjacent occupancy integrals compose. | The [release rule](../crates/core/src/machine/historical.rs) is compared over 360 duration and saturation cases. The [simulator](../crates/sim/src/whatif/timeline/continuous.rs) uses retained admissions and tests scheduling separately. |
| [Lending](PurrProofs/Lending.lean) | For positive card size and shard count, the inverse of the per-job floor gives the maximum aggregate offer safe under every split. | [Shared charge and offer functions](../crates/core/src/shares.rs). The controller also disables lending when the device has less than one MiB per shard. Tests compare 2,000 random valid parameter sets and exhaust small budgets. |
| [Checkpoint](PurrProofs/Checkpoint.lean) | A repeatable, uncancelled yield can resume exactly when the durable acknowledgement belongs to this attempt. Each link of an arbitrary restart chain requires fresh evidence. | [Rust decision](../crates/core/src/work.rs), compared over 120 combinations. User release, idle reclamation holds, policy cancellation, failures and retry limits are additional controller rules. |
| [Preemption](PurrProofs/Preemption.lean) | For any complete feasibility table, a chosen mask belongs to the table and has minimum population count. Absence of a result means every mask fails. | [Rust selector](../crates/core/src/preemption.rs). The comparison checks all Boolean tables for one to three candidates and 256 tables per size for four to seven, including non-monotone predicates. |
| [Guest hospitality (scalar)](PurrProofs/Hospitality.lean) | Two-pass LIFO `send_away` eviction (`pickPrefix` + `pruneRedundant`) preserves coverage of `short`, selects only non-leaving guests, strictly reduces active supply when evicting a nonzero guest, and `cappedGrant` bounds `endTime ≤ latest + minimum + grace`. | Models the scalar core of [`guests.rs`](../crates/core/src/sched/guests.rs). Audited by `AuditRunner.lean` (not yet driven by `Conform/Main.lean`); full multi-node pass-level hospitality remains tested in `hospitality/histories.rs`. |
| [Reservations & `Openings`](PurrProofs/Reservations.lean) | Block-maximum summaries hide no open node (`any_open_iff`, `filterBlocks_eq_filter_flatten`, `closed_all_checks_once`), `stayUntil` respects both `limit` and reservation `stop`, and valid periodic occurrences (`every ≥ stop - start`) never overlap. | Models [`openings.rs`](../crates/core/src/sched/openings.rs) and [`reserve.rs`](../crates/core/src/reserve.rs). Audited by `AuditRunner.lean` (not yet driven by `Conform/Main.lean`). |

The comparison runs the compiled Lean implementation via [Conform](Conform/Main.lean)
and [Rust tests](../crates/core/tests/lean_conformance.rs). The proofs do not certify
the sampling hardware, user checkpoint contents, feasibility oracle or the larger-set
victim heuristic. The bounded [protocol models](tla/README.md) cover a different
question, how those decisions interact with time, failures and release reports.

## Running it

```
just prove          # or proof/check.sh
```

builds the model and the proofs (warnings are errors), audits them (`AuditRunner.lean`: no
`sorry`, no axiom beyond `propext`, `Classical.choice` and `Quot.sound`, no unsafe or
replaced code, no file left out) and runs the comparison and the recorded counterexamples.
It needs `elan`; `lean-toolchain` pins the version, and there are no packages, not even
Mathlib. A build from nothing takes under half a minute on four CPUs.
`PURR_CONFORM_CASES=100000` compares more random problems. Without Lean the comparison
test says that it was skipped.

## Files

| Lean | Models | Holds |
|---|---|---|
| `Vec`, `Skyline` | `skyline.rs` | step functions of free resources |
| `Node` | `node.rs`, `shape.rs` | what fits a node, what a job takes of it |
| `Place`, `PlaceLaws` | `place.rs` | on which nodes, now or at the earliest |
| `Shape` | `request.rs` (`work_out`), `shape.rs` | from a request to a shape, the comparison of shapes |
| `Sched` | `sched.rs`, `pass.rs`, `queue.rs` | the queue, the pass, the operations between passes |
| `Ledger`, `Invariant`, `Pass` | | no oversubscription |
| `Order` | | jobs behind decide nothing for jobs ahead |
| `Shortcuts` | | what the pass skips changes nothing |
| `Starvation` | | the first waiting job keeps its promise |
| `PurrProofs/Hospitality.lean` | scalar `sched/guests.rs` | two-pass eviction coverage, idempotent leaving, capped grant bound (not yet in `Conform/Main.lean`) |
| `PurrProofs/Reservations.lean` | `openings.rs`, `reserve.rs` | block-max summary soundness, `stayUntil`, disjoint periodic intervals (not yet in `Conform/Main.lean`) |
| `Conform/Main.lean` | | the model as a program, one command a line |

## What the model covers

The queue and its ranks, passes begun anew and continued, reserve depth and the bound on
starts per call (the bound on what is looked at per call ends a call in the same way and is
tested: `a_pass_in_pieces_equals_one_pass`), reasons for waiting, array limits, one job in
several partitions, partition
policy (state, time, node and memory limits, default memory, tiers, exclusive), required and
excluded nodes, jobs on one node and on several, CPUs and cores, memory per node, CPU, GPU
or whole, counted resources with and without models, devices whole and shared, exclusive
jobs, the grace time, jobs past their limit, `free_node`, `set_end`, `set_usable`,
`set_throttle`, `dequeue`, rebuilding with `hold`, `estimate` and `check`.

## What it does not cover

- **Which** cores, and which of several equally good devices. The model counts cores. It
  assumes that `set_spots` and `set_slowed` were never called; with them only the choice
  among places that fit changes.
- **Guests**: partitions with `Spare`, lending (`Lend`), eviction and owners that wait for
  guests (`guests.rs`, `node/beside.rs`). No theorem here says anything about a cluster with
  a `Spare` partition. See *Open* below.
- The cache of shapes by request, the sharing of candidate lists, and the table of what nodes
  have free at most (`tops.rs`): the model works each shape out anew and looks at every node.
  The code with these shortcuts is compared with the model, and with itself without them.
- **How** the earliest start on several nodes is found. The model tries every instant at which
  something changes on some node. The code looks at a node only when that one can take more
  (`sweep.rs`). It is compared with the model, and with trying every instant. Nor does the model
  know that the code searches only once in a pass for each kind of job that has no time at all.
- `explain.rs` and the statistics.
- **Reservations** (`reserve.rs`), which are tested with random histories
  (`machine/tests/reserve_histories.rs`), and with them the table of how long nodes are there
  (`openings.rs`), by which `beyond_room` also tells that no node is there for long enough.
- Node features and `--constraint`, which narrow the list of nodes a job can go to.
- Nodes that are expected back in a moment (`set_expected`), which only changes the reason that
  waiting jobs are given.
- The controller (`machine/`): priorities, dependencies, arrays beyond their running limit,
  accounting, and persistence.

## What is proven

Names are theorem names in `PurrProofs/`. "Instant" means every instant, not only the
ends of segments.

### Skylines

- Taking an amount out of `[a, b)` changes what is free by exactly that amount at every
  instant inside and not at all outside; giving back likewise: `Sky.value_take`,
  `Sky.value_give`. Merging equal segments changes nothing: `Sky.value_merge`. Moving a
  skyline up to now changes nothing from now on: `Sky.value_advance`.
- `window_min` is the minimum over the window: `Sky.windowMin_le`, `Sky.le_windowMin`.
- `earliest`, with its shortcuts, returns the first instant from `from` on at which the
  window fits, and nothing only if there is no such instant: `Sky.earliest_some`,
  `Sky.earliest_none`. For a well-formed skyline within its capacity and a test that more
  free resources never turn down.

### Placement

`place` and `earliest` over nodes return only valid assignments and find one whenever there
is one, `earliest` at the earliest instant: `place_valid`, `place_complete`,
`earliest_valid`, `earliest_first`. No node of a valid assignment takes fewer tasks than the
others would leave for it, so nodes with room for less are passed over: `Valid.floor_le`. Nor
does any take more than some empty node has room for: `valid_most`. A node's `fits` is monotone,
so that choosing between devices is covered, what a job takes was free and is enough, and the
record of an allocation gives back what was reserved: `Node.fits_mono`, `Node.demand_le`,
`Node.fits_demand`, `Node.amountOf_demand`, `Node.maxTasks_spec`.

### No oversubscription

For every state a controller can reach (`Reachable`, with `Step` listing the operations),
whatever rule compares shapes:

- On every node and in every dimension the running jobs hold no more than there is:
  `Reachable.fits`.
- After a pass, on every node, in every dimension, at every instant from now on, what is
  free, what running jobs hold until their ends and what planned jobs will hold add up to
  the node: `Reachable.run_books`.

### Backfilling never delays anyone ahead

- What a pass has done after looking at the first `k` queue positions does not depend on
  the jobs from position `k` on: `walk_cut`.
- Queueing a job behind everyone and then walking the rest is the same as walking and then
  queueing, so a continued pass is one pass over the longer queue: `walk_enqueue`,
  `walk_continued`. **At one instant**: a pass continued later tries the new job from the
  later instant.

### The shortcuts change no decision

- A shape that could not start cannot start after more was taken: `Fails.shrunk`.
- A shape that `at_least_as_hard_as` a failed one cannot start either: `Fails.harder` with
  `hardSound_atLeastAsHard`.
- While no job is past its end, time passing starts nothing: `Fails.later`.
- A shape that asks more of every node than any had free when the pass began
  (`beyond_room`) has no place: `beyondRoom_fails`.
- Together: in every reachable state a pass gives the same starts, reasons and state (but
  for its memory) as a pass that remembers nothing, compares nothing and tries to place
  everything it looks at: `Reachable.run_plain`, `Reachable.run_forget`.

### No starvation

The **promise** to a job is an instant `B`: the running jobs leave room for it from `B` on,
and a pass that may be continued has planned it at `B` or earlier and keeps that room from
the jobs behind it (`Waits`). The job is the **head**: every entry ahead of it is removed or
may not start under its partition's policy.

- **A promise arises** when a pass begins anew and has, on reaching the job, planned and
  remembered nothing and has starts left, as when every job ahead was started, blocked or
  removed: it starts the job or plans it: `first_plan`. If the job fits the machine with
  nothing on it, it is promised no later than any instant after now by which all running
  jobs are expected to have ended. So the wait is at most the longest time any running job
  still has (limit and grace).
- **A pass** starts the job or keeps the promise. The promise moves only if some job is past
  its expected end when the pass begins, and then to the next instant at most: `Waits.run`.
- **Any history** of the events below keeps it: `Waits.events`. However many such events
  there are, the promise is never later than the larger of `B` and one instant after the
  last (`Events.promise_le`), and stays `B` if no pass finds a job past its end
  (`Events.punctual`).
- **It is kept**: the first pass at `B` or later that finds no job past its end starts the
  job: `Waits.starts`, `no_starvation`.

The events are: time passes; a running job ends on a node, or is given an earlier end; a job
is queued that ranks behind this one, or another is dequeued; a node enters service; an
array limit changes; a pass runs. **Not** among them, so assumed not to happen: a job is
queued ahead of it, a node leaves service, a running job is given a later end (that includes
an owner that waits for guests), or the controller restarts. The job must not be held back
by the limit of its own array, and no job ahead of it may be: a job ahead that is held by
its array limit can become eligible later and then goes first.

*Not* true, and not claimed: that the planned start of a job further back never moves later.

## What is only tested

- **That the model is the code.** `crates/core/tests/lean_conformance.rs` runs random
  histories through both and requires the same starts, places, planned instants, reasons,
  free resources and estimates after every operation: 10,000 problems on one to four or nine
  to fourteen nodes (weights, GPUs whole and in shares under two names, counted resources of
  several models, partitions with tiers, states and memory limits, grace, reserve depth,
  equal instants, continued passes, overdue jobs, rebuilding), and 5,000 problems on
  skylines alone. It also checks that no core is given to two jobs.
- **That the comparison has teeth.** Bugs were planted one at a time in a private copy of
  the scheduler. On the scheduler as it was before the work on guests all 21 were caught
  (skylines, placement, ties, the comparison of shapes, the memory of failures, shared and
  counted resources, reasons, passes given up). On the current one: seven in what has changed
  since and five of the earlier ones again; eleven are caught. The one that survives, dropping
  the check that an exclusive job finds every device free, makes no difference without spare
  partitions, since a job holds devices only along with cores.
- Guests: `crates/core/src/sched/tests/hospitality/`, not part of this model.

## What ties the model to the code

The theorems hold of the code if the code computes what the model computes (tested above)
and if:

1. The controller calls the scheduler as `Step` says. Numbers in a request are `u32` and a
   partition lists each node once; a job is queued only while it is neither running nor
   queued; ends are no later than `FAR`; only a node with cores enters service; `hold` is
   called only before anything is planned, for a job that is neither running nor queued, on
   nodes that still have everything their jobs hold (`Core::is_settled`), and every job
   holds a core on each of its nodes.
2. Instants are not negative and below `FAR` (`i64::MAX / 4` milliseconds).
3. No partition has `Spare` or `Lend`, and `set_spots` and `set_slowed` are not called.

Arithmetic that saturates in the code saturates in the model. One known difference: `gpus_on_node`
stops at `u32::MAX`, while the model's sum goes on. It takes requests for more than 2^32 GPUs a node
to notice, which are refused either way.

## Where the code was wrong

Each was found by modelling or comparing, confirmed by a test and fixed. The tests are in
`crates/core/tests/scheduler_counterexamples.rs` unless named otherwise.

| Case | Effect | Fix |
|---|---|---|
| `a_whole_node_job_starts_although_a_per_cpu_job_cannot` | `--mem=0` counted as harder than `--mem-per-cpu`; the job was planned for now and never started | one-node shapes have as candidates only nodes that hold all their tasks |
| `an_exclusive_job_waits_for_a_node_that_is_large_enough` | the same for exclusive jobs, whatever their CPU count | an exclusive job needs all cores and at least those of its tasks; the comparison was narrowed |
| `comparing_huge_shapes_does_not_overflow` | `u32` overflow in the comparison | computed in `u64` |
| `a_whole_gpu_is_not_shared_with_another_job` | under a sharing name other than `shard`, 150 of 100 units of a GPU were given out | a request for a device and a share of it is refused |
| `a_rebuilt_scheduler_remembers_which_counted_resource_is_held`, `counted_resources_of_several_models_add_up` | after a restart a counted resource was booked under another model, and given twice | the allocation records from which entry of the node each amount came |
| `a_job_without_duration_still_holds_its_resources`, `an_owner_cannot_oversubscribe_memory_with_a_zero_limit` | a limit of zero held nothing; two jobs of 30 GB started on 48 GB | a job holds for at least one instant |
| `the_first_job_is_not_delayed_by_late_reports` | late reports moved the head's plan a minute, and backfill delayed it | an overdue job is expected back at once |
| `a_job_that_starts_in_another_partition_gives_its_planned_place_back` (in `sched/tests.rs`) | a job planned under one partition and started under another left its plan behind, which held a place and used up one of the pass's plans | the pass gives itself up |

## Open

- **Owners that wait for guests.** An owner that is backfilled beside guests starts only when
they are gone, and is over that much later. It could put off the first waiting job again and
again: modelling it showed ten rounds that took a planned start from 600 s to 1480 s. It is now
placed only where there is time for its limit and for the grace of the guests.
[`PurrProofs/Hospitality.lean`](PurrProofs/Hospitality.lean) proves the scalar two-pass eviction
coverage, idempotent leaving transition, and capped-grant deadline bound; the full multi-node
pass-level guarantee remains tested with random histories (`guests_do_not_put_off_the_first_job`
in `hospitality/histories.rs`) rather than proved end to end.

On the guarantee in `docs/design/spare-capacity.md` that owners start exactly as they would
without guests: whether **one** owner has a place is decided from skylines that guests are
not in, which in the model is true by construction, so a theorem would say nothing. Over a
whole pass it holds only while every owner gets the nodes it would have got, as that
document says: two nodes of one weight and different size (8 and 6 cores) are enough for a guest
on the smaller to send an owner of 3 CPUs to the larger, where one of 7 behind it no longer
fits.

## Format-7 HA, replica, wire/store optimization, and ecosystem modules

The following zero-Mathlib modules extend the audited Lean 4 corpus (`AuditRunner.lean`) to the
Format-7 HA, read-replica, wire/store/CLI optimizations, and ecosystem state machines, paired
with live Rust Stage-1 BFS/property conformance tests in
`crates/core/tests/lean_format7_opt.rs` and `crates/ctld/tests/formal_trace_conformance.rs`:

- [`PurrProofs/HaFailover.lean`](PurrProofs/HaFailover.lean) — unbounded $\forall N$ majority
  quorum intersection and single-leader-per-epoch safety, 2-node + `WitnessArbiter` single-winner
  tie-breaking, strict lexicographic `EpochCursor`, durable node `LeaderFence` reload safety,
  standby WAL `truncation_floor` bounds, and `RedirectTracker` loop freedom and hop-bounded
  termination.
- [`PurrProofs/ReadReplicaOpt.lean`](PurrProofs/ReadReplicaOpt.lean) — monotonic out-of-order
  `ReadReplica::publish`, causal `ReadBarrier` fencing, `ReadRouter` health selection and
  primary fallback (`ReadYourWrites`), `ReadBatch` planned-start cache reuse soundness
  (`cx.planned == sched.planned()`), and `4 MiB` zero-copy `owe_shared_frame` queue bounds.
- [`PurrProofs/WireAndQueueOpt.lean`](PurrProofs/WireAndQueueOpt.lean) — single-flavor
  `Bounded` postcard serializer byte equivalence and atomic overflow rollback
  (`encode_raw_within` / `encode_within`), `Store` `Batch::absorb` offset-shifting associativity
  and slice preservation (`QUEUE = 512`), and `squeue` printable-ASCII fast-path,
  `partitions_cow`, and single-pass lexical sort strict-weak-order equivalence.
- [`PurrProofs/EcosystemOpt.lean`](PurrProofs/EcosystemOpt.lean) — `BurstBufferBook` pool
  capacity conservation and `StageOutFailed` unforced-teardown fencing, `PowerSaveTracker`
  idle hysteresis and boot-timeout fail-closed transitions, `RemoteLicenseCache` non-oversubscription
  under outage floors, and `WckeyBook` job/CPU-second rollup conservation.
- [`PurrProofs/ColumnarQueueOpt.lean`](PurrProofs/ColumnarQueueOpt.lean) — deduplicating
  `StringPool` interning (`intern_lookup_exact`, `intern_preserves_existing`,
  `intern_dedup_idempotent`, `intern_second_exact`), columnar `QueueRow` projection
  filter/sort equivalence (`queue_projection_preserves_filter_and_order`), strict wire-size
  reduction (`columnar_wire_bytes_strictly_smaller`), and dual-generation `(stateGen, plannedGen)`
  `QueueFrame` cache soundness (`read_batch_queue_cache_sound`).
- [`PurrProofs/NocowGroupCommit.lean`](PurrProofs/NocowGroupCommit.lean) — pre-zeroed
  `FS_NOCOW_FL` WAL segment recovery (`prezeroed_tail_never_valid_frame`,
  `nocow_inplace_crash_prefix_monotone`), contiguous batch coalescing
  (`coalesce_absorbs_contiguous_tickets`), and adaptive group-commit durability
  (`groupCommit_runOps_invariant`, `acked_ticket_survives_crash`).
- [`PurrProofs/Tls13AndIsolation.lean`](PurrProofs/Tls13AndIsolation.lean) — RFC 8446
  TLS 1.3 downgrade rejection (`downgrade_below_tls13_rejected`), `Finished` MAC transcript
  binding (`established_implies_transcript_bound_finished`), 96-bit AEAD record nonce injectivity
  (`seq_nonce_injective`), out-of-process SPANK crash/timeout daemon isolation
  (`spank_crash_or_timeout_preserves_daemon_invariant`), and per-job X11 proxy-cookie/UID
  isolation (`x11_proxy_cookie_uid_and_token_isolation`).
- [`PurrProofs/Lz4AndTreeBcast.lean`](PurrProofs/Lz4AndTreeBcast.lean) — bounded LZ4
  token-stream codec (`decode_encode_literal_roundtrip`, `decode_maxOut_strict_bound`,
  `decode_zero_offset_rejected`, `decode_oob_offset_rejected`, `decodeFrame_encodeFrame_exact`,
  `encodeFrame_never_expands`) and K-ary `--treewidth` broadcast tree topology
  (`parent_strict_descent`, `children_parent_bijection`, `children_fanout_bound`,
  `reachesRoot_all_below`).
- [`PurrProofs/HetJobResizeAndResv.lean`](PurrProofs/HetJobResizeAndResv.lean) — atomic
  multi-component `HetJob` placement (`hetjob_component_disjointness`,
  `hetjob_capacity_conservation_total`, `hetjob_failure_zero_partial_hold`), live running-job
  `NumNodes` shrink (`resize_shrink_capacity_conservation`,
  `resize_shrink_no_oversubscription`, `resize_shrink_enables_waiting_job`,
  `resize_grow_unauthorized_rejected`), `CoreCnt=` partial-node core reservation ACL/fallback
  (`acl_deny_overrides_allow`, `select_first_eligible_sound`, `admit_on_resv_preserves_wf`),
  and monotonic RAPL/NVML wrap-around energy deltas (`counterDelta_telescoping_single_wrap`,
  `multiDeviceEnergy_telescoping`).
- [`PurrProofs/MtlsX11AndDaemonHa.lean`](PurrProofs/MtlsX11AndDaemonHa.lean) — TLS 1.3
  `mTLS` dual-transcript binding (`mtls_accept_implies_full_binding`,
  `mtls_client_identity_non_equivocation`, `mtls_cipher_downgrade_detected`), multiplexed
  step-protocol X11 channel isolation (`x11_cross_channel_isolation`,
  `x11_setup_iff_uid_and_cookie`, `x11_xauthority_zero_real_bytes`, `x11_teardown_closes_all`),
  and live `purr-daemon` HA failover with `FS_NOCOW_FL` WAL segment rotation
  (`failover_causal_ryw_monotonic`, `promotion_preserves_committed_jobs`,
  `wal_rotation_preserves_all_committed_frames`).
- [`PurrProofs/PipelinedTreeBcastOpt.lean`](PurrProofs/PipelinedTreeBcastOpt.lean) — encode-once
  pre-compressed K-ary broadcast (`encodeOnce_compress_le_naive`, `encodeOnce_compress_lt_naive`,
  `encodeOnce_every_node_decodes_exact`, `preparedChunks_never_expand`), recursive subtree
  partition and single-delivery completeness (`partitionSubtrees_fanout_le`,
  `partitionSubtrees_pairwise_disjoint`, `collectRelayedNodes_eq_targets`,
  `collectRelayedNodes_single_delivery`), and atomic staging publication
  (`no_partial_or_corrupt_publish`, `force_false_preserves_existing`,
  `exact_size_verified_publishes`, `broadcast_end_to_end_stage_exact`).
- [`PurrProofs/DAsyncWalAndEventHaOpt.lean`](PurrProofs/DAsyncWalAndEventHaOpt.lean) —
  single-syscall `RWF_DSYNC` in-place WAL refinement (`pwriteDsync_refines_writeThenFdatasync`,
  `pwriteDsync_batch_syscalls_halved`, `pwriteDsync_recovery_eq_clean_and_torn`), adaptive
  burst coalescing (`qd1_zero_added_delay`,
  `burst_coalesce_preserves_ticket_contiguity_and_durability`), and event-driven HA replication
  with opt-in quorum ack fencing (`event_wake_zero_timer_wait`,
  `quorum_acked_survives_primary_disk_loss`, `promoted_standby_rejects_late_sync`).
- [`PurrProofs/SharedGpuAndFastBootOpt.lean`](PurrProofs/SharedGpuAndFastBootOpt.lean) —
  conservation-bounded, stranger-discounted proportional GPU energy attribution
  (`sum_runWeights_le_totalWeight`, `proportional_energy_conserved`, `stranger_discount_bound`,
  `sole_owner_exact_delta`, `counter_reset_or_stale_gap_zero`, `mid_interval_arrival_unbilled`),
  cold-boot exponential micro-backoff (`first_retry_saves_48ms`, `backoffAt_mono`,
  `backoffAt_le_cap`, `backoff_overshoot_lt`), and warm-meter idle keepalive
  (`warm_meter_back_to_back_single_spawn`, `warm_meter_saves_spawns`,
  `idle_ge_keepalive_turns_off`).
