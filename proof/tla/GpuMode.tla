------------------------- MODULE GpuMode -------------------------
(*
A request can use one pre-existing MIG instance or reserve half of one
managed MPS card. A held MPS reservation must survive suspension and a
node daemon restart, and must be lost on broker withdrawal. Broker expiry
is a logical fencing event, not an instantaneous guarantee about SIGKILL.
*)
EXTENDS Naturals
CONSTANT Mutations
VARIABLES stage, pool, class, single, fence, owner, measured, fresh,
          previous, lease, paused, restart, stopped, charged
facts == <<pool,class,single,fence,owner,measured,fresh,previous>>
vars == <<stage,facts,lease,paused,restart,stopped,charged>>
Mps == pool = "mps"
End == stage \in {"refused","done"}
Init == /\ pool \in {"mig","mps"} /\ class \in BOOLEAN /\ single \in BOOLEAN
        /\ fence \in BOOLEAN /\ owner \in BOOLEAN /\ measured \in BOOLEAN
        /\ fresh \in BOOLEAN /\ previous \in {0,50,100}
        /\ stage = "new" /\ lease = FALSE /\ paused = FALSE
        /\ restart = FALSE /\ stopped = FALSE
        /\ charged = 0
Allowed == (class \/ "Class" \in Mutations) /\ (single \/ "Distributed" \in Mutations)
           /\ (~Mps \/ ((owner \/ "Owner" \in Mutations)
                   /\ (previous = 0 \/ measured \/ "Sample" \in Mutations)))
Plan == /\ stage = "new" /\ stage' = IF Allowed THEN "planned" ELSE "refused"
        /\ UNCHANGED <<facts,lease,paused,restart,stopped,charged>>
Checked == (fence \/ "Fence" \in Mutations)
           /\ (~Mps \/ ((fresh \/ "Stale" \in Mutations)
                   /\ (previous + 50 <= 100 \/ "Units" \in Mutations)))
Start == /\ stage = "planned"
         /\ stage' = IF Checked THEN "running" ELSE "refused"
         /\ lease' = (Checked /\ Mps)
         /\ charged' = IF lease' THEN 50 ELSE 0
         /\ UNCHANGED <<facts,paused,restart,stopped>>
Pause == /\ stage = "running" /\ ~paused /\ paused' = TRUE
         /\ UNCHANGED <<stage,facts,lease,restart,stopped,charged>>
Reconnect == /\ stage = "running" /\ ~restart /\ restart' = TRUE
             /\ charged' = IF "Restart" \in Mutations THEN 0 ELSE charged
             /\ UNCHANGED <<stage,facts,paused,lease,stopped>>
Withdraw == /\ stage = "running" /\ lease /\ stopped' = TRUE /\ lease' = FALSE
            /\ stage' = IF "Keep" \in Mutations /\ paused THEN "running" ELSE "fenced"
            /\ UNCHANGED <<facts,paused,restart,charged>>
Cleanup == /\ stage \in {"running","fenced"} /\ stage' = "done"
           /\ lease' = FALSE /\ charged' = 0
           /\ UNCHANGED <<facts,paused,restart,stopped>>
Next == Plan \/ Start \/ Pause \/ Reconnect \/ Withdraw \/ Cleanup \/ (End /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Plan) /\ WF_vars(Start) /\ WF_vars(Cleanup)

Consented == stage = "running" => (class /\ single /\ fence /\ (~Mps \/ owner))
Ready == (stage = "running" /\ Mps) => (fresh /\ (previous = 0 \/ measured))
Conserved == (stage \in {"running","fenced"} /\ Mps) => (charged=50 /\ previous+charged<=100)
Protected == (stage = "running" /\ Mps) => (lease /\ ~stopped)
Empty == End => (~lease /\ charged=0)
Complete == <>End
NoRevokedPause == ~(stage="done" /\ paused /\ stopped /\ restart /\ previous=50)
=======================================================================
