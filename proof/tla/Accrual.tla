------------------------- MODULE Accrual --------------------------
(*
Jobs 1 and 2 share a user, 3 belongs to a second user. One common
account permits two jobs to accrue, reduced to one at reload. A hold,
dependency or stopped scope makes a job ineligible. Any eligible job
can start even if it is not accruing. Three ticks, one restart and
one requeue. Check both pending-slot counts and credited duration.
*)
EXTENDS Naturals, FiniteSets
CONSTANT Mutations
Jobs == {1,2,3}
Alice == {1,2}
VARIABLES pending, gated, max, ticks, credit, expected, restart, retried,
          closed, without
vars == <<pending, gated, max, ticks, credit, expected, restart, retried, closed, without>>
Zero == [j \in Jobs |-> 0]
Init == /\ pending = Jobs /\ gated = {3} /\ max = 2 /\ ticks = 0
        /\ credit = Zero /\ expected = Zero /\ restart = FALSE
        /\ retried = FALSE /\ closed = FALSE /\ without = FALSE
Eligible == pending \ gated
Candidates == IF "Held" \in Mutations THEN pending ELSE Eligible
First == IF 1 \in Candidates THEN {1} ELSE IF 2 \in Candidates THEN {2} ELSE {}
A == IF "User" \in Mutations THEN Alice \cap Candidates ELSE First
B == IF 3 \in Candidates /\ (Cardinality(A) < max \/ "Group" \in Mutations)
     THEN {3} ELSE {}
Seats == A \cup B
Add(old, selected) == [j \in Jobs |-> old[j] + IF j \in selected THEN 1 ELSE 0]
Tick == /\ ticks < 3 /\ ticks' = ticks + 1
        /\ expected' = Add(expected,Seats)
        /\ credit' = Add(credit,IF "Backdate" \in Mutations THEN Eligible ELSE Seats)
        /\ UNCHANGED <<pending, gated, max, restart, retried, closed, without>>
Hold == /\ ~closed /\ \E j \in Eligible : gated' = gated \cup {j}
        /\ UNCHANGED <<pending, max, ticks, credit, expected, restart, retried, closed, without>>
Release == /\ \E j \in gated : gated' = gated \ {j}
           /\ UNCHANGED <<pending, max, ticks, credit, expected, restart, retried, closed, without>>
Start == /\ \E j \in Eligible :
              /\ pending' = pending \ {j}
              /\ without' = (without \/ j \notin Seats)
         /\ UNCHANGED <<gated, max, ticks, credit, expected, restart, retried, closed>>
Retry == /\ ~closed /\ 1 \notin pending /\ ~retried /\ retried' = TRUE
         /\ pending' = pending \cup {1}
         /\ expected' = [expected EXCEPT ![1] = 0]
         /\ credit' = IF "Carry" \in Mutations THEN credit ELSE [credit EXCEPT ![1] = 0]
         /\ UNCHANGED <<gated, max, ticks, restart, closed, without>>
Restart == /\ ~restart /\ restart' = TRUE
           /\ credit' = IF "Forget" \in Mutations THEN Zero ELSE credit
           /\ UNCHANGED <<pending, gated, max, ticks, expected, retried, closed, without>>
Tighten == /\ max = 2 /\ max' = 1
           /\ UNCHANGED <<pending, gated, ticks, credit, expected, restart, retried, closed, without>>
Close == /\ ~closed /\ closed' = TRUE
         /\ UNCHANGED <<pending, gated, max, ticks, credit, expected, restart, retried, without>>
Done == closed /\ pending = {}
Next == Tick \/ Hold \/ Release \/ Start \/ Retry \/ Restart \/ Tighten \/ Close \/ (Done /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Close) /\ WF_vars(Release) /\ WF_vars(Start)
Within == Cardinality(Seats) <= max /\ Cardinality(Seats \cap Alice) <= 1
Permitted == Seats \subseteq Eligible
Exact == credit = expected
Progress == <>Done
NoHandoff == ~(Done /\ without /\ restart /\ retried /\ max = 1 /\ credit[1] > 0 /\ credit[2] > 0)
===================================================================
