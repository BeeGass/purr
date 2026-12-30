-------------------------- MODULE HaFailover --------------------------
(*
Models ADR 0001 controller HA: active/standby replicated WAL with majority
quorum over 3 controllers, monotonic epoch fencing, and a node daemon that
rejects control orders from any stale epoch.
*)
EXTENDS Naturals, FiniteSets

CONSTANTS Mutations
Nodes == {"c1", "c2", "c3"}
Epochs == {1, 2}
Indices == {1}

Quorum == {S \in SUBSET Nodes : Cardinality(S) >= 2}

VARIABLES
    role,        \* [Nodes -> {"follower", "candidate", "primary"}]
    epoch,       \* [Nodes -> 0..3]
    votes,       \* [Nodes -> SUBSET Nodes]
    log,         \* [Nodes -> SUBSET (Epochs \X Indices)]
    nodeEpoch,   \* Highest epoch durably accepted by the compute node
    released,    \* Subset of (Epochs \X Indices) whose effects were released
    staleOrder,  \* TRUE if compute node ever accepted an order with e < nodeEpoch
    leaderHist   \* Subset of (Epochs \X Nodes) recording every elected primary

vars == <<role, epoch, votes, log, nodeEpoch, released, staleOrder, leaderHist>>

Init ==
    /\ role = [n \in Nodes |-> "follower"]
    /\ epoch = [n \in Nodes |-> 0]
    /\ votes = [n \in Nodes |-> {}]
    /\ log = [n \in Nodes |-> {}]
    /\ nodeEpoch = 0
    /\ released = {}
    /\ staleOrder = FALSE
    /\ leaderHist = {}

\* Follower advances to a strictly higher epoch and starts an election.
StartElection(n, e) ==
    /\ e \in Epochs
    /\ e > epoch[n]
    /\ role' = [role EXCEPT ![n] = "candidate"]
    /\ epoch' = [epoch EXCEPT ![n] = e]
    /\ votes' = [votes EXCEPT ![n] = {n}]
    /\ UNCHANGED <<log, nodeEpoch, released, staleOrder, leaderHist>>

\* Peer grants its vote for candidate c in epoch e (monotonic, at most once per epoch).
GrantVote(voter, cand) ==
    /\ role[cand] = "candidate"
    /\ voter # cand
    /\ epoch[cand] > epoch[voter]
    /\ epoch' = [epoch EXCEPT ![voter] = epoch[cand]]
    /\ role' = [role EXCEPT ![voter] = "follower"]
    /\ votes' = [votes EXCEPT ![cand] = @ \cup {voter}]
    /\ UNCHANGED <<log, nodeEpoch, released, staleOrder, leaderHist>>

\* Candidate promotes to primary on majority quorum (or single vote under NoVoteQuorum).
BecomePrimary(cand) ==
    /\ role[cand] = "candidate"
    /\ (votes[cand] \in Quorum \/ "NoVoteQuorum" \in Mutations)
    \* Every committed entry is present in a majority; the intersection keeps all released entries.
    /\ (\A r \in released :
            "NoQuorum" \in Mutations
            \/ \E v \in votes[cand] : r \in log[v])
    /\ role' = [role EXCEPT ![cand] = "primary"]
    /\ leaderHist' = leaderHist \cup {<<epoch[cand], cand>>}
    /\ UNCHANGED <<epoch, votes, log, nodeEpoch, released, staleOrder>>

\* Primary appends a WAL entry locally.
AppendLocal(p, idx) ==
    /\ role[p] = "primary"
    /\ idx \in Indices
    /\ <<epoch[p], idx>> \notin log[p]
    /\ log' = [log EXCEPT ![p] = @ \cup {<<epoch[p], idx>>}]
    /\ UNCHANGED <<role, epoch, votes, nodeEpoch, released, staleOrder, leaderHist>>

\* Follower replicates a WAL entry from a primary of >= epoch.
Replicate(p, f, idx) ==
    /\ role[p] = "primary"
    /\ f # p
    /\ epoch[p] >= epoch[f]
    /\ idx \in Indices
    /\ <<epoch[p], idx>> \in log[p]
    /\ <<epoch[p], idx>> \notin log[f]
    /\ log' = [log EXCEPT ![f] = @ \cup {<<epoch[p], idx>>}]
    /\ epoch' = [epoch EXCEPT ![f] = epoch[p]]
    /\ role' = [role EXCEPT ![f] = "follower"]
    /\ UNCHANGED <<votes, nodeEpoch, released, staleOrder, leaderHist>>

\* Primary releases effects once entry is durable on a majority quorum (or just self under NoQuorum).
Release(p, idx) ==
    /\ role[p] = "primary"
    /\ idx \in Indices
    /\ LET entry == <<epoch[p], idx>>
           acks == {n \in Nodes : entry \in log[n]}
       IN  /\ entry \in log[p]
           /\ (acks \in Quorum \/ "NoQuorum" \in Mutations)
           /\ released' = released \cup {entry}
    /\ UNCHANGED <<role, epoch, votes, log, nodeEpoch, staleOrder, leaderHist>>

\* Node registers with a primary and advances nodeEpoch monotonically.
NodeRegister(p) ==
    /\ role[p] = "primary"
    /\ epoch[p] >= nodeEpoch
    /\ nodeEpoch' = epoch[p]
    /\ UNCHANGED <<role, epoch, votes, log, released, staleOrder, leaderHist>>

\* Node receives a control order from a primary (possibly stale after partition/failover).
NodeOrder(p) ==
    /\ role[p] = "primary"
    /\ IF epoch[p] >= nodeEpoch THEN
           /\ nodeEpoch' = epoch[p]
           /\ staleOrder' = staleOrder
       ELSE IF "NoFence" \in Mutations THEN
           /\ staleOrder' = TRUE
           /\ nodeEpoch' = nodeEpoch
       ELSE
           /\ UNCHANGED <<nodeEpoch, staleOrder>>
    /\ UNCHANGED <<role, epoch, votes, log, released, leaderHist>>

Next ==
    \/ \E n \in Nodes, e \in Epochs : StartElection(n, e)
    \/ \E v, c \in Nodes : GrantVote(v, c)
    \/ \E c \in Nodes : BecomePrimary(c)
    \/ \E p \in Nodes, i \in Indices : AppendLocal(p, i)
    \/ \E p, f \in Nodes, i \in Indices : Replicate(p, f, i)
    \/ \E p \in Nodes, i \in Indices : Release(p, i)
    \/ \E p \in Nodes : NodeRegister(p)
    \/ \E p \in Nodes : NodeOrder(p)

Spec == Init /\ [][Next]_vars

SingleLeaderPerEpoch ==
    \A e \in Epochs, n1, n2 \in Nodes :
        (<<e, n1>> \in leaderHist /\ <<e, n2>> \in leaderHist) => n1 = n2

NodeRejectsStaleEpoch == ~staleOrder

ReleasedSurvivesPrimary ==
    \A r \in released :
        \E n \in Nodes : r \in log[n]

CommittedMajority ==
    \A r \in released : Cardinality({n \in Nodes : r \in log[n]}) >= 2
====================================================================
