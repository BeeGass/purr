------------------------- MODULE LiveHaCluster -------------------------
(*
Models a 3-node live HA socket cluster (c1, c2, c3):
- Primary lease and monotonic epoch fencing across failover, quorum-backed
  WAL replication to standbys, and node LeaderFence rejection of stale epochs.
- Standby ReadReplica enforcing causal min_seq barriers from client watermark.
- Client RedirectTracker with bounded hop budget and loop-free visited set.
*)
EXTENDS Naturals, FiniteSets

CONSTANTS Mutations

Nodes == {"c1", "c2", "c3"}
MaxEpoch == 2
Epochs == 1..MaxEpoch
MaxSeq == 2
MaxCrashes == 1
MaxHops == 2

VARIABLES
    role,                             \* [Nodes -> {"primary", "standby", "fenced"}]
    epoch,                            \* [Nodes -> 0..MaxEpoch]
    clusterEpoch,                     \* Current highest leader epoch in 1..MaxEpoch
    leaseActive,                      \* [Nodes -> BOOLEAN]
    leaderHist,                       \* SUBSET (Epochs \X Nodes) recording promoted leaders
    logSeq,                           \* [Nodes -> 0..MaxSeq] WAL replication prefix per node
    committedSeq,                     \* Highest quorum-committed sequence in 0..MaxSeq
    crashesUsed,                      \* Primary crashes executed (0..MaxCrashes)
    nodeEpoch,                        \* Highest epoch registered at compute-node LeaderFence
    staleOrderAccepted,               \* TRUE if LeaderFence ever accepted e < nodeEpoch
    clientWatermark,                  \* Causal min_seq watermark observed by client
    readCausalViolation,              \* TRUE if any replica read served seq < clientWatermark
    redirActive,                      \* TRUE while client RedirectTracker is chasing redirects
    redirHops,                        \* Redirect hop counter (0..MaxHops+1)
    redirVisited,                     \* Nodes already visited in the active redirect chain
    redirLooped,                      \* TRUE if RedirectTracker revisited a node
    wroteEpochOne,                    \* Reachability witness: commit completed in epoch 1
    wroteAfterFailover,               \* Reachability witness: commit completed in epoch 2
    sawCausalReplicaReadAfterFailover \* Reachability witness: causal standby read after epoch-2 commit

vars == <<
    role, epoch, clusterEpoch, leaseActive, leaderHist,
    logSeq, committedSeq, crashesUsed, nodeEpoch, staleOrderAccepted,
    clientWatermark, readCausalViolation,
    redirActive, redirHops, redirVisited, redirLooped,
    wroteEpochOne, wroteAfterFailover, sawCausalReplicaReadAfterFailover
>>

Init ==
    /\ role = [n \in Nodes |-> IF n = "c1" THEN "primary" ELSE "standby"]
    /\ epoch = [n \in Nodes |-> IF n = "c1" THEN 1 ELSE 0]
    /\ clusterEpoch = 1
    /\ leaseActive = [n \in Nodes |-> (n = "c1")]
    /\ leaderHist = {<<1, "c1">>}
    /\ logSeq = [n \in Nodes |-> 0]
    /\ committedSeq = 0
    /\ crashesUsed = 0
    /\ nodeEpoch = 1
    /\ staleOrderAccepted = FALSE
    /\ clientWatermark = 0
    /\ readCausalViolation = FALSE
    /\ redirActive = FALSE
    /\ redirHops = 0
    /\ redirVisited = {}
    /\ redirLooped = FALSE
    /\ wroteEpochOne = FALSE
    /\ wroteAfterFailover = FALSE
    /\ sawCausalReplicaReadAfterFailover = FALSE

