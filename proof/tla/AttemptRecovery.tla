------------------------ MODULE AttemptRecovery ------------------------
(*
One completed attempt with a nonzero charge, followed by a held retry.
Each transition represents a committed transaction. Deadline or cancellation
can end the retry while blocked. An eligible retry may also start after
release. A crash before a start reconstructs state from the journal.
*)
EXTENDS Naturals
CONSTANT Mutations
VARIABLES phase, charged, since, stored, now, recovered, restored, ended
vars == <<phase,charged,since,stored,now,recovered,restored,ended>>
Init == /\ phase = "running" /\ charged = 1 /\ since = 0 /\ stored = 0
        /\ now = 1 /\ recovered = FALSE /\ restored = 0 /\ ended = 0
Retry == /\ phase = "running" /\ phase' = "held"
         /\ charged' = IF "Carry" \in Mutations THEN charged ELSE 0
         /\ stored' = now /\ since' = now /\ now' = now+1
         /\ ended' = 1
         /\ UNCHANGED <<recovered,restored>>
Release == /\ phase = "held" /\ phase' = "eligible"
           /\ since' = now /\ stored' = IF "Forget" \in Mutations THEN stored ELSE now
           /\ now' = now+1 /\ UNCHANGED <<charged,recovered,restored,ended>>
Recover == /\ ~recovered /\ phase \in {"held","eligible"}
           /\ recovered' = TRUE /\ restored' = since
           /\ since' = IF "Reset" \in Mutations THEN now ELSE stored
           /\ UNCHANGED <<phase,charged,now,stored,ended>>
Cancel == /\ phase \in {"held","eligible"} /\ phase' = "cancelled"
          /\ ended' = ended + (IF "Duplicate" \in Mutations THEN 1 ELSE charged)
          /\ UNCHANGED <<now,since,stored,charged,restored,recovered>>
Start == /\ phase = "eligible" /\ phase' = "started"
         /\ UNCHANGED <<now,since,stored,charged,restored,recovered,ended>>
Done == phase \in {"cancelled","started"}
Finish == Cancel \/ Start
Next == Retry \/ Release \/ Recover \/ Finish \/ (Done /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Retry) /\ WF_vars(Finish)
Clean == phase # "running" => charged = 0
Once == phase = "cancelled" => ended = 1
Clock == recovered /\ phase # "held" => since = stored /\ since >= restored
Durable == stored = since
Progress == <>Done
NoRetry == ~(recovered /\ restored = 2 /\ phase = "cancelled")
========================================================================
