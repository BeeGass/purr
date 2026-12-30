------------------------- MODULE DynamicNodes -------------------------
(*
Models dynamic node lifecycle: join, drain, idle removal, job launch, and job
completion across two nodes and two jobs. Guarantees no double allocation,
no removal while busy, and no launch onto an absent or draining node.
*)
EXTENDS Naturals

CONSTANTS Mutations
Nodes == {"n1", "n2"}
Jobs == {"j1", "j2"}

VARIABLES
    state,     \* [Nodes -> {"absent", "up", "drain"}]
    owner,     \* [Nodes -> Jobs \cup {"none"}]
    jobNode,   \* [Jobs -> Nodes \cup {"none"}]
    badLaunch, \* TRUE if a job launched onto an absent/draining node
    badRemove  \* TRUE if a node was removed while still holding a job

vars == <<state, owner, jobNode, badLaunch, badRemove>>

Init ==
    /\ state = [n \in Nodes |-> "absent"]
    /\ owner = [n \in Nodes |-> "none"]
    /\ jobNode = [j \in Jobs |-> "none"]
    /\ badLaunch = FALSE
    /\ badRemove = FALSE

Join(n) ==
    /\ state[n] = "absent"
    /\ state' = [state EXCEPT ![n] = "up"]
    /\ UNCHANGED <<owner, jobNode, badLaunch, badRemove>>

Drain(n) ==
    /\ state[n] = "up"
    /\ state' = [state EXCEPT ![n] = "drain"]
    /\ UNCHANGED <<owner, jobNode, badLaunch, badRemove>>

Resume(n) ==
    /\ state[n] = "drain"
    /\ state' = [state EXCEPT ![n] = "up"]
    /\ UNCHANGED <<owner, jobNode, badLaunch, badRemove>>

Remove(n) ==
    /\ state[n] \in {"up", "drain"}
    /\ IF owner[n] = "none" THEN
           /\ state' = [state EXCEPT ![n] = "absent"]
           /\ UNCHANGED <<owner, jobNode, badLaunch, badRemove>>
       ELSE IF "RemoveBusy" \in Mutations THEN
           /\ state' = [state EXCEPT ![n] = "absent"]
           /\ badRemove' = TRUE
           /\ UNCHANGED <<owner, jobNode, badLaunch>>
       ELSE
           FALSE

Launch(j, n) ==
    /\ jobNode[j] = "none"
    /\ (owner[n] = "none" \/ "DoubleAlloc" \in Mutations)
    /\ IF state[n] = "up" THEN
           /\ owner' = [owner EXCEPT ![n] = j]
           /\ jobNode' = [jobNode EXCEPT ![j] = n]
           /\ UNCHANGED <<state, badLaunch, badRemove>>
       ELSE IF "LaunchRemoved" \in Mutations THEN
           /\ owner' = [owner EXCEPT ![n] = j]
           /\ jobNode' = [jobNode EXCEPT ![j] = n]
           /\ badLaunch' = TRUE
           /\ UNCHANGED <<state, badRemove>>
       ELSE
           FALSE

Finish(j) ==
    /\ jobNode[j] # "none"
    /\ LET n == jobNode[j]
       IN  /\ jobNode' = [jobNode EXCEPT ![j] = "none"]
           /\ owner' = [owner EXCEPT ![n] = IF @ = j THEN "none" ELSE @]
           /\ UNCHANGED <<state, badLaunch, badRemove>>

Next ==
    \/ \E n \in Nodes : Join(n) \/ Drain(n) \/ Resume(n) \/ Remove(n)
    \/ \E j \in Jobs, n \in Nodes : Launch(j, n)
    \/ \E j \in Jobs : Finish(j)

Spec == Init /\ [][Next]_vars

NoDoubleAllocation ==
    \A j1, j2 \in Jobs :
        (j1 # j2 /\ jobNode[j1] # "none") => jobNode[j1] # jobNode[j2]

NoRemoveWhileAllocated == ~badRemove
NoLaunchOnUnavailable == ~badLaunch
====================================================================
