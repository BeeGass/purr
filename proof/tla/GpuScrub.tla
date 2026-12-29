------------------------------- MODULE GpuScrub -------------------------------
(*
Two different owners of one card. An unacknowledged write may leave it
dirty. Loss of the shepherd can leave a task or the site driver running.
A durable obligation blocks admission across that loss. Agent and driver
reports are trusted observations, not a model of physical VRAM.
*)
EXTENDS Naturals
CONSTANTS Mutations
VARIABLES phase, epoch, owner, dirty, intent, busy, crashed, wrong,
          overlapped, leaked, stale, early, foreign, served

gate == <<phase,epoch,owner,dirty,intent,busy,crashed>>
bad == <<wrong,overlapped,leaked,stale,early,foreign>>
vars == <<gate,bad,served>>
Init == /\ phase = "idle" /\ epoch = 0 /\ owner = 0 /\ dirty = TRUE
        /\ intent = 0 /\ busy = FALSE /\ crashed = FALSE /\ served = 0
        /\ wrong = FALSE /\ overlapped = FALSE /\ leaked = FALSE
        /\ stale = FALSE /\ early = FALSE /\ foreign = FALSE

Enroll == /\ phase = "idle" /\ epoch < 2
          /\ epoch' = epoch + 1 /\ owner' = epoch + 1
          /\ phase' = "before" /\ intent' = epoch + 1
          /\ early' = (early \/ intent # 0)
          /\ UNCHANGED <<dirty,busy,crashed,wrong,overlapped,leaked,stale,foreign,served>>

Erase == /\ phase \in {"before","after","recover"}
         /\ (~busy \/ "Busy" \in Mutations)
         /\ \E site \in BOOLEAN :
              /\ (site \/ "Host" \in Mutations)
              /\ foreign' = (foreign \/ ~site)
         /\ phase' = IF phase = "before" THEN "admit" ELSE "release"
         /\ dirty' \in BOOLEAN
         /\ overlapped' = (overlapped \/ busy)
         /\ UNCHANGED <<epoch,owner,intent,busy,crashed,wrong,leaked,stale,early,served>>

Check == /\ phase \in {"admit","release"}
         /\ \E reply \in 0..2, user \in 1..2 :
              /\ (reply = intent \/ "Replay" \in Mutations)
              /\ (user = owner \/ "Owner" \in Mutations)
              /\ wrong' = (wrong \/ owner # user)
              /\ stale' = (stale \/ reply # epoch)
         /\ (~dirty \/ "Readback" \in Mutations)
         /\ phase' = IF phase = "admit" THEN "live" ELSE "idle"
         /\ intent' = IF phase = "admit" THEN intent ELSE 0
         /\ leaked' = (leaked \/ dirty)
         /\ served' = IF phase = "admit" THEN served + 1 ELSE served
         /\ UNCHANGED <<epoch,owner,busy,crashed,dirty,overlapped,early,foreign>>

Use == /\ phase = "live" /\ phase' = "after" /\ dirty' = TRUE
       /\ UNCHANGED <<epoch,owner,intent,busy,crashed,bad,served>>
Crash == /\ phase \notin {"idle","blocked"} /\ ~crashed
         /\ phase' = IF "Lose" \in Mutations THEN "idle" ELSE "recover"
         /\ crashed' = TRUE /\ busy' \in BOOLEAN
         /\ dirty' = (dirty \/ phase = "live")
         /\ UNCHANGED <<epoch,owner,intent,bad,served>>
Quiesce == /\ busy /\ busy' = FALSE
           /\ UNCHANGED <<phase,epoch,owner,dirty,intent,crashed,bad,served>>
Failure == /\ phase \in {"before","admit","after","release","recover"}
           /\ phase' = IF "Skip" \in Mutations THEN "idle" ELSE "blocked"
           /\ UNCHANGED <<epoch,owner,dirty,intent,busy,crashed,bad,served>>
Terminal == phase = "blocked" \/ (phase = "idle" /\ epoch = 2)
Next == Enroll \/ Erase \/ Check \/ Use \/ Crash \/ Quiesce \/ Failure
        \/ (Terminal /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Enroll) /\ WF_vars(Erase) /\ WF_vars(Check)
        /\ WF_vars(Use) /\ WF_vars(Quiesce) /\ WF_vars(Failure)
NoOverlap == ~overlapped
Bound == ~foreign
Clean == ~leaked
Owner == ~wrong
Current == ~stale
Fenced == ~early /\ (phase = "idle" => intent = 0)
Done == <>Terminal
NeverRecovered == ~(crashed /\ served = 2 /\ phase = "idle")
NeverBlocked == phase # "blocked"
===============================================================================
