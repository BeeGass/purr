---------------------------- MODULE Balance ----------------------------
(*
Two elastic workers. Each new generation needs its own progress samples,
leader confirmation and join acknowledgments. A resize can race a delayed
apply. The installed permutation and the new membership share one log event.
The arithmetic for the split is checked separately in PurrProofs.Balance.
*)
EXTENDS Naturals, FiniteSets
CONSTANT Mutations
Ranks == {1,2}
VARIABLES epoch, active, joined, fresh, saved, plan, installed, restarted,
          bad, completed
vars == <<epoch, active, joined, fresh, saved, plan, installed, restarted,
          bad, completed>>
Init == /\ epoch = 1 /\ active = Ranks /\ joined = {} /\ fresh = {}
        /\ saved = 0 /\ plan = 0 /\ installed = FALSE /\ restarted = FALSE
        /\ bad = {} /\ completed = FALSE
Ready == active # {} /\ joined = active
Join == /\ \E i \in active \ joined : joined' = joined \cup {i}
        /\ UNCHANGED <<epoch,active,fresh,saved,plan,installed,restarted,bad,completed>>
Sample == /\ Ready /\ \E i \in active : fresh' = fresh \cup {i}
          /\ UNCHANGED <<epoch,active,joined,saved,plan,installed,restarted,bad,completed>>
Expire == /\ \E i \in fresh : fresh' = fresh \ {i}
          /\ UNCHANGED <<epoch,active,joined,saved,plan,installed,restarted,bad,completed>>
Save == /\ Ready /\ saved' = epoch
        /\ UNCHANGED <<epoch,active,joined,fresh,plan,installed,restarted,bad,completed>>
Apply == /\ ~installed /\ Ready
         /\ joined' = IF "Early" \in Mutations THEN active ELSE {}
         /\ \E expected \in 1..epoch :
               /\ expected = epoch \/ "Old" \in Mutations
               /\ saved = epoch \/ "NoSave" \in Mutations
               /\ fresh = active \/ "Expired" \in Mutations
               /\ bad' = (IF joined' # {} THEN {"early"} ELSE {})
                  \cup (IF expected # epoch THEN {"stale"} ELSE {})
                  \cup (IF saved # epoch THEN {"unconfirmed"} ELSE {})
                  \cup (IF fresh # active THEN {"expired"} ELSE {})
         /\ epoch' = epoch + 1 /\ plan' = epoch' /\ installed' = TRUE
         /\ fresh' = {}
         /\ UNCHANGED <<active,saved,restarted,completed>>
Change == /\ active # {}
          /\ active' \in {active \ {2}, {}} /\ active' # active
          /\ epoch' = epoch + 1 /\ joined' = {} /\ fresh' = {}
          /\ plan' = IF "Keep" \in Mutations THEN plan ELSE 0
          /\ UNCHANGED <<saved,installed,restarted,bad,completed>>
Recover == /\ ~restarted /\ restarted' = TRUE
           /\ plan' = plan
           /\ UNCHANGED <<epoch,active,joined,fresh,saved,installed,bad,completed>>
Run == /\ plan = epoch /\ Ready /\ restarted /\ completed' = TRUE
       /\ UNCHANGED <<epoch,active,joined,fresh,saved,plan,installed,restarted,bad>>
Idle == /\ active = {} /\ UNCHANGED vars
Next == Join \/ Save \/ Sample \/ Expire \/ Apply \/ Change \/ Recover \/ Run \/ Idle
Spec == Init /\ [][Next]_vars /\ WF_vars(Join)
Fresh == "expired" \notin bad
Fenced == "stale" \notin bad
Confirmed == "unconfirmed" \notin bad
Current == plan = 0 \/ plan = epoch
Barrier == [][(epoch' # epoch => joined' = {})]_vars
NoEarly == "early" \notin bad
Progress == <>[](Ready \/ active = {})
NoSuccess == ~(completed /\ active = Ranks)
=============================================================================
