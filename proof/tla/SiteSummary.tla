----------------------------- MODULE SiteSummary -----------------------------
(*
There is always one eligible strict estimate at home. A second site's
advertised warm data can disappear at any point. A pull can arrive late,
including after a local reload invalidates the original authentication
challenge. Admission and durable settlement are modeled in Federation.tla.
Here we check the handoff to that model and destination revalidation.
*)
EXTENDS Naturals
CONSTANTS Mutations
VARIABLES clock, epoch, connected, data, wire, cache, pin, first, accepted,
          expiredUsed, guessed, invalidAdmission
world == <<clock, epoch, connected, data>>
route == <<pin, first, accepted, expiredUsed, guessed, invalidAdmission>>
vars == <<world, wire, cache, route>>
Empty == [known |-> FALSE, stamp |-> 0, generation |-> 0, warm |-> FALSE]
Fresh(s) == s.known /\ clock < s.stamp + 2
Strict(site) == site = "home" \/ (site = "peer" /\ connected /\ data)

Init == /\ clock = 0 /\ epoch = 0 /\ connected = TRUE /\ data = TRUE
        /\ wire = Empty /\ cache = Empty /\ pin = "none" /\ first = "none"
        /\ accepted = FALSE /\ expiredUsed = FALSE /\ guessed = FALSE
        /\ invalidAdmission = FALSE

Pull == /\ connected /\ ~wire.known
        /\ wire' = [known |-> TRUE, stamp |-> clock, generation |-> epoch, warm |-> data]
        /\ UNCHANGED <<world, cache, route>>
Receive == /\ wire.known /\ wire' = Empty
           /\ cache' = IF Fresh(wire) /\ (wire.generation = epoch \/ "Replay" \in Mutations)
                        THEN wire ELSE cache
           /\ UNCHANGED <<world, route>>
Reload == /\ epoch = 0 /\ epoch' = 1 /\ cache' = Empty
          /\ UNCHANGED <<clock, connected, data, wire, route>>
Tick == /\ clock < 3 /\ clock' = clock + 1
        /\ UNCHANGED <<epoch, connected, data, wire, cache, route>>
Evict == /\ data /\ data' = FALSE /\ UNCHANGED <<clock, epoch, connected, wire, cache, route>>
Break == /\ connected /\ connected' = FALSE
         /\ pin' = IF pin = "peer" /\ "Failover" \in Mutations THEN "home" ELSE pin
         /\ UNCHANGED <<clock, epoch, data, wire, cache, first, accepted, expiredUsed, guessed, invalidAdmission>>

Choose == /\ pin = "none"
          /\ LET hinted == cache.warm /\ (Fresh(cache) \/ "Stale" \in Mutations)
                 preferred == hinted /\ (Strict("peer") \/ "Guess" \in Mutations)
             IN /\ pin' = IF preferred THEN "peer" ELSE "home"
                /\ first' = pin'
                /\ expiredUsed' = (hinted /\ ~Fresh(cache))
                /\ guessed' = ~Strict(pin')
          /\ UNCHANGED <<world, wire, cache, accepted, invalidAdmission>>
Admit == /\ pin # "none" /\ ~accepted
         /\ (Strict(pin) \/ "Skip" \in Mutations)
         /\ accepted' = TRUE /\ invalidAdmission' = ~Strict(pin)
         /\ UNCHANGED <<world, wire, cache, pin, first, expiredUsed, guessed>>

Next == Pull \/ Receive \/ Reload \/ Tick \/ Evict \/ Break \/ Choose \/ Admit
        \/ (pin # "none" /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Choose)

Current == cache.known => cache.generation = epoch
AgeBound == ~expiredUsed
StrictEstimate == ~guessed
Recheck == ~invalidAdmission
Immutable == pin = first
Progress == <>(pin # "none")
===============================================================================
