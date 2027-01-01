------------------------ MODULE HistoryWindow ------------------------
(*
Two tasks submitted together. Task 0 accrues, task 1 waits for its slot.
The client can issue sacct in the submission millisecond and the clock
may advance again before the controller constructs its view. Selection
has an exclusive upper bound. Credit depends on the observation time.
*)
EXTENDS Naturals
CONSTANT Mutations
VARIABLES clock, phase, submitted, endTime, rows
vars == <<clock, phase, submitted, endTime, rows>>
Empty == [i \in {} |-> 0]
Init == /\ clock = 0 /\ phase = "new"
        /\ submitted = 0 /\ endTime = 0 /\ rows = Empty

Tick == /\ phase # "done" /\ clock < 1001
        /\ clock' \in {n \in {1,999,1000,1001} : n > clock}
        /\ UNCHANGED <<phase, submitted, endTime, rows>>
Submit == /\ phase = "new" /\ phase' = "submitted" /\ submitted' = clock
          /\ UNCHANGED <<clock, endTime, rows>>
Poll == /\ phase = "submitted" /\ phase' = "sent"
        /\ endTime' = IF "EqualEnd" \in Mutations THEN clock ELSE clock + 1000
        /\ UNCHANGED <<clock, submitted, rows>>
Reply ==
    LET now == IF "CreditToEnd" \in Mutations THEN endTime ELSE clock
        seconds == (now - submitted) \div 1000
    IN /\ phase = "sent" /\ phase' = "done"
       /\ rows' = IF submitted < endTime
                  THEN [i \in {0,1} |-> IF i = 0 THEN seconds ELSE 0]
                  ELSE Empty
       /\ UNCHANGED <<clock, submitted, endTime>>
Done == phase = "done"
Next == Tick \/ Submit \/ Poll \/ Reply \/ (Done /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Submit) /\ WF_vars(Poll) /\ WF_vars(Reply)

Visible == Done => DOMAIN rows = {0,1}
CurrentAge == Done /\ DOMAIN rows = {0,1} =>
              rows[0] = (clock - submitted) \div 1000 /\ rows[1] = 0
Progress == <>Done
NoImmediateRead == ~(Done /\ clock = submitted /\ DOMAIN rows = {0,1})
=======================================================================
