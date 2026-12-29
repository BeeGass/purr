------------------------ MODULE Candidates ------------------------
(*
Two sequential decisions on three registered nodes. Only node one is
approved by both modules. Reconfiguration can add a fourth node or change
the approved node's static profile. Live availability and hard user
requirements may leave no choice. An empty set means wait or refusal.
*)
EXTENDS Naturals
CONSTANT Mutations
VARIABLES stage, pool, live, hard, stale, reboot, reload, placed
vars == <<stage, pool, live, hard, stale, reboot, reload, placed>>
Initial == {0,1,2}
First == {1,2}
Second == {0,1}
Registered == IF reload THEN Initial \cup {3} ELSE Initial
Matching == IF stale THEN Registered \ {1} ELSE Registered
Required == IF hard THEN {0,2,3} ELSE Registered
Waiting == 4

Init == /\ stage = 0 /\ pool = Initial /\ live \in SUBSET (Initial \cup {3})
        /\ hard \in BOOLEAN /\ stale = FALSE /\ reboot = FALSE /\ reload = FALSE
        /\ placed = Waiting
Filter == /\ stage < 2 /\ stage' = stage+1
          /\ pool' = IF stage = 0 THEN pool \cap First
                     ELSE IF "Union" \in Mutations THEN pool \cup Second
                     ELSE pool \cap Second
          /\ UNCHANGED <<live,hard,stale,reboot,reload,placed>>
Restart == /\ stage = 2 /\ ~reboot /\ reboot' = TRUE
           /\ pool' = IF "Forget" \in Mutations THEN Registered ELSE pool
           /\ UNCHANGED <<stage,live,hard,stale,reload,placed>>
Reload == /\ stage = 2 /\ ~reload /\ reload' = TRUE /\ stale' \in BOOLEAN
          /\ pool' = IF "New" \in Mutations THEN pool \cup {3} ELSE pool
          /\ UNCHANGED <<stage,live,hard,reboot,placed>>
Choices == pool \cap (IF "Profile" \in Mutations THEN Registered ELSE Matching)
                \cap (IF "Hard" \in Mutations THEN Registered ELSE Required)
                \cap (IF "Busy" \in Mutations THEN Registered ELSE live)
Place == /\ stage = 2 /\ stage' = 3
         /\ IF Choices = {}
               THEN IF "Fallback" \in Mutations /\ 0 \in live
                    THEN placed' = 0 ELSE placed' = Waiting
               ELSE placed' \in Choices
         /\ UNCHANGED <<pool,live,hard,stale,reboot,reload>>
Next == Filter \/ Restart \/ Reload \/ Place \/ (stage = 3 /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Filter) /\ WF_vars(Place)
HardPlacement == placed = Waiting \/
                 placed \in (First \cap Second \cap Required \cap Matching \cap live)
EventuallyDecided == <>(stage=3)
NoWitness == ~(placed = 1 /\ reboot /\ reload /\ live = {1})
===================================================================
