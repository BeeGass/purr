------------------------- MODULE Federation -------------------------
(*
One authenticated owner and key, two possible destinations. The home log
is pinned, the site log is received. An issued permit can be retained and
retried indefinitely, even across a network break. The envelope is the
staged payload, delivered before charging and independent of its source.
A local acceptance grants one execution right and one escrow reservation.
No statement about authentication, file contents or physical actuation.
*)
EXTENDS Naturals
CONSTANT Mutations
Sites == {"alpha", "beta"}
VARIABLES pinned, issued, staged, received, count, charged, cancelled,
          fenced, link, crashed, late, missing
vars == <<pinned, issued, staged, received, count, charged, cancelled,
          fenced, link, crashed, late, missing>>

Init == /\ pinned = "none" /\ issued = {} /\ staged = {} /\ received = {}
        /\ count = 0 /\ charged = 0 /\ link = 0 /\ crashed = FALSE
        /\ cancelled = FALSE /\ fenced = FALSE /\ late = FALSE /\ missing = FALSE
Online == link # 1
Pin == /\ Online /\ pinned = "none" /\ pinned' \in Sites
       /\ UNCHANGED <<issued, staged, received, count, charged, cancelled,
                      fenced, link, crashed, late, missing>>
Issue == /\ Online /\ pinned \in Sites /\ ~cancelled
         /\ issued' = issued \cup {pinned}
         /\ UNCHANGED <<pinned, staged, received, count, charged, cancelled,
                        fenced, link, crashed, late, missing>>
Stage == /\ Online /\ \E s \in issued : staged' = staged \cup {s}
         /\ UNCHANGED <<pinned, issued, received, count, charged, cancelled,
                        fenced, link, crashed, late, missing>>
Deliver == /\ Online /\ count < 3
           /\ ~fenced \/ "Late" \in Mutations
           /\ \E s \in issued \ received :
                /\ s \in staged \/ "SkipStage" \in Mutations
                /\ received' = received \cup {s}
                /\ missing' = (missing \/ s \notin staged)
           /\ late' = (late \/ fenced)
           /\ count' = count + 1 /\ charged' = charged + 1
           /\ UNCHANGED <<pinned, issued, staged, cancelled, fenced, link, crashed>>
Retry == /\ Online /\ received # {} /\ charged < 3
         /\ charged' = (IF "DoubleCharge" \in Mutations THEN charged + 1 ELSE charged)
         /\ UNCHANGED <<pinned, issued, staged, received, count, cancelled,
                        fenced, link, crashed, late, missing>>
Crash == /\ ~crashed /\ crashed' = TRUE
         /\ received' = (IF "Forget" \in Mutations THEN {} ELSE received)
         /\ UNCHANGED <<pinned, issued, staged, count, charged, cancelled,
                        fenced, link, late, missing>>
Break == /\ link = 0 /\ link' = 1
         /\ IF "Reassign" \in Mutations /\ pinned \in Sites
               THEN pinned' \in Sites \ {pinned} ELSE UNCHANGED pinned
         /\ UNCHANGED <<issued, staged, received, count, charged, cancelled,
                        fenced, crashed, late, missing>>
Heal == /\ link = 1 /\ link' = 2
        /\ UNCHANGED <<pinned, issued, staged, received, count, charged, cancelled,
                       fenced, crashed, late, missing>>
Cancel == /\ pinned \in Sites /\ ~cancelled /\ cancelled' = TRUE
          /\ UNCHANGED <<pinned, issued, staged, received, count, charged,
                         fenced, link, crashed, late, missing>>
Fence == /\ Online /\ cancelled /\ ~fenced /\ fenced' = TRUE
         /\ UNCHANGED <<pinned, issued, staged, received, count, charged,
                        cancelled, link, crashed, late, missing>>
Next == Pin \/ Issue \/ Stage \/ Deliver \/ Retry \/ Crash \/ Break \/ Heal
        \/ Cancel \/ Fence \/ (fenced /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Heal) /\ WF_vars(Pin) /\ WF_vars(Issue)
             /\ WF_vars(Stage) /\ WF_vars(Deliver) /\ WF_vars(Fence)
AtMostOnce == count <= 1
OneCharge == charged = count
NoLate == ~late
Staged == ~missing
Progress == (<>(count = 1) \/ <>fenced) /\ (cancelled ~> fenced)
NoRecovery == ~(count = 1 /\ crashed /\ link = 2 /\ cancelled /\ fenced)
=====================================================================
