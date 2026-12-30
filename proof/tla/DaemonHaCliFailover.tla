----------------------- MODULE DaemonHaCliFailover -----------------------
(*
Models live purr-daemon HA cluster failover paired with:
- Single-primary-per-epoch promotion over a majority quorum of daemons.
- Pre-zeroed FS_NOCOW_FL WAL segment rotation preserving all sealed frames.
- CLI Controller::connect causal minSeq barrier enforcing Read-Your-Writes
  monotonicity across primary SIGKILL and failover.
*)
EXTENDS Naturals, FiniteSets

CONSTANTS Mutations

Nodes == {"d1", "d2", "d3"}
MaxEpoch == 2
Epochs == 1..MaxEpoch
MaxSeq == 2
MaxSegs == 2
MaxCrashes == 1

VARIABLES
    role,                \* [Nodes -> {"primary", "standby", "dead"}]
    epoch,               \* [Nodes -> 0..MaxEpoch]
    clusterEpoch,        \* Highest leader epoch in 1..MaxEpoch
    leaderHist,          \* SUBSET (Epochs \X Nodes)
    logSeq,              \* [Nodes -> 0..MaxSeq] WAL prefix replicated per daemon
    committedSeq,        \* Highest quorum-committed sequence (0..MaxSeq)
    cliMinSeq,           \* CLI lastWriteSeq causal barrier (0..MaxSeq)
    cliObservedSeq,      \* Most recent sequence observed by CLI read
    cliReadStale,        \* TRUE if CLI read ever returned seq < cliMinSeq
    walSegCount,         \* Active segment ordinal (1..MaxSegs)
    walSealed,           \* Frames sealed in rotated previous segment(s)
    walActive,           \* Frames appended to active segment
    walClobbered,        \* TRUE if segment rotation dropped committed active frames
    crashesUsed,         \* Primary kills executed (0..MaxCrashes)
    wroteEp1,            \* Reachability witness: committed in epoch 1
    failedOver,          \* Reachability witness: promoted standby in epoch 2
    wroteEp2,            \* Reachability witness: committed in epoch 2
    cliCausalFailoverOk  \* Reachability witness: CLI read new epoch-2 primary >= minSeq

vars == <<
    role, epoch, clusterEpoch, leaderHist, logSeq, committedSeq,
    cliMinSeq, cliObservedSeq, cliReadStale,
    walSegCount, walSealed, walActive, walClobbered, crashesUsed,
    wroteEp1, failedOver, wroteEp2, cliCausalFailoverOk
>>

Init ==
    /\ role = [n \in Nodes |-> IF n = "d1" THEN "primary" ELSE "standby"]
    /\ epoch = [n \in Nodes |-> IF n = "d1" THEN 1 ELSE 0]
    /\ clusterEpoch = 1
    /\ leaderHist = {<<1, "d1">>}
    /\ logSeq = [n \in Nodes |-> 0]
    /\ committedSeq = 0
    /\ cliMinSeq = 0
    /\ cliObservedSeq = 0
    /\ cliReadStale = FALSE
    /\ walSegCount = 1
    /\ walSealed = {}
    /\ walActive = {}
    /\ walClobbered = FALSE
    /\ crashesUsed = 0
    /\ wroteEp1 = FALSE
    /\ failedOver = FALSE
    /\ wroteEp2 = FALSE
    /\ cliCausalFailoverOk = FALSE

TypeOK ==
    /\ role \in [Nodes -> {"primary", "standby", "dead"}]
    /\ epoch \in [Nodes -> 0..MaxEpoch]
    /\ clusterEpoch \in Epochs
    /\ leaderHist \in SUBSET (Epochs \X Nodes)
    /\ logSeq \in [Nodes -> 0..MaxSeq]
    /\ committedSeq \in 0..MaxSeq
    /\ cliMinSeq \in 0..MaxSeq
    /\ cliObservedSeq \in 0..MaxSeq
    /\ cliReadStale \in BOOLEAN
    /\ walSegCount \in 1..MaxSegs
    /\ walSealed \in SUBSET (1..MaxSeq)
    /\ walActive \in SUBSET (1..MaxSeq)
    /\ walClobbered \in BOOLEAN
    /\ crashesUsed \in 0..MaxCrashes
    /\ wroteEp1 \in BOOLEAN
    /\ failedOver \in BOOLEAN
    /\ wroteEp2 \in BOOLEAN
    /\ cliCausalFailoverOk \in BOOLEAN

