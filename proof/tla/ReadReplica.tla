--------------------------- MODULE ReadReplica ---------------------------
(*
Models horizontal snapshot read replicas, ReadRouter health/barrier routing,
and ReadBatch planned-start cache reuse:
- crates/ctld/src/replica.rs: ReadReplica::publish ignores seq <= current;
  ReadReplica::query fails closed with NotReady or Stale when have < min_seq.
- crates/cli/src/read_route.rs: select_read_target chooses a healthy replica
  meeting the causal barrier or falls back to the primary.
- crates/ctld/src/reader.rs: ReadBatch::reusable requires matching applied
  sequence and scheduler planned-start projection (cx.planned = sched.planned).
*)
EXTENDS Naturals

CONSTANTS Mutations

Replicas == {"r1", "r2"}
MaxSeq == 3
MaxPlanned == 2
Seqs == 0..MaxSeq
Plans == 0..MaxPlanned

VARIABLES
    primSeq,          \* Primary monotonic commit sequence in 0..3
    primPlanned,      \* Scheduler backfill planned-start version in 0..2
    repSeq,           \* [Replicas -> {"none"} \cup 0..3]
    repHigh,          \* [Replicas -> -1 encoded as 0 with repHas] highest accepted seq
    repHas,           \* [Replicas -> BOOLEAN] TRUE after first accepted publish
    healthy,          \* [Replicas -> BOOLEAN] ReadRouter health mark
    servedSeq,        \* Sequence served on the most recent ReadRouter query
    servedMin,        \* Causal min_seq barrier required on the most recent query
    routedUnhealthy,  \* TRUE if a query was ever routed to an unhealthy replica
    cacheValid,       \* TRUE once ReadBatch holds a cached listing
    cacheSeq,         \* Primary seq captured by the cached ReadBatch
    cachePlanned,     \* Backfill planned version captured by the cached ReadBatch
    stalePlannedRead, \* TRUE if a cache hit reused an older planned projection
    sawOutOfOrder,    \* Reachability witness: stale/older snapshot ignored
    sawStaleFallback, \* Reachability witness: healthy stale replica fell back to primary
    sawPlanCacheHit   \* Reachability witness: cache hit after a planned update

vars == <<
    primSeq, primPlanned, repSeq, repHas, repHigh, healthy,
    servedSeq, servedMin, routedUnhealthy,
    cacheValid, cacheSeq, cachePlanned, stalePlannedRead,
    sawOutOfOrder, sawStaleFallback, sawPlanCacheHit
>>

Init ==
    /\ primSeq = 0
    /\ primPlanned = 0
    /\ repSeq = [r \in Replicas |-> "none"]
    /\ repHas = [r \in Replicas |-> FALSE]
    /\ repHigh = [r \in Replicas |-> 0]
    /\ healthy = [r \in Replicas |-> TRUE]
    /\ servedSeq = 0
    /\ servedMin = 0
    /\ routedUnhealthy = FALSE
    /\ cacheValid = FALSE
    /\ cacheSeq = 0
    /\ cachePlanned = 0
    /\ stalePlannedRead = FALSE
    /\ sawOutOfOrder = FALSE
    /\ sawStaleFallback = FALSE
    /\ sawPlanCacheHit = FALSE

\* Primary commits a new durable state version.
PrimaryWrite ==
    /\ primSeq < MaxSeq
    /\ primSeq' = primSeq + 1
    /\ UNCHANGED <<
        primPlanned, repSeq, repHas, repHigh, healthy,
        servedSeq, servedMin, routedUnhealthy,
        cacheValid, cacheSeq, cachePlanned, stalePlannedRead,
        sawOutOfOrder, sawStaleFallback, sawPlanCacheHit
       >>

\* Backfill updates planned-start projections without advancing primSeq.
BackfillPlan ==
    /\ primPlanned < MaxPlanned
    /\ primPlanned' = primPlanned + 1
    /\ UNCHANGED <<
        primSeq, repSeq, repHas, repHigh, healthy,
        servedSeq, servedMin, routedUnhealthy,
        cacheValid, cacheSeq, cachePlanned, stalePlannedRead,
        sawOutOfOrder, sawStaleFallback, sawPlanCacheHit
       >>

\* Asynchronous, out-of-order, or duplicate snapshot delivery from primary to replica r.
Publish(r, s) ==
    /\ s \in 0..primSeq
    /\ IF ~repHas[r] THEN
           /\ repSeq' = [repSeq EXCEPT ![r] = s]
           /\ repHas' = [repHas EXCEPT ![r] = TRUE]
           /\ repHigh' = [repHigh EXCEPT ![r] = s]
           /\ UNCHANGED sawOutOfOrder
       ELSE IF s > repSeq[r] THEN
           /\ repSeq' = [repSeq EXCEPT ![r] = s]
           /\ repHigh' = [repHigh EXCEPT ![r] = s]
           /\ UNCHANGED <<repHas, sawOutOfOrder>>
       ELSE IF s < repSeq[r] THEN
           IF "RegressedPublish" \in Mutations THEN
               /\ repSeq' = [repSeq EXCEPT ![r] = s]
               /\ UNCHANGED <<repHas, repHigh, sawOutOfOrder>>
           ELSE
               /\ sawOutOfOrder' = TRUE
               /\ UNCHANGED <<repSeq, repHas, repHigh>>
       ELSE
           \* Duplicate equal sequence: ignored without changing repSeq.
           /\ UNCHANGED <<repSeq, repHas, repHigh, sawOutOfOrder>>
    /\ UNCHANGED <<
        primSeq, primPlanned, healthy,
        servedSeq, servedMin, routedUnhealthy,
        cacheValid, cacheSeq, cachePlanned, stalePlannedRead,
        sawStaleFallback, sawPlanCacheHit
       >>

