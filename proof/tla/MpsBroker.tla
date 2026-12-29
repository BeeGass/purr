------------------------- MODULE MpsBroker -------------------------
(*
Two authenticated requests contend for one static SM slot. The broker
confirms the route and memory controller separately before replying.
Loss of the socket requires a fence even when the client was suspended.
If removing the namespace fails, the interlock survives shutdown.
*)
EXTENDS Naturals, FiniteSets
CONSTANT Mutations
Jobs == {1,2}
VARIABLES stage, held, routes, capped, active, opened, fault, locked
vars == <<stage,held,routes,capped,active,opened,fault,locked>>
Init == /\ stage = [j \in Jobs |-> "new"]
        /\ held = {} /\ routes = {} /\ capped = {} /\ active = {} /\ opened = {}
        /\ fault = FALSE /\ locked = TRUE

Move(j,s) == stage' = [stage EXCEPT ![j] = s]
Claim(j) == /\ stage[j] = "new" /\ ~fault
            /\ (held = {} \/ "Double" \in Mutations)
            /\ Move(j,"setup") /\ held' = held \cup {j}
            /\ UNCHANGED <<routes,capped,active,opened,fault,locked>>
Route(j) == /\ stage[j] = "setup" /\ j \notin routes
            /\ routes' = routes \cup {j}
            /\ UNCHANGED <<stage,held,capped,active,opened,fault,locked>>
Memory(j) == /\ stage[j] = "setup" /\ j \notin capped
             /\ capped' = capped \cup {j}
             /\ UNCHANGED <<stage,held,routes,active,opened,fault,locked>>
Reply(j) == /\ stage[j] = "setup" /\ ~fault
            /\ (j \in routes \/ "Route" \in Mutations)
            /\ (j \in capped \/ "Memory" \in Mutations)
            /\ Move(j,"live") /\ active'=active \cup {j} /\ opened'=opened \cup {j}
            /\ UNCHANGED <<held,routes,capped,fault,locked>>
Lose(j) == /\ stage[j] \in {"live","setup"} /\ Move(j,"closing")
           /\ held' = IF "Release" \in Mutations THEN held \ {j} ELSE held
           /\ UNCHANGED <<routes,capped,active,opened,fault,locked>>
Fence(j) == /\ stage[j] = "closing" /\ Move(j,"empty")
            /\ active' = IF "Fence" \in Mutations THEN active ELSE active \ {j}
            /\ UNCHANGED <<held,routes,capped,opened,fault,locked>>
Remove(j) == /\ stage[j] = "empty" /\ Move(j,"done")
             /\ routes' = routes \ {j} /\ capped' = capped \ {j} /\ held' = held \ {j}
             /\ UNCHANGED <<active,opened,fault,locked>>
Quarantine(j) == /\ stage[j] = "empty" /\ j \in routes /\ Move(j,"blocked") /\ fault'=TRUE
                 /\ locked' = ("Forget" \notin Mutations)
                 /\ UNCHANGED <<held,routes,capped,active,opened>>
Refuse(j) == /\ stage[j] = "new" /\ fault /\ Move(j,"done")
             /\ UNCHANGED <<held,routes,capped,active,opened,fault,locked>>
Done == \A j \in Jobs: stage[j] \in {"done","blocked"}
Step == \E j \in Jobs: Claim(j) \/ Route(j) \/ Memory(j) \/ Reply(j) \/ Lose(j) \/
                       Fence(j) \/ Remove(j) \/ Quarantine(j) \/ Refuse(j)
Next == Step \/ (Done /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Step)

OneSlot == Cardinality(held) <= 1
Verified == active \subseteq routes \cap capped
Charged == (routes \cup active) \subseteq held
Empty == \A j \in active: stage[j] \in {"live","closing"}
Interlock == fault => (locked /\ held # {})
EventuallyClosed == <>Done
NoReuse == ~(Done /\ opened = Jobs /\ held = {})
====================================================================