PrimaryAppend(p) ==
    /\ role[p] = "primary"
    /\ logSeq[p] < MaxSeq
    /\ logSeq' = [logSeq EXCEPT ![p] = logSeq[p] + 1]
    /\ UNCHANGED <<
        role, epoch, clusterEpoch, leaderHist, committedSeq,
        cliMinSeq, cliObservedSeq, cliReadStale,
        walSegCount, walSealed, walActive, walClobbered, crashesUsed,
        wroteEp1, failedOver, wroteEp2, cliCausalFailoverOk
       >>

Replicate(p, s) ==
    /\ p # s
    /\ role[p] = "primary"
    /\ role[s] = "standby"
    /\ logSeq[s] < logSeq[p]
    /\ logSeq' = [logSeq EXCEPT ![s] = logSeq[s] + 1]
    /\ UNCHANGED <<
        role, epoch, clusterEpoch, leaderHist, committedSeq,
        cliMinSeq, cliObservedSeq, cliReadStale,
        walSegCount, walSealed, walActive, walClobbered, crashesUsed,
        wroteEp1, failedOver, wroteEp2, cliCausalFailoverOk
       >>

QuorumCommitAndAck(p) ==
    /\ role[p] = "primary"
    /\ logSeq[p] > committedSeq
    /\ Cardinality({n \in Nodes : logSeq[n] >= logSeq[p]}) >= 2
    /\ committedSeq' = logSeq[p]
    /\ walActive' = walActive \cup ((committedSeq + 1)..logSeq[p])
    /\ cliMinSeq' = (IF logSeq[p] > cliMinSeq THEN logSeq[p] ELSE cliMinSeq)
    /\ wroteEp1' = (wroteEp1 \/ clusterEpoch = 1)
    /\ wroteEp2' = (wroteEp2 \/ clusterEpoch > 1)
    /\ UNCHANGED <<
        role, epoch, clusterEpoch, leaderHist, logSeq,
        cliObservedSeq, cliReadStale,
        walSegCount, walSealed, walClobbered, crashesUsed,
        failedOver, cliCausalFailoverOk
       >>

\* Rotate active pre-zeroed FS_NOCOW_FL WAL segment; mutant SegmentClobber drops walActive.
RotateWalSegment ==
    /\ walSegCount < MaxSegs
    /\ walActive # {}
    /\ walSegCount' = walSegCount + 1
    /\ IF "SegmentClobber" \in Mutations THEN
           /\ walSealed' = walSealed
           /\ walActive' = {}
           /\ walClobbered' = TRUE
       ELSE
           /\ walSealed' = walSealed \cup walActive
           /\ walActive' = {}
           /\ UNCHANGED walClobbered
    /\ UNCHANGED <<
        role, epoch, clusterEpoch, leaderHist, logSeq, committedSeq,
        cliMinSeq, cliObservedSeq, cliReadStale, crashesUsed,
        wroteEp1, failedOver, wroteEp2, cliCausalFailoverOk
       >>

PrimaryKill(p) ==
    /\ role[p] = "primary"
    /\ crashesUsed < MaxCrashes
    /\ role' = [role EXCEPT ![p] = "dead"]
    /\ crashesUsed' = crashesUsed + 1
    /\ UNCHANGED <<
        epoch, clusterEpoch, leaderHist, logSeq, committedSeq,
        cliMinSeq, cliObservedSeq, cliReadStale,
        walSegCount, walSealed, walActive, walClobbered,
        wroteEp1, failedOver, wroteEp2, cliCausalFailoverOk
       >>

