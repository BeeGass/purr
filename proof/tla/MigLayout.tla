------------------------- MODULE MigLayout -------------------------
(*
Two successive grants on a board with a retained unrelated instance.
A pair consumes two entries of the rollback stack, GI then CI. A failed
default CI can leave a confirmed odd prefix. Receipt loss before the
first durable write is ambiguous. Removal instead has a persisted target
before its effect, permitting recovery from exactly one missing entry.
*)
EXTENDS Naturals
CONSTANT Mutations
VARIABLES epoch, owner, phase, board, recorded, kept, unknown, prepared
vars == <<epoch,owner,phase,board,recorded,kept,unknown,prepared>>

Init == /\ epoch = 0 /\ owner = 0 /\ phase = "idle"
        /\ board = 0 /\ recorded = 0 /\ kept = TRUE
        /\ unknown = FALSE /\ prepared = FALSE
Claim == /\ phase = "idle" /\ epoch < 2
         /\ epoch' = epoch + 1 /\ owner' = epoch + 1 /\ phase' = "building"
         /\ UNCHANGED <<board,recorded,kept,unknown,prepared>>
Create == /\ phase = "building" /\ recorded < 4
          /\ board' \in {recorded+1, recorded+2} /\ phase' = "receipt"
          /\ UNCHANGED <<epoch,owner,recorded,kept,unknown,prepared>>
Confirm == /\ phase = "receipt" /\ recorded' = board
           /\ phase' = IF board \in {1,3} THEN "restore"
                        ELSE IF board = 4 THEN "ready" ELSE "building"
           /\ UNCHANGED <<epoch,owner,board,kept,unknown,prepared>>
Lost == /\ phase = "receipt" /\ unknown' = TRUE
        /\ phase' = IF "Unknown" \in Mutations THEN "restore" ELSE "blocked"
        /\ UNCHANGED <<epoch,owner,board,recorded,kept,prepared>>
Start == /\ phase = "ready" /\ phase' = "live"
         /\ UNCHANGED <<epoch,owner,board,recorded,kept,unknown,prepared>>
Reap == /\ phase \in {"building","ready","live"} /\ phase' = "restore"
        /\ UNCHANGED <<epoch,owner,board,recorded,kept,unknown,prepared>>
Prepare == /\ phase = "restore" /\ board > 0 /\ phase' = "prepared"
           /\ prepared' = ("Unprepared" \notin Mutations)
           /\ UNCHANGED <<epoch,owner,board,recorded,kept,unknown>>
Delete == /\ phase = "prepared" /\ board = recorded /\ board > 0
          /\ phase' = "effect" /\ board' = board - 1
          /\ kept' = ("Retained" \notin Mutations)
          /\ UNCHANGED <<epoch,owner,recorded,unknown,prepared>>
Recover == /\ phase = "effect" /\ prepared /\ recorded = board + 1
           /\ phase' = "restore" /\ prepared' = FALSE /\ recorded' = board
           /\ UNCHANGED <<epoch,owner,board,kept,unknown>>
Release == /\ phase = "restore" /\ (board = 0 \/ "Early" \in Mutations)
           /\ phase' = "idle" /\ owner' = 0
           /\ UNCHANGED <<epoch,board,recorded,kept,unknown,prepared>>
Delayed == /\ phase = "live" /\ epoch = 2 /\ "Stale" \in Mutations
           /\ owner' = 1 /\ UNCHANGED <<epoch,phase,board,recorded,kept,unknown,prepared>>
Advance == Claim \/ Create \/ Confirm \/ Lost \/ Start \/ Reap \/ Prepare
           \/ Delete \/ Recover \/ Release
Next == Advance \/ Delayed \/ UNCHANGED vars
Spec == Init /\ [][Next]_vars /\ WF_vars(Advance)

Fenced == /\ kept /\ (unknown => phase = "blocked")
          /\ (phase = "idle" => (owner = 0 /\ board = 0 /\ recorded = 0))
          /\ (phase # "idle" => owner = epoch)
          /\ (phase \in {"ready","live"} => (board = 4 /\ recorded = 4))
          /\ (phase = "effect" => (prepared /\ recorded = board + 1))
          /\ (phase \in {"building","restore","prepared"} => board = recorded)
Settled == <>((phase = "idle" /\ epoch = 2) \/ phase = "blocked")
=====================================================================
