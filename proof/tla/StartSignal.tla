------------------------- MODULE StartSignal -------------------------
(*
One pending signal, one unreaped task leader, one independently advancing
child. Processes can enter the cgroup via clone or on their first turn.
The session is established still later. A successful group send and an
observed member both preclude an extra send to the leader. Count targeted
deliveries, not a program's handling of a signal. Assume permitted kernel
calls, a stable task handle, and eventual servicing of the accepted order.
*)
EXTENDS Naturals
CONSTANT Mutations
VARIABLES mode, child, order, listed, deliveries, foreign
vars == <<mode,child,order,listed,deliveries,foreign>>
Init ==
    /\ mode \in {"session","cgroup"}
    /\ child = 0 /\ order = "owed" /\ listed = FALSE
    /\ deliveries = 0 /\ foreign = FALSE
Spawn ==
    /\ child = 0 /\ child' \in {1,2}
    /\ UNCHANGED <<mode,order,listed,deliveries,foreign>>
Advance ==
    /\ child \in {1,2,3} /\ child' = child+1
    /\ UNCHANGED <<mode,order,listed,deliveries,foreign>>
Present == IF mode = "session" THEN child >= 3 ELSE child >= 2
Inspect ==
    /\ order = "owed" /\ child > 0
    /\ order' = "observed" /\ listed' = Present
    /\ deliveries' = IF Present THEN 1 ELSE 0
    /\ UNCHANGED <<mode,child,foreign>>
Deliver ==
    LET fallback == /\ ~listed \/ "Duplicate" \in Mutations
                    /\ ~("NoGroup" \in Mutations /\ mode = "session")
                    /\ ~("NoCgroup" \in Mutations /\ mode = "cgroup")
                    /\ ~("Recheck" \in Mutations /\ Present)
    IN /\ order = "observed" /\ order' = "done"
       /\ deliveries' = IF fallback THEN deliveries+1 ELSE deliveries
       /\ foreign' = ("Parent" \in Mutations /\ fallback /\ mode = "session" /\ child < 3)
       /\ UNCHANGED <<mode,child,listed>>
Next == Spawn \/ Advance \/ Inspect \/ Deliver \/ (order = "done" /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Spawn) /\ WF_vars(Inspect) /\ WF_vars(Deliver)
Received == order = "done" => deliveries >= 1
Once == deliveries <= 1
Local == ~foreign
NoWindow == ~(order = "done" /\ ~listed /\ Present /\ deliveries = 1)
Progress == <>(order = "done")
======================================================================
