------------------------------- MODULE Group -------------------------------
(*
One CPU component and one GPU component. Trial state is volatile. A competing
ordinary job may hold the GPU. Only a durable joint reservation can cause a
launch. A delivery can be retried after one controller failure.
*)
EXTENDS Naturals, FiniteSets
CONSTANT Mutations
Members == {"cpu","gpu"}
VARIABLES phase, trial, held, disk, running, busy, crash, revoked
vars == <<phase, trial, held, disk, running, busy, crash, revoked>>

Init == /\ phase = "open" /\ trial = {} /\ held = {} /\ disk = {}
        /\ running = {} /\ busy \in BOOLEAN /\ crash = FALSE /\ revoked = FALSE
Try == /\ phase = "open" /\ ~revoked
       /\ \E m \in Members \ trial :
          /\ (m # "gpu" \/ ~busy)
          /\ trial' = trial \cup {m}
       /\ held' = (IF "Leak" \in Mutations THEN trial' ELSE held)
       /\ UNCHANGED <<phase, disk, running, busy, crash, revoked>>
Commit == /\ phase = "open" /\ ~revoked
          /\ (trial = Members \/ ("Partial" \in Mutations /\ trial # {}))
          /\ held' = trial /\ phase' = "pending"
          /\ UNCHANGED <<disk, trial, running, busy, crash, revoked>>
Sync == /\ phase = "pending" /\ disk' = held /\ phase' = "ready"
        /\ UNCHANGED <<held, running, busy, crash, revoked, trial>>
Deliver == /\ phase = "ready" \/ ("Early" \in Mutations /\ phase = "pending")
           /\ \E m \in held \ running : running' = running \cup {m}
           /\ UNCHANGED <<phase, trial, held, disk, busy, crash, revoked>>
Free == /\ busy /\ busy' = FALSE
        /\ UNCHANGED <<phase, trial, held, disk, running, crash, revoked>>
Withdraw == /\ phase = "open" /\ ~revoked
            /\ revoked' = TRUE /\ trial' = {} /\ held' = {}
            /\ UNCHANGED <<phase, disk, running, busy, crash>>
Restart == /\ ~crash /\ crash' = TRUE
           /\ trial' = {} /\ held' = (IF "Forget" \in Mutations THEN {} ELSE disk)
           /\ phase' = (IF disk = {} THEN "open" ELSE "ready")
           /\ UNCHANGED <<disk, running, busy, revoked>>
Done == revoked \/ running = Members
Next == Try \/ Commit \/ Sync \/ Deliver \/ Free \/ Withdraw \/ Restart
        \/ (Done /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Try) /\ WF_vars(Commit)
        /\ WF_vars(Sync) /\ WF_vars(Deliver) /\ WF_vars(Free)
Atomic == held \in {{},Members} /\ disk \in {{},Members}
Safe == running # {} => disk = Members
Recovered == disk \subseteq held
Protected == (busy \/ revoked) => held = {}
Progress == <>Done
NoSuccess == ~(crash /\ running = Members /\ disk = Members)
=============================================================================
