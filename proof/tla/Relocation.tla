--------------------------- MODULE Relocation ---------------------------
(* A forecast is not a destination reservation. A neighbor can win a
   new allocation between the trial and the restart. One old checkpoint
   exists at the beginning. A stale acknowledgement can arrive late. *)
EXTENDS Naturals
CONSTANT Mutations
VARIABLES phase, source, target, saved, contender, running, crash, fresh
vars == <<phase,source,target,saved,contender,running,crash,fresh>>
Init == /\ phase = "trial" /\ source = TRUE /\ target = FALSE /\ saved = 1
        /\ contender \in BOOLEAN /\ running = FALSE /\ crash = FALSE /\ fresh = FALSE
Plan == /\ phase = "trial" /\ ~contender
        /\ phase' = "saving"
        /\ source' = ("ReleaseEarly" \notin Mutations)
        /\ UNCHANGED <<target,saved,contender,running,crash,fresh>>
Confirm == /\ phase = "saving" /\ ~fresh
           /\ saved' = 2 /\ fresh' = TRUE
           /\ UNCHANGED <<phase,source,target,contender,running,crash>>
Leave == /\ phase = "saving"
         /\ phase' = IF (fresh \/ "Stale" \in Mutations) THEN "queued" ELSE "held"
         /\ source' = FALSE
         /\ UNCHANGED <<target,saved,contender,running,crash,fresh>>
Head == /\ ~source /\ ~target /\ target' = TRUE
        /\ UNCHANGED <<phase,source,saved,contender,running,crash,fresh>>
Compete == /\ phase = "saving" /\ ~contender /\ contender' = TRUE
           /\ UNCHANGED <<phase,source,target,saved,running,crash,fresh>>
Free == /\ contender /\ contender' = FALSE
        /\ UNCHANGED <<phase,source,target,saved,running,crash,fresh>>
Resume == /\ phase = "queued" /\ (~contender \/ "TrustTrial" \in Mutations)
          /\ running' = TRUE /\ phase' = "restored"
          /\ UNCHANGED <<source,target,saved,contender,crash,fresh>>
Restart == /\ ~crash /\ crash' = TRUE
           /\ saved' = IF "Forget" \in Mutations THEN 0 ELSE saved
           /\ UNCHANGED <<phase,source,target,contender,running,fresh>>
Done == target /\ (running \/ phase = "held")
Next == Plan \/ Confirm \/ Leave \/ Head \/ Compete \/ Free \/ Resume \/ Restart
        \/ (Done /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Plan) /\ WF_vars(Leave) /\
        WF_vars(Head) /\ WF_vars(Free) /\ WF_vars(Resume)
Retained == source <=> phase \in {"trial","saving"}
NoOverlap == ~(source /\ target) /\ ~(running /\ (source \/ contender))
NoStale == running => fresh
Durable == saved = (IF fresh THEN 2 ELSE 1)
NoSuccess == ~(running /\ target /\ crash)
Progress == <>Done
=============================================================================
