--------------------------- MODULE Policy ---------------------------
(*
A single admission after trusted rewrites. At most one configuration
change, one authorization lapse, and one subject change can intervene.
The clock reaches the deadline even if the worker never answers.
A committed history record can have an unresponsive observer.
*)
EXTENDS Naturals
CONSTANT Mutations
VARIABLES phase, clock, generation, valid, changed, wire, reply, observer
vars == <<phase, clock, generation, valid, changed, wire, reply, observer>>
Open == phase \in {"queued","asked","answered"}
Done == phase \in {"refused","committed"}

Init == /\ phase = "queued" /\ clock = 0 /\ generation = 0
        /\ valid = TRUE /\ changed = FALSE /\ wire = "empty"
        /\ reply = 3 /\ observer = "idle"

Dispatch == /\ phase = "queued" /\ clock < 2 /\ phase' = "asked"
            /\ wire' = IF "Leak" \in Mutations THEN "full" ELSE "numbers"
            /\ UNCHANGED <<clock, generation, valid, changed, reply, observer>>
Tick == /\ phase \in {"queued","asked"} /\ clock < 2 /\ clock' = clock+1
        /\ UNCHANGED <<phase,generation,valid,changed,wire,reply,observer>>
Expire == /\ phase \in {"queued","asked"} /\ clock = 2 /\ phase' = "refused"
          /\ UNCHANGED <<clock,generation,valid,changed,wire,reply,observer>>
Answer == /\ phase = "asked" /\ reply' \in {0,1,2}
          /\ phase' = IF (reply' = 1 \/ ("Word" \in Mutations /\ reply' = 2))
                         /\ (clock < 2 \/ "Late" \in Mutations)
                       THEN "answered" ELSE "refused"
          /\ UNCHANGED <<clock,generation,valid,changed,wire,observer>>
Reload == /\ Open /\ generation = 0 /\ generation' = 1
          /\ phase' = IF "Reload" \in Mutations THEN phase ELSE "refused"
          /\ UNCHANGED <<clock,valid,changed,wire,reply,observer>>
Lapse == /\ Open /\ valid /\ valid' = FALSE
         /\ UNCHANGED <<phase,clock,generation,changed,wire,reply,observer>>
Change == /\ phase \in {"asked","answered"} /\ ~changed /\ changed' = TRUE
          /\ UNCHANGED <<phase,clock,generation,valid,wire,reply,observer>>

Commit == /\ phase = "answered"
          /\ phase' = IF (valid \/ "Lapse" \in Mutations) /\
                          (~changed \/ "Change" \in Mutations)
                      THEN "committed" ELSE "refused"
          /\ UNCHANGED <<clock,generation,valid,changed,wire,reply,observer>>
Observe == /\ observer = "idle" /\ (phase = "committed" \/ "Early" \in Mutations)
           /\ observer' \in {"lost","waiting","accepted"}
           /\ UNCHANGED <<phase,clock,generation,valid,changed,wire,reply>>
Next == Dispatch \/ Tick \/ Expire \/ Answer \/ Lapse \/ Change \/ Reload \/
        Commit \/ Observe \/ (Done /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Tick) /\ WF_vars(Expire) /\ WF_vars(Commit)

Redacted == wire \in {"empty","numbers"}
Authorized == phase = "committed" =>
              (generation = 0 /\ valid /\ ~changed /\ reply = 1 /\ clock < 2)
AfterCommit == observer # "idle" => phase = "committed"
Terminates == <>Done
NoHeldSink == ~(phase = "committed" /\ clock = 1 /\ observer = "waiting")
=====================================================================
