--------------------------- MODULE Receipts ---------------------------
(* One publisher may retry. Each successful confirmation belongs to one
   attempt. Only the last successful attempt can release a dependent.
   A retired segment is durable before the original can be forgotten. *)
EXTENDS Naturals
CONSTANT Mutations
VARIABLES attempt, running, blob, acknowledged, retired, lost, released, crash
vars == <<attempt,running,blob,acknowledged,retired,lost,released,crash>>
Init == /\ attempt = 1 /\ running = TRUE /\ blob = 0 /\ acknowledged = 0
        /\ retired = FALSE /\ lost = FALSE /\ released = FALSE /\ crash = FALSE
Publish == /\ running /\ acknowledged = 0
           /\ \E sender \in 1..attempt :
                /\ sender = attempt \/ "Stale" \in Mutations
                /\ blob' = sender
           /\ UNCHANGED <<running,attempt,acknowledged,retired,lost,released,crash>>
Ack == /\ running /\ acknowledged = 0 /\ (blob > 0 \/ "Before" \in Mutations)
       /\ acknowledged' = attempt
       /\ UNCHANGED <<running,attempt,blob,retired,lost,released,crash>>
Retry == /\ running /\ attempt = 1 /\ attempt' = 2
         /\ acknowledged' = IF "Reuse" \in Mutations THEN acknowledged ELSE 0
         /\ blob' = 0
         /\ UNCHANGED <<running,retired,lost,released,crash>>
Finish == /\ running /\ running' = FALSE
          /\ UNCHANGED <<attempt,blob,acknowledged,retired,lost,released,crash>>
Archive == /\ ~running /\ ~retired /\ retired' = TRUE
           /\ UNCHANGED <<attempt,running,blob,acknowledged,lost,released,crash>>
Remove == /\ ~running /\ ~lost /\ (retired \/ "Gap" \in Mutations)
          /\ lost' = TRUE
          /\ UNCHANGED <<attempt,running,blob,acknowledged,retired,released,crash>>
Crash == /\ ~crash /\ crash' = TRUE
         /\ blob' = (IF acknowledged = 0 THEN 0 ELSE blob)
         /\ UNCHANGED <<attempt,running,acknowledged,retired,lost,released>>
Release == /\ ~running /\ ~released /\ (acknowledged = attempt \/ "Claim" \in Mutations)
           /\ released' = TRUE
           /\ UNCHANGED <<attempt,running,blob,acknowledged,retired,lost,crash>>
Done == lost /\ (released \/ acknowledged = 0)
Next == Publish \/ Ack \/ Retry \/ Finish \/ Archive \/ Remove \/ Crash \/ Release
        \/ (Done /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Finish) /\ WF_vars(Archive) /\ WF_vars(Remove)
        /\ WF_vars(Release)
Durable == acknowledged = 0 \/ (acknowledged = attempt /\ blob = attempt)
Verified == released => (blob = attempt /\ acknowledged = attempt)
Covered == lost => retired
Progress == <>Done
NoSuccess == ~(crash /\ released /\ attempt = 2 /\ lost)
=============================================================================