TypeOK ==
    /\ role \in [Nodes -> {"primary", "standby", "fenced"}]
    /\ epoch \in [Nodes -> 0..MaxEpoch]
    /\ clusterEpoch \in Epochs
    /\ leaseActive \in [Nodes -> BOOLEAN]
    /\ leaderHist \in SUBSET (Epochs \X Nodes)
    /\ logSeq \in [Nodes -> 0..MaxSeq]
    /\ committedSeq \in 0..MaxSeq
    /\ crashesUsed \in 0..MaxCrashes
    /\ nodeEpoch \in Epochs
    /\ staleOrderAccepted \in BOOLEAN
    /\ clientWatermark \in 0..MaxSeq
    /\ readCausalViolation \in BOOLEAN
    /\ redirActive \in BOOLEAN
    /\ redirHops \in 0..(MaxHops + 1)
    /\ redirVisited \in SUBSET Nodes
    /\ redirLooped \in BOOLEAN
    /\ wroteEpochOne \in BOOLEAN
    /\ wroteAfterFailover \in BOOLEAN
    /\ sawCausalReplicaReadAfterFailover \in BOOLEAN

\* Active primary registered at compute node appends a new WAL record.
PrimaryWrite(p) ==
    /\ role[p] = "primary"
    /\ nodeEpoch = epoch[p]
    /\ logSeq[p] < MaxSeq
    /\ logSeq' = [logSeq EXCEPT ![p] = logSeq[p] + 1]
    /\ UNCHANGED <<
        role, epoch, clusterEpoch, leaseActive, leaderHist,
        committedSeq, crashesUsed, nodeEpoch, staleOrderAccepted,
        clientWatermark, readCausalViolation,
        redirActive, redirHops, redirVisited, redirLooped,
        wroteEpochOne, wroteAfterFailover, sawCausalReplicaReadAfterFailover
       >>

\* Primary streams the next sequential WAL entry to a standby.
Replicate(p, s) ==
    /\ p # s
    /\ role[p] = "primary"
    /\ role[s] = "standby"
    /\ logSeq[s] < logSeq[p]
    /\ logSeq' = [logSeq EXCEPT ![s] = logSeq[s] + 1]
    /\ UNCHANGED <<
        role, epoch, clusterEpoch, leaseActive, leaderHist,
        committedSeq, crashesUsed, nodeEpoch, staleOrderAccepted,
        clientWatermark, readCausalViolation,
        redirActive, redirHops, redirVisited, redirLooped,
        wroteEpochOne, wroteAfterFailover, sawCausalReplicaReadAfterFailover
       >>

\* Primary commits once a majority quorum holds logSeq[p] and advances client watermark.
CommitAndAckWrite(p) ==
    /\ role[p] = "primary"
    /\ nodeEpoch = epoch[p]
    /\ logSeq[p] > committedSeq
    /\ Cardinality({n \in Nodes : logSeq[n] >= logSeq[p]}) >= 2
    /\ committedSeq' = logSeq[p]
    /\ clientWatermark' = (IF logSeq[p] > clientWatermark THEN logSeq[p] ELSE clientWatermark)
    /\ wroteEpochOne' = (wroteEpochOne \/ clusterEpoch = 1)
    /\ wroteAfterFailover' = (wroteAfterFailover \/ clusterEpoch > 1)
    /\ UNCHANGED <<
        role, epoch, clusterEpoch, leaseActive, leaderHist,
        logSeq, crashesUsed, nodeEpoch, staleOrderAccepted,
        readCausalViolation,
        redirActive, redirHops, redirVisited, redirLooped,
        sawCausalReplicaReadAfterFailover
       >>

\* Primary crashes and loses its lease / is fenced out.
PrimaryCrash(p) ==
    /\ role[p] = "primary"
    /\ crashesUsed < MaxCrashes
    /\ role' = [role EXCEPT ![p] = "fenced"]
    /\ leaseActive' = [leaseActive EXCEPT ![p] = FALSE]
    /\ crashesUsed' = crashesUsed + 1
    /\ UNCHANGED <<
        epoch, clusterEpoch, leaderHist,
        logSeq, committedSeq, nodeEpoch, staleOrderAccepted,
        clientWatermark, readCausalViolation,
        redirActive, redirHops, redirVisited, redirLooped,
        wroteEpochOne, wroteAfterFailover, sawCausalReplicaReadAfterFailover
       >>