\* ReadRouter marks a replica healthy or unhealthy.
SetHealth(r, ok) ==
    /\ healthy[r] # ok
    /\ healthy' = [healthy EXCEPT ![r] = ok]
    /\ UNCHANGED <<
        primSeq, primPlanned, repSeq, repHas, repHigh,
        servedSeq, servedMin, routedUnhealthy,
        cacheValid, cacheSeq, cachePlanned, stalePlannedRead,
        sawOutOfOrder, sawStaleFallback, sawPlanCacheHit
       >>

MeetsBarrier(r, minSeq) ==
    /\ healthy[r]
    /\ repHas[r]
    /\ repSeq[r] >= minSeq

\* ReadRouter serves a read-your-writes query requiring minSeq = primSeq.
RouteReplicaRead(r) ==
    /\ healthy[r]
    /\ repHas[r]
    /\ (repSeq[r] >= primSeq \/ "StaleReplicaAccepted" \in Mutations)
    /\ servedSeq' = repSeq[r]
    /\ servedMin' = primSeq
    /\ routedUnhealthy' = (routedUnhealthy \/ ~healthy[r])
    /\ UNCHANGED <<
        primSeq, primPlanned, repSeq, repHas, repHigh, healthy,
        cacheValid, cacheSeq, cachePlanned, stalePlannedRead,
        sawOutOfOrder, sawStaleFallback, sawPlanCacheHit
       >>

RoutePrimaryFallback ==
    /\ ~\E r \in Replicas : MeetsBarrier(r, primSeq)
    /\ servedSeq' = primSeq
    /\ servedMin' = primSeq
    /\ sawStaleFallback' = (sawStaleFallback \/ (\E r \in Replicas : healthy[r] /\ repHas[r] /\ repSeq[r] < primSeq))
    /\ UNCHANGED <<
        primSeq, primPlanned, repSeq, repHas, repHigh, healthy,
        routedUnhealthy,
        cacheValid, cacheSeq, cachePlanned, stalePlannedRead,
        sawOutOfOrder, sawPlanCacheHit
       >>

\* ReadBatch lookup/fill using (primSeq, primPlanned) reuse key.
CacheLookupOrFill ==
    /\ IF cacheValid /\ cacheSeq = primSeq /\ (cachePlanned = primPlanned \/ "IgnorePlannedInCache" \in Mutations) THEN
           /\ stalePlannedRead' = (stalePlannedRead \/ cachePlanned # primPlanned)
           /\ sawPlanCacheHit' = (sawPlanCacheHit \/ (primPlanned > 0 /\ cachePlanned = primPlanned))
           /\ UNCHANGED <<cacheValid, cacheSeq, cachePlanned>>
       ELSE
           /\ cacheValid' = TRUE
           /\ cacheSeq' = primSeq
           /\ cachePlanned' = primPlanned
           /\ UNCHANGED <<stalePlannedRead, sawPlanCacheHit>>
    /\ UNCHANGED <<
        primSeq, primPlanned, repSeq, repHas, repHigh, healthy,
        servedSeq, servedMin, routedUnhealthy,
        sawOutOfOrder, sawStaleFallback
       >>

Done ==
    /\ primSeq = MaxSeq
    /\ primPlanned = MaxPlanned
    /\ sawOutOfOrder
    /\ sawStaleFallback
    /\ sawPlanCacheHit

Next ==
    \/ PrimaryWrite
    \/ BackfillPlan
    \/ \E r \in Replicas, s \in Seqs : Publish(r, s)
    \/ \E r \in Replicas, ok \in BOOLEAN : SetHealth(r, ok)
    \/ \E r \in Replicas : RouteReplicaRead(r)
    \/ RoutePrimaryFallback
    \/ CacheLookupOrFill
    \/ (Done /\ UNCHANGED vars)

Spec == Init /\ [][Next]_vars

CausalReadYourWrites ==
    servedSeq >= servedMin

ReplicaSeqMonotonic ==
    \A r \in Replicas : repHas[r] => repSeq[r] >= repHigh[r]

PlannedCacheSound ==
    ~stalePlannedRead

RouterSkipsUnhealthy ==
    ~routedUnhealthy

ReachWitnessNotFound ==
    ~(sawOutOfOrder /\ sawStaleFallback /\ sawPlanCacheHit)
==========================================================================
