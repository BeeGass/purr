--------------------------- MODULE Budget ---------------------------
(*
One shared rail (capacity 4) and one rack (2). Job 1 uses the rack
floor of one despite not declaring watts. Job 2 needs the whole rack.
Job 3 is outside the rack but needs the same storage rail. Changing
software licences must not turn any resource claim into spare capacity.
*)
EXTENDS Naturals, FiniteSets
CONSTANT Mutations
VARIABLES held, billed, leaving, crash, closed, finished
vars == <<held, billed, leaving, crash, closed, finished>>
Jobs == {1,2,3}
Draw(s) == (IF 1 \in s THEN 1 ELSE 0) + (IF 2 \in s THEN 2 ELSE 0)
Rail(s) == (IF 3 \in s THEN 3 ELSE 0) + Cardinality(s \cap {1,2})
Fits(s) == /\ Draw(IF "Floor" \in Mutations THEN s \ {1} ELSE s) <= 2
           /\ Rail(s) <= 4

Init == /\ held = {} /\ billed = {} /\ leaving = {}
        /\ crash = FALSE /\ closed = FALSE /\ finished = {}
Start == /\ ~closed
         /\ \E j \in Jobs \ held :
              /\ Fits(billed \cup {j})
              /\ billed' = billed \cup {j} /\ held' = held \cup {j}
         /\ UNCHANGED <<leaving, crash, closed, finished>>
Change == /\ billed # {}
          /\ billed' = (IF "Edit" \in Mutations THEN {} ELSE billed)
          /\ UNCHANGED <<held, leaving, crash, closed, finished>>
Ask == /\ \E j \in held \ leaving :
            /\ leaving' = leaving \cup {j}
            /\ billed' = (IF "Early" \in Mutations THEN billed \ {j} ELSE billed)
       /\ UNCHANGED <<held, crash, closed, finished>>
Report == /\ \E j \in leaving :
               /\ leaving' = leaving \ {j} /\ held' = held \ {j}
               /\ billed' = billed \ {j} /\ finished' = finished \cup {j}
          /\ UNCHANGED <<crash, closed>>
Restart == /\ ~crash /\ crash' = TRUE
           /\ billed' = (IF "Forget" \in Mutations THEN {} ELSE held)
           /\ UNCHANGED <<held, leaving, closed, finished>>
Close == /\ ~closed /\ closed' = TRUE
         /\ UNCHANGED <<held, billed, leaving, crash, finished>>
Done == closed /\ held = {}
Next == Start \/ Change \/ Ask \/ Report \/ Restart \/ Close \/ (Done /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Close) /\ WF_vars(Ask) /\ WF_vars(Report)
Within == Draw(held) <= 2 /\ Rail(held) <= 4
Exact == billed = held /\ leaving \subseteq held
Progress == <>Done
NoReuse == ~(finished = Jobs /\ crash /\ Done)
====================================================================
