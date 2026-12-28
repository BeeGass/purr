----------------------------- MODULE Undo -----------------------------
(*
A pending or running batch job has just been cancelled at time zero. At most
one restart can occur. A later cleanup, a repeated cancel or a restart cannot
extend the original deadline. An unknown timestamp represents a legacy store.
*)
EXTENDS Naturals
CONSTANT Mutations
VARIABLES clock, stamp, active, width, crash, again, accepted, legacy
vars == <<clock, stamp, active, width, crash, again, accepted, legacy>>

Init == /\ clock = 0 /\ active \in BOOLEAN /\ width \in {0,2}
        /\ legacy \in BOOLEAN /\ (legacy => ~active)
        /\ stamp = (IF legacy THEN 5 ELSE 0)
        /\ crash = FALSE /\ again = FALSE /\ accepted = 5

Tick == /\ clock < 4 /\ clock' = clock + 1
        /\ UNCHANGED <<stamp, active, width, crash, again, accepted, legacy>>
Cleanup == /\ active /\ active' = FALSE
           /\ stamp' = (IF "Cleanup" \in Mutations THEN clock ELSE stamp)
           /\ UNCHANGED <<clock, width, crash, again, accepted, legacy>>
Restart == /\ ~crash /\ crash' = TRUE
           /\ stamp' = (IF "Restart" \in Mutations THEN clock ELSE stamp)
           /\ UNCHANGED <<clock, active, width, again, accepted, legacy>>
Repeat == /\ active /\ ~again /\ again' = TRUE
          /\ stamp' = (IF "Repeat" \in Mutations THEN clock ELSE stamp)
          /\ UNCHANGED <<clock, active, width, crash, accepted, legacy>>
Restore == /\ accepted = 5
           /\ ((stamp <= clock /\ (clock < stamp + width \/
                  ("Inclusive" \in Mutations /\ clock = stamp + width))) \/
                 ("Legacy" \in Mutations /\ legacy))
           /\ accepted' = clock
           /\ UNCHANGED <<clock, stamp, active, width, crash, again, legacy>>
Done == clock = 4 /\ ~active
Next == Tick \/ Cleanup \/ Restart \/ Repeat \/ Restore \/ (Done /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Tick) /\ WF_vars(Cleanup)
Timely == accepted = 5 \/ (~legacy /\ accepted < width)
EventuallyClean == <>Done
NoRecovery == ~(Done /\ crash /\ again /\ accepted = 1)
====================================================================
