----------------------------- MODULE DebugRuntime -----------------------------
(*
A trusted supervisor and one exact session. Lookup has pinned an attempt
and runtime. The task can exec or exit, a session can lose its supervisor,
and an orphan can outlive its command. RuntimeAvailable models successful
descriptor and namespace ownership checks. Resource is the identity of
the effective cgroup, directory, namespaces and device/CPU bindings.
A change after launch is detected on a later check, not atomically.
*)
EXTENDS Naturals
CONSTANTS Mutations
VARIABLES owner, runtimeAvailable, live, linked, changed, phase, hostRoot,
          joined, launched, badStart, shared, orphan, adopted, sibling

policy == <<owner, runtimeAvailable>>
rank == <<live, linked, changed>>
child == <<phase, hostRoot, joined, launched, badStart, shared>>
family == <<orphan, adopted, sibling>>
vars == <<policy, rank, child, family>>

Init == /\ owner \in BOOLEAN /\ runtimeAvailable \in BOOLEAN
        /\ live = TRUE /\ linked = TRUE /\ changed = FALSE
        /\ phase = "pin" /\ hostRoot = TRUE /\ joined = FALSE /\ launched = FALSE
        /\ badStart = FALSE /\ shared = FALSE /\ orphan = FALSE
        /\ adopted = FALSE /\ sibling = TRUE

Drift == /\ ~changed /\ live /\ changed' = TRUE
         /\ UNCHANGED <<policy, live, linked, child, family>>
TargetExit == /\ live /\ live' = FALSE
              /\ UNCHANGED <<policy, linked, changed, child, family>>
Disconnect == /\ linked /\ linked' = FALSE
              /\ UNCHANGED <<policy, live, changed, child, family>>
CanStart == /\ (owner \/ "Owner" \in Mutations)
            /\ (runtimeAvailable \/ "Foreign" \in Mutations)
            /\ (live \/ "Pid" \in Mutations)
            /\ linked /\ (~changed \/ "Pin" \in Mutations)
Drop == /\ phase = "pin"
        /\ phase' = IF CanStart THEN "enter" ELSE "done"
        /\ hostRoot' = ("Uid" \in Mutations)
        /\ UNCHANGED <<policy, rank, joined, launched, badStart, shared, family>>
Enter == /\ phase = "enter"
         /\ phase' = IF CanStart THEN "exec" ELSE "done"
         /\ joined' = CanStart
         /\ shared' = (CanStart /\ "Fallback" \notin Mutations)
         /\ UNCHANGED <<policy, rank, hostRoot, launched, badStart, family>>
Start == /\ phase = "exec"
         /\ phase' = IF CanStart THEN "running" ELSE "done"
         /\ launched' = CanStart
         /\ badStart' = (CanStart /\ (~live \/ changed \/ ~linked))
         /\ UNCHANGED <<policy, rank, hostRoot, joined, shared, family>>
Detach == /\ phase = "running" /\ ~orphan /\ orphan' = TRUE
          /\ UNCHANGED <<policy, rank, child, adopted, sibling>>
Stop == /\ phase = "running"
        /\ ((live /\ linked /\ ~changed) \/ "Linger" \notin Mutations)
        /\ phase' = "reap"
        /\ adopted' = (orphan /\ "Lost" \notin Mutations)
        /\ sibling' = ("KillGroup" \notin Mutations)
        /\ UNCHANGED <<policy, rank, hostRoot, joined, launched, badStart, shared, orphan>>
Sweep == /\ phase = "reap" /\ adopted /\ adopted' = FALSE /\ orphan' = FALSE
         /\ UNCHANGED <<policy, rank, child, sibling>>
Finish == /\ phase = "reap" /\ (~adopted \/ "Early" \in Mutations)
          /\ phase' = "done"
          /\ UNCHANGED <<policy, rank, hostRoot, joined, launched, badStart, shared, family>>

Next == Drift \/ TargetExit \/ Disconnect \/ Drop \/ Enter \/ Start \/ Detach
        \/ Stop \/ Sweep \/ Finish \/ (phase \in {"running", "done"} /\ UNCHANGED vars)
Revoked == ~live \/ ~linked \/ changed
Fence == Revoked /\ Stop
Spec == Init /\ [][Next]_vars /\ WF_vars(Drop) /\ WF_vars(Enter) /\ WF_vars(Start)
        /\ WF_vars(Fence) /\ WF_vars(Sweep) /\ WF_vars(Finish)
Authorized == joined => owner
Trusted == joined => runtimeAvailable
Dropped == joined => ~hostRoot
Exact == launched => shared
Fresh == ~badStart
Isolated == sibling
Collected == phase = "done" => ~orphan
Reclaimed == Revoked ~> (phase = "done")
NeverJoined == ~launched
NeverAdopted == ~adopted
===============================================================================
