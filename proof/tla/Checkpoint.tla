------------------------- MODULE Checkpoint -------------------------
(*
One logical job. Reports name an attempt. Crashing the controller loses an
uncommitted checkpoint report. The node may send it again, or an old one
may arrive during a later yield. We abstract the id to its originating
attempt. Jobs and released resources only advance on a terminal node report.
*)
EXTENDS Naturals
CONSTANTS Attempts, Mutations
VARIABLES phase, attempt, saved, pending, owners, cancelled, restored, crash
vars == <<phase, attempt, saved, pending, owners, cancelled, restored, crash>>

Init == /\ phase = "running" /\ attempt = 1 /\ saved = 0 /\ pending = 0
        /\ owners = 1 /\ cancelled = FALSE /\ restored = FALSE /\ crash = FALSE
Ask == /\ phase = "running" /\ phase' = "saving"
       /\ owners' = IF "Early" \in Mutations THEN 0 ELSE owners
       /\ UNCHANGED <<attempt, saved, pending, cancelled, restored, crash>>
Report == /\ phase = "saving" /\ pending = 0
          /\ \E a \in 1..attempt :
              /\ (a = attempt \/ "Stale" \in Mutations)
              /\ pending' = a
          /\ UNCHANGED <<phase, attempt, saved, owners, cancelled, restored, crash>>
Commit == /\ pending # 0 /\ phase = "saving"
          /\ saved' = pending /\ pending' = 0
          /\ UNCHANGED <<phase, attempt, owners, cancelled, restored, crash>>
Cancel == /\ phase \in {"saving", "running"} /\ ~cancelled
          /\ cancelled' = TRUE
          /\ UNCHANGED <<phase, attempt, saved, pending, owners, restored, crash>>
Crash == /\ ~crash /\ phase = "saving"
         /\ crash' = TRUE /\ pending' = 0
         /\ UNCHANGED <<phase, attempt, saved, owners, cancelled, restored>>
Finish == /\ phase = "saving" \/ (phase = "running" /\ cancelled)
          /\ phase' = IF cancelled /\ "LostCancel" \notin Mutations THEN "cancelled"
                      ELSE IF saved = attempt \/ ("Stale" \in Mutations /\ saved > 0)
                           THEN "ready" ELSE "held"
          /\ owners' = 0 /\ pending' = 0
          /\ UNCHANGED <<attempt, saved, cancelled, restored, crash>>
NextRun == /\ phase = "ready" /\ attempt < Attempts
           /\ phase' = "running" /\ attempt' = attempt + 1
           /\ owners' = 1 /\ restored' = TRUE
           /\ UNCHANGED <<saved, pending, cancelled, crash>>
Done == phase \in {"cancelled", "held"} \/ (phase = "ready" /\ attempt = Attempts)
Next == Ask \/ Report \/ Commit \/ Cancel \/ Crash \/ Finish \/ NextRun
        \/ (Done /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Ask) /\ WF_vars(Finish) /\ WF_vars(NextRun)
Retained == (phase \in {"running","saving"}) <=> (owners = 1)
Confirmed == phase = "ready" => saved = attempt
CancelWins == cancelled => phase \notin {"ready","held"}
NoRestart == ~(restored /\ crash /\ attempt = Attempts)
Progress == <>Done
=====================================================================
