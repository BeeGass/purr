--------------------------- MODULE LaunchRelay ---------------------------
(* One destination. Only its controller may authorize a launch. Delivery
   from a relay can be corrupt, delayed or absent. The direct retry is
   ordered with cancel on the controller link. A disconnect discards the
   invitation and a reconnect reconciles what is already running. *)
EXTENDS Naturals
CONSTANT Mutations
VARIABLES link, auth, canceled, launches, invalid, direct, lost
vars == <<link,auth,canceled,launches,invalid,direct,lost>>
Init == /\ link = TRUE /\ auth = "new" /\ canceled = FALSE
        /\ launches = 0 /\ invalid = FALSE /\ direct = FALSE /\ lost = FALSE
Invite == /\ link /\ auth = "new" /\ ~canceled /\ launches = 0
          /\ auth' = "waiting"
          /\ UNCHANGED <<link,canceled,launches,invalid,direct,lost>>
Peer == /\ launches < 2
        /\ (auth = "waiting" \/ ("Duplicate" \in Mutations /\ auth = "used"))
        /\ \E valid \in BOOLEAN :
              /\ valid \/ "Corrupt" \in Mutations
              /\ invalid' = (invalid \/ ~valid \/ canceled \/ ~link)
        /\ launches' = launches + 1 /\ auth' = "used"
        /\ UNCHANGED <<link,canceled,direct,lost>>
Timeout == /\ auth = "waiting" /\ auth' = "retry"
           /\ UNCHANGED <<link,canceled,launches,invalid,direct,lost>>
Full == /\ link /\ auth = "retry" /\ ~canceled
        /\ launches' = launches + 1 /\ direct' = TRUE /\ auth' = "used"
        /\ UNCHANGED <<link,canceled,invalid,lost>>
Cancel == /\ link /\ ~canceled /\ canceled' = TRUE
          /\ auth' = IF "Keep" \in Mutations THEN auth ELSE "closed"
          /\ UNCHANGED <<link,launches,invalid,direct,lost>>
Disconnect == /\ link /\ ~lost /\ lost' = TRUE /\ link' = FALSE
              /\ auth' = IF "Lost" \in Mutations THEN auth ELSE "closed"
              /\ UNCHANGED <<canceled,launches,invalid,direct>>
Reconnect == /\ ~link /\ link' = TRUE
             /\ auth' = IF canceled \/ launches > 0 THEN "closed" ELSE "retry"
             /\ UNCHANGED <<canceled,launches,invalid,direct,lost>>
Done == canceled \/ launches > 0
Next == Invite \/ Peer \/ Timeout \/ Full \/ Cancel \/ Disconnect \/ Reconnect
        \/ (Done /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Invite) /\ WF_vars(Timeout)
        /\ WF_vars(Full) /\ WF_vars(Reconnect)
Once == launches <= 1
Authorized == ~invalid
Progress == <>Done
NoRecovery == ~(direct /\ lost /\ launches = 1 /\ link)
=============================================================================