\* Qualified standby promotes to epoch + 1 once old primary lease is gone.
PromoteStandby(s) ==
    /\ role[s] = "standby"
    /\ ~\E p \in Nodes : role[p] = "primary"
    /\ clusterEpoch < MaxEpoch
    /\ logSeq[s] >= committedSeq
    /\ Cardinality({n \in Nodes : role[n] # "fenced"}) >= 2
    /\ LET nextEp == clusterEpoch + 1
       IN  /\ clusterEpoch' = nextEp
           /\ role' = [role EXCEPT ![s] = "primary"]
           /\ epoch' = [epoch EXCEPT ![s] = nextEp]
           /\ leaseActive' = [leaseActive EXCEPT ![s] = TRUE]
           /\ leaderHist' = leaderHist \cup {<<nextEp, s>>}
    /\ UNCHANGED <<
        logSeq, committedSeq, crashesUsed, nodeEpoch, staleOrderAccepted,
        clientWatermark, readCausalViolation,
        redirActive, redirHops, redirVisited, redirLooped,
        wroteEpochOne, wroteAfterFailover, sawCausalReplicaReadAfterFailover
       >>

\* Mutant SplitBrain: standby promotes in current epoch before old primary lease expires.
PromoteSplitBrain(s) ==
    /\ "SplitBrain" \in Mutations
    /\ role[s] = "standby"
    /\ logSeq[s] >= committedSeq
    /\ \E p \in Nodes : (role[p] = "primary" /\ leaseActive[p] /\ epoch[p] = clusterEpoch)
    /\ role' = [role EXCEPT ![s] = "primary"]
    /\ epoch' = [epoch EXCEPT ![s] = clusterEpoch]
    /\ leaseActive' = [leaseActive EXCEPT ![s] = TRUE]
    /\ leaderHist' = leaderHist \cup {<<clusterEpoch, s>>}
    /\ UNCHANGED <<
        clusterEpoch, logSeq, committedSeq, crashesUsed, nodeEpoch, staleOrderAccepted,
        clientWatermark, readCausalViolation,
        redirActive, redirHops, redirVisited, redirLooped,
        wroteEpochOne, wroteAfterFailover, sawCausalReplicaReadAfterFailover
       >>

\* Compute node registers the newly promoted primary and advances LeaderFence epoch.
NodeRegisterPrimary(p) ==
    /\ role[p] = "primary"
    /\ epoch[p] > nodeEpoch
    /\ nodeEpoch' = epoch[p]
    /\ UNCHANGED <<
        role, epoch, clusterEpoch, leaseActive, leaderHist,
        logSeq, committedSeq, crashesUsed, staleOrderAccepted,
        clientWatermark, readCausalViolation,
        redirActive, redirHops, redirVisited, redirLooped,
        wroteEpochOne, wroteAfterFailover, sawCausalReplicaReadAfterFailover
       >>

\* Fenced former leader sends a delayed order; compute node LeaderFence rejects e < nodeEpoch.
StaleLeaderOrder(n) ==
    /\ role[n] = "fenced"
    /\ epoch[n] < nodeEpoch
    /\ UNCHANGED vars

\* Client reads from standby ReadReplica checking causal min_seq barrier.
ClientReadReplica(s) ==
    /\ ~redirActive
    /\ role[s] = "standby"
    /\ (logSeq[s] >= clientWatermark \/ "StaleRead" \in Mutations)
    /\ LET val == logSeq[s]
       IN  /\ readCausalViolation' = (readCausalViolation \/ val < clientWatermark)
           /\ clientWatermark' = (IF val > clientWatermark THEN val ELSE clientWatermark)
           /\ sawCausalReplicaReadAfterFailover' = (
                sawCausalReplicaReadAfterFailover
                \/ (clusterEpoch > 1 /\ wroteAfterFailover /\ val >= clientWatermark)
              )
    /\ UNCHANGED <<
        role, epoch, clusterEpoch, leaseActive, leaderHist,
        logSeq, committedSeq, crashesUsed, nodeEpoch, staleOrderAccepted,
        redirActive, redirHops, redirVisited, redirLooped,
        wroteEpochOne, wroteAfterFailover
       >>

\* Client hits a standby on a write-routed request and initializes RedirectTracker.
ClientStartRedirect(n) ==
    /\ ~redirActive
    /\ role[n] = "standby"
    /\ redirActive' = TRUE
    /\ redirHops' = 0
    /\ redirVisited' = {n}
    /\ UNCHANGED <<
        role, epoch, clusterEpoch, leaseActive, leaderHist,
        logSeq, committedSeq, crashesUsed, nodeEpoch, staleOrderAccepted,
        clientWatermark, readCausalViolation, redirLooped,
        wroteEpochOne, wroteAfterFailover, sawCausalReplicaReadAfterFailover
       >>

\* Client follows a redirect hint to primary (terminating) or another standby.
ClientFollowRedirect(target) ==
    /\ redirActive
    /\ role[target] \in {"primary", "standby"}
    /\ IF role[target] = "primary" THEN
           /\ redirActive' = FALSE
           /\ redirHops' = 0
           /\ redirVisited' = {}
           /\ UNCHANGED redirLooped
       ELSE
           /\ (("RedirectLoop" \in Mutations /\ redirHops <= MaxHops)
               \/ (target \notin redirVisited /\ redirHops < MaxHops))
           /\ redirHops' = redirHops + 1
           /\ redirLooped' = (redirLooped \/ target \in redirVisited)
           /\ redirVisited' = redirVisited \cup {target}
           /\ UNCHANGED redirActive
    /\ UNCHANGED <<
        role, epoch, clusterEpoch, leaseActive, leaderHist,
        logSeq, committedSeq, crashesUsed, nodeEpoch, staleOrderAccepted,
        clientWatermark, readCausalViolation,
        wroteEpochOne, wroteAfterFailover, sawCausalReplicaReadAfterFailover
       >>

\* Client stops retrying once redirect budget or unvisited candidates are exhausted.
ClientAbortRedirect ==
    /\ redirActive
    /\ redirActive' = FALSE
    /\ redirHops' = 0
    /\ redirVisited' = {}
    /\ UNCHANGED <<
        role, epoch, clusterEpoch, leaseActive, leaderHist,
        logSeq, committedSeq, crashesUsed, nodeEpoch, staleOrderAccepted,
        clientWatermark, readCausalViolation, redirLooped,
        wroteEpochOne, wroteAfterFailover, sawCausalReplicaReadAfterFailover
       >>

Done ==
    /\ clusterEpoch = MaxEpoch
    /\ wroteEpochOne
    /\ wroteAfterFailover
    /\ sawCausalReplicaReadAfterFailover

Next ==
    \/ \E p \in Nodes : PrimaryWrite(p)
    \/ \E p, s \in Nodes : Replicate(p, s)
    \/ \E p \in Nodes : CommitAndAckWrite(p)
    \/ \E p \in Nodes : PrimaryCrash(p)
    \/ \E s \in Nodes : PromoteStandby(s)
    \/ \E s \in Nodes : PromoteSplitBrain(s)
    \/ \E p \in Nodes : NodeRegisterPrimary(p)
    \/ \E n \in Nodes : StaleLeaderOrder(n)
    \/ \E s \in Nodes : ClientReadReplica(s)
    \/ \E n \in Nodes : ClientStartRedirect(n)
    \/ \E t \in Nodes : ClientFollowRedirect(t)
    \/ ClientAbortRedirect
    \/ (Done /\ UNCHANGED vars)

Spec == Init /\ [][Next]_vars

SingleActiveLeaderPerEpoch ==
    /\ \A e \in Epochs, n1, n2 \in Nodes :
           (<<e, n1>> \in leaderHist /\ <<e, n2>> \in leaderHist) => n1 = n2
    /\ \A n1, n2 \in Nodes :
           (role[n1] = "primary" /\ role[n2] = "primary" /\ epoch[n1] = epoch[n2]) => n1 = n2

CommittedWritesPreservedAcrossFailover ==
    \A n \in Nodes : role[n] = "primary" => logSeq[n] >= committedSeq

CausalReadMonotonicity ==
    ~readCausalViolation

BoundedRedirectTermination ==
    /\ redirHops <= MaxHops
    /\ ~redirLooped

StaleLeaderNodeOrderRejected ==
    ~staleOrderAccepted

ReachWitnessNotFound ==
    ~(wroteEpochOne
      /\ clusterEpoch = MaxEpoch
      /\ wroteAfterFailover
      /\ sawCausalReplicaReadAfterFailover)
=========================================================================
