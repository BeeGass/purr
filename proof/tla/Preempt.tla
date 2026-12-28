----------------------------- MODULE Preempt -----------------------------
(*
One higher-priority request on a full five-unit node. Job 0 is protected.
Jobs 1 and 2 use one unit apiece. Job 3 uses two and starts exempt. Once
a reservation expires either the two small jobs or the single large job
can make room. Decisions and final reports are durable. The controller
can restart once, losing volatile orders. A pending requester can cancel.
*)
EXTENDS Naturals, FiniteSets
CONSTANT Mutations
VARIABLES phase, chosen, eligible, sent, returned, expired, open, crash
vars == <<phase, chosen, eligible, sent, returned, expired, open, crash>>
Jobs == {0,1,2,3}
Allowed == IF expired THEN {1,2,3} ELSE {1,2}
Units(s) == Cardinality(s) + (IF 3 \in s THEN 1 ELSE 0)
Fits(s) == Units(s) >= 2
Best(s, pool) == \A other \in SUBSET pool : Fits(other) => Cardinality(s) <= Cardinality(other)

Init == /\ phase = "wait" /\ chosen = {} /\ eligible = {}
        /\ sent = {} /\ returned = {} /\ expired = FALSE /\ open = FALSE /\ crash = FALSE
Unlock == /\ ~open /\ open' = TRUE
          /\ UNCHANGED <<phase, chosen, eligible, sent, returned, expired, crash>>
Age == /\ ~expired /\ expired' = TRUE
       /\ UNCHANGED <<phase, chosen, eligible, sent, returned, open, crash>>
Decide ==
  /\ phase = "wait" /\ open
  /\ \E victims \in SUBSET Jobs :
       /\ victims # {}
       /\ (victims \subseteq Allowed \/ "Protected" \in Mutations)
       /\ (Fits(victims) \/ "Partial" \in Mutations)
       /\ (Best(victims, Allowed) \/ "Waste" \in Mutations)
       /\ chosen' = victims
  /\ eligible' = Allowed /\ phase' = "leave"
  /\ UNCHANGED <<sent, returned, expired, open, crash>>
Signal == /\ phase \in {"leave","cancel"} /\ sent \cup returned # chosen
          /\ sent' = chosen \ returned
          /\ UNCHANGED <<phase, chosen, eligible, returned, expired, open, crash>>
Report == /\ sent # {}
          /\ \E j \in sent :
               /\ sent' = sent \ {j} /\ returned' = returned \cup {j}
          /\ UNCHANGED <<phase, chosen, eligible, expired, open, crash>>
Restart == /\ phase = "leave" /\ ~crash /\ crash' = TRUE /\ sent' = {}
           /\ UNCHANGED <<phase, chosen, eligible, returned, expired, open>>
Cancel == /\ phase \in {"wait","leave"} /\ phase' = "cancel"
          /\ UNCHANGED <<chosen, eligible, sent, returned, expired, open, crash>>
Start == /\ phase = "leave" /\ (Fits(returned) \/ "Early" \in Mutations)
         /\ phase' = "started"
         /\ UNCHANGED <<chosen, eligible, sent, returned, expired, open, crash>>
Done == phase \in {"started","cancel"} /\ returned = chosen
Next == Unlock \/ Age \/ Decide \/ Signal \/ Report \/ Restart \/ Cancel \/ Start
        \/ (Done /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Unlock) /\ WF_vars(Decide)
        /\ WF_vars(Signal) /\ WF_vars(Report) /\ WF_vars(Start)
Permission == chosen \subseteq eligible
Feasible == chosen = {} \/ Fits(chosen)
Minimum == Best(chosen, eligible)
Exclusive == phase = "started" => Fits(returned)
Disjoint == sent \cap returned = {} /\ sent \cup returned \subseteq chosen
Progress == <>Done
NoRecovery == ~(phase = "started" /\ crash /\ returned = {1,2})
=============================================================================
