--------------------------- MODULE CancelRelay ---------------------------
(* Two non-root nodes in a chain. A copy can be slow, lost or duplicated.
   Recovery restores the durable owner decision, never the opening.
   An acknowledgement means that termination was ordered. Only the separate
   completion report returns the node's resources. *)
EXTENDS Naturals
CONSTANT Mutations
Nodes == {1, 2}
VARIABLES durable, armed, linked, offered, pending, relayed, ordered, direct,
          reported, released, expired, lost, crashed, invalid, duplicate
vars == <<durable, armed, linked, offered, pending, relayed, ordered, direct,
          reported, released, expired, lost, crashed, invalid, duplicate>>

Init == /\ durable = FALSE /\ armed = Nodes /\ linked = Nodes
        /\ offered = {} /\ pending = {} /\ relayed = {}
        /\ ordered = {} /\ direct = {} /\ reported = {} /\ released = {}
        /\ expired = FALSE /\ lost = FALSE /\ crashed = FALSE
        /\ invalid = FALSE /\ duplicate = FALSE

Commit == /\ ~durable /\ durable' = TRUE
          /\ offered' = IF armed = Nodes /\ linked = Nodes THEN {1} ELSE {}
          /\ pending' = linked
          /\ expired' = (armed # Nodes \/ linked # Nodes)
          /\ UNCHANGED <<armed,linked,relayed,ordered,direct,reported,released,
                         lost,crashed,invalid,duplicate>>

(* A recipient can open only its own, still current, one-use slot. *)
Forward(n) ==
    /\ n \in linked \cap offered \cap armed
    /\ relayed' = relayed \cup {n} /\ ordered' = ordered \cup {n}
    /\ offered' = offered \cup (IF n = 1 THEN {2} ELSE {})
    /\ armed' = IF "Replay" \in Mutations THEN armed ELSE armed \ {n}
    /\ invalid' = (invalid \/ ~durable \/ (lost /\ n = 2))
    /\ duplicate' = (duplicate \/ n \in relayed)
    /\ UNCHANGED <<durable,linked,pending,direct,reported,released,expired,lost,crashed>>

(* A client is not a cancellation authority. A proof for another attempt
   cannot work even when the client reached the real tunnel. *)
BadPacket ==
    /\ 2 \in linked \cap armed
    /\ ("Forged" \in Mutations \/ ("WrongRun" \in Mutations /\ 2 \in offered))
    /\ invalid' = TRUE /\ ordered' = ordered \cup {2}
    /\ UNCHANGED <<durable,armed,linked,offered,pending,relayed,direct,
                   reported,released,expired,lost,crashed,duplicate>>

Ack(n) == /\ n \in linked \cap pending \cap relayed
          /\ pending' = pending \ {n}
          /\ released' = IF "Release" \in Mutations THEN released \cup {n} ELSE released
          /\ UNCHANGED <<durable,armed,linked,offered,relayed,ordered,direct,
                         reported,expired,lost,crashed,invalid,duplicate>>

Expire == /\ durable /\ ~expired /\ expired' = TRUE
          /\ UNCHANGED <<durable,armed,linked,offered,pending,relayed,ordered,direct,
                         reported,released,lost,crashed,invalid,duplicate>>

Retry == /\ durable /\ expired /\ "NoRetry" \notin Mutations
         /\ \E n \in linked \cap pending :
             /\ pending' = pending \ {n} /\ armed' = armed \ {n}
             /\ direct' = direct \cup {n} /\ ordered' = ordered \cup {n}
         /\ UNCHANGED <<durable,linked,offered,relayed,reported,released,expired,
                        lost,crashed,invalid,duplicate>>

Disconnect == /\ ~lost /\ 2 \in linked /\ lost' = TRUE
              /\ linked' = linked \ {2} /\ pending' = pending \ {2}
              /\ armed' = IF "Keep" \in Mutations THEN armed ELSE armed \ {2}
              /\ UNCHANGED <<durable,offered,relayed,ordered,direct,reported,
                             released,expired,crashed,invalid,duplicate>>

Crash == /\ durable /\ ~crashed /\ crashed' = TRUE
         /\ linked' = {} /\ pending' = {} /\ armed' = {}
         /\ UNCHANGED <<durable,offered,relayed,ordered,direct,reported,released,
                        expired,lost,invalid,duplicate>>

Reconnect ==
    /\ \E n \in Nodes \ linked :
        /\ linked' = linked \cup {n}
        /\ LET retry == IF durable /\ n \notin reported /\ "NoReconcile" \notin Mutations
                        THEN {n} ELSE {}
           IN /\ direct' = direct \cup retry /\ ordered' = ordered \cup retry
    /\ UNCHANGED <<durable,armed,offered,pending,relayed,reported,released,
                   expired,lost,crashed,invalid,duplicate>>

Report == /\ \E n \in (ordered \cap linked) \ reported :
              /\ reported' = reported \cup {n} /\ released' = released \cup {n}
              /\ pending' = pending \ {n} /\ armed' = armed \ {n}
          /\ UNCHANGED <<durable,linked,offered,relayed,ordered,direct,expired,
                         lost,crashed,invalid,duplicate>>

Next == Commit \/ BadPacket \/ Disconnect \/ Crash \/ Reconnect \/ Report
        \/ Expire \/ Retry \/ (\E n \in Nodes : Forward(n) \/ Ack(n))
        \/ UNCHANGED vars

Spec == Init /\ [][Next]_vars /\ WF_vars(Commit) /\ WF_vars(Expire)
        /\ WF_vars(Retry) /\ WF_vars(Reconnect) /\ WF_vars(Report)

Authorized == ~invalid /\ (ordered # {} => durable)
Once == ~duplicate
Reported == released \subseteq reported
Progress == <>(released = Nodes)
NoTwoHops == ~(relayed = Nodes /\ direct = {} /\ released = Nodes)
NoRepair == ~(1 \in relayed /\ 2 \in direct /\ 2 \notin relayed /\ released = Nodes)
NoRecovery == ~(crashed /\ direct = Nodes /\ released = Nodes)
=============================================================================