PromoteStandby(s) ==
    /\ role[s] = "standby"
    /\ ~\E p \in Nodes : role[p] = "primary"
    /\ clusterEpoch < MaxEpoch
    /\ logSeq[s] >= committedSeq
    /\ Cardinality({n \in Nodes : role[n] # "dead"}) >= 2
    /\ LET nextEp == clusterEpoch + 1
       IN  /\ clusterEpoch' = nextEp
           /\ role' = [role EXCEPT ![s] = "primary"]
           /\ epoch' = [epoch EXCEPT ![s] = nextEp]
           /\ leaderHist' = leaderHist \cup {<<nextEp, s>>}
           /\ failedOver' = TRUE
    /\ UNCHANGED <<
        logSeq, committedSeq, cliMinSeq, cliObservedSeq, cliReadStale,
        walSegCount, walSealed, walActive, walClobbered, crashesUsed,
        wroteEp1, wroteEp2, cliCausalFailoverOk
       >>

\* Mutant DualPrimary: promotes a standby in the active epoch alongside existing primary.
MutantDualPrimary(s) ==
    /\ "DualPrimary" \in Mutations
    /\ role[s] = "standby"
    /\ logSeq[s] >= committedSeq
    /\ \E p \in Nodes : (role[p] = "primary" /\ epoch[p] = clusterEpoch)
    /\ role' = [role EXCEPT ![s] = "primary"]
    /\ epoch' = [epoch EXCEPT ![s] = clusterEpoch]
    /\ leaderHist' = leaderHist \cup {<<clusterEpoch, s>>}
    /\ UNCHANGED <<
        clusterEpoch, logSeq, committedSeq, cliMinSeq, cliObservedSeq, cliReadStale,
        walSegCount, walSealed, walActive, walClobbered, crashesUsed,
        wroteEp1, failedOver, wroteEp2, cliCausalFailoverOk
       >>

\* CLI connect/read; mutant UncommittedRead ignores causal cliMinSeq barrier.
CliConnectRead(n) ==
    /\ role[n] # "dead"
    /\ (logSeq[n] >= cliMinSeq \/ "UncommittedRead" \in Mutations)
    /\ cliObservedSeq' = logSeq[n]
    /\ cliReadStale' = (cliReadStale \/ logSeq[n] < cliMinSeq)
    /\ cliCausalFailoverOk' = (
        cliCausalFailoverOk
        \/ (failedOver /\ wroteEp2 /\ logSeq[n] >= cliMinSeq /\ role[n] = "primary")
       )
    /\ UNCHANGED <<
        role, epoch, clusterEpoch, leaderHist, logSeq, committedSeq,
        cliMinSeq, walSegCount, walSealed, walActive, walClobbered, crashesUsed,
        wroteEp1, failedOver, wroteEp2
       >>

Done ==
    /\ failedOver
    /\ wroteEp1
    /\ wroteEp2
    /\ cliCausalFailoverOk
    /\ walSegCount = MaxSegs

Next ==
    \/ \E p \in Nodes : PrimaryAppend(p)
    \/ \E p, s \in Nodes : Replicate(p, s)
    \/ \E p \in Nodes : QuorumCommitAndAck(p)
    \/ RotateWalSegment
    \/ \E p \in Nodes : PrimaryKill(p)
    \/ \E s \in Nodes : PromoteStandby(s)
    \/ \E s \in Nodes : MutantDualPrimary(s)
    \/ \E n \in Nodes : CliConnectRead(n)
    \/ (Done /\ UNCHANGED vars)

Spec == Init /\ [][Next]_vars

SinglePrimaryPerEpoch ==
    /\ \A e \in Epochs, n1, n2 \in Nodes :
           (<<e, n1>> \in leaderHist /\ <<e, n2>> \in leaderHist) => n1 = n2
    /\ \A n1, n2 \in Nodes :
           (role[n1] = "primary" /\ role[n2] = "primary" /\ epoch[n1] = epoch[n2]) => n1 = n2

WalRotationPreservesCommitted ==
    /\ ~walClobbered
    /\ (1..committedSeq) \subseteq (walSealed \cup walActive)

CliCausalReadYourWrites ==
    ~cliReadStale

PrimaryHasCommittedPrefix ==
    \A p \in Nodes : role[p] = "primary" => logSeq[p] >= committedSeq

ReachWitnessNotFound ==
    ~(wroteEp1
      /\ failedOver
      /\ wroteEp2
      /\ cliCausalFailoverOk
      /\ walSegCount = MaxSegs
      /\ ~walClobbered
      /\ ~cliReadStale)
============================================================================
