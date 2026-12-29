--------------------------- MODULE Pressure ---------------------------
(* One job with two endpoints on the same path. Reservations survive the
   first release and are rebuilt from active allocations. A replacement
   connection cannot inherit or refresh the previous node meter. *)
EXTENDS Naturals,FiniteSets
CONSTANT Mutations
VARIABLES live, reserved, phase, link, seen, clock, fresh, restarted
vars == <<live,reserved,phase,link,seen,clock,fresh,restarted>>
Init == /\ live = {} /\ reserved = 0 /\ phase = "before" /\ link = 1
        /\ seen = 0 /\ clock = 0 /\ fresh = FALSE /\ restarted = FALSE
Grant == /\ phase = "before" /\ phase' = "running" /\ live' = {1,2}
         /\ reserved' = IF "Double" \in Mutations THEN 2 ELSE 1
         /\ UNCHANGED <<link,seen,clock,fresh,restarted>>
Free == /\ phase = "running" /\ \E i \in live : live' = live \ {i}
        /\ phase' = IF live' = {} THEN "after" ELSE phase
        /\ reserved' = IF live' = {} \/ "Early" \in Mutations THEN 0 ELSE 1
        /\ UNCHANGED <<link,seen,clock,fresh,restarted>>
Sample == /\ \E epoch \in 1..link :
               /\ epoch = link \/ "Stale" \in Mutations
               /\ seen' = epoch
          /\ clock' = 0 /\ fresh' = TRUE
          /\ UNCHANGED <<live,reserved,phase,link,restarted>>
Age == /\ clock < 2 /\ clock' = clock + 1
       /\ fresh' = (fresh /\ (clock' < 2 \/ "NeverExpire" \in Mutations))
       /\ UNCHANGED <<live,reserved,phase,link,seen,restarted>>
Recover == /\ ~restarted /\ restarted' = TRUE /\ link' = 2
           /\ fresh' = FALSE /\ seen' = 0 /\ clock' = 0
           /\ reserved' = IF live = {} \/ "Forget" \in Mutations THEN 0 ELSE 1
           /\ UNCHANGED <<live,phase>>
Next == Grant \/ Free \/ Sample \/ Age \/ Recover
Spec == Init /\ [][Next]_vars /\ WF_vars(Grant) /\ WF_vars(Free)
Ledger == reserved = (IF live = {} THEN 0 ELSE 1)
Current == fresh => (clock < 2 /\ seen = link)
NoSuccess == ~(restarted /\ phase = "after" /\ seen = 2 /\ fresh)
Progress == <>(phase = "after")
=============================================================================
