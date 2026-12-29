---------------------------- MODULE Pairing ----------------------------
(* Two eligible shares under identical site placement policy. The second
   device has the complementary workload but may have no room. A restart
   invalidates pressure while retaining completed measurements. *)
EXTENDS Naturals
CONSTANT Mutations
VARIABLES enabled, sameUser, room, trained, history, epoch, current, fresh, choice
vars == <<enabled, sameUser, room, trained, history, epoch, current, fresh, choice>>
Init ==
    /\ enabled \in BOOLEAN /\ sameUser \in BOOLEAN /\ room \in BOOLEAN
    /\ trained = FALSE /\ history = FALSE /\ epoch = 0
    /\ current = FALSE /\ fresh = FALSE /\ choice = 0
Learn ==
    /\ choice = 0 /\ enabled /\ ~trained /\ epoch = 0
    /\ trained' = TRUE /\ history' = TRUE
    /\ UNCHANGED <<enabled, sameUser, room, epoch, current, fresh, choice>>
Receive ==
    /\ choice = 0 /\ enabled
    /\ \E sent \in 0..epoch :
        /\ fresh' = (sent = epoch \/ fresh)
        /\ current' = (sent = epoch \/ current \/ "Stale" \in Mutations)
    /\ UNCHANGED <<enabled, sameUser, room, trained, history, epoch, choice>>
Expire ==
    /\ choice = 0 /\ current
    /\ current' = FALSE /\ fresh' = FALSE
    /\ UNCHANGED <<enabled, sameUser, room, trained, history, epoch, choice>>
Restart ==
    /\ choice = 0 /\ epoch = 0
    /\ epoch' = 1 /\ current' = FALSE /\ fresh' = FALSE
    /\ history' = (history /\ "Forget" \notin Mutations)
    /\ UNCHANGED <<enabled, sameUser, room, trained, choice>>
Choose ==
    /\ choice = 0
    /\ choice' = IF enabled /\ history /\ current
                    /\ (sameUser \/ "Cross" \in Mutations)
                    /\ (room \/ "Over" \in Mutations)
                 THEN 2 ELSE 1
    /\ UNCHANGED <<enabled, sameUser, room, trained, history, epoch, current, fresh>>
Next == Learn \/ Receive \/ Expire \/ Restart \/ Choose \/ (choice # 0 /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Choose)
Eligible == choice = 2 => room /\ sameUser /\ enabled /\ fresh /\ trained
Retained == history = trained
Current == current = fresh
Best == choice # 0 /\ room /\ sameUser /\ enabled /\ fresh /\ trained => choice = 2
Progress == <>(choice # 0)
NoReplay == ~(choice = 2 /\ epoch = 1)
=========================================================================
