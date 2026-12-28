---------------------------- MODULE Lending ----------------------------
(*
One GPU during an interval with a fixed measured memory budget. Counts
are in shards. This model only covers the borrowed part of guest admission.
A release request does not free memory. A newer measurement invalidates
the offer until it is available. The finite number of guests is bounded by
Parts. Holding one shard per claimant allows any interleaving of returns.
*)
EXTENDS Naturals
CONSTANTS Total, Parts, Free, Mutations
ASSUME /\ Total >= Parts /\ Parts > 0 /\ Free <= Total

VARIABLES held, retiring, mode, phase, returned
vars == <<held, retiring, mode, phase, returned>>

Cost(n) == (n * Total) \div Parts
Limit == IF "Round" \in Mutations
         THEN Free \div (Total \div Parts)
         ELSE ((Free + 1) * Parts - 1) \div Total

Init == /\ held = 0 /\ retiring = 0 /\ mode = "open"
        /\ phase = "first" /\ returned = FALSE

Used == IF "Early" \in Mutations THEN held - retiring ELSE held
Allowed == mode = "open" \/ "Stale" \in Mutations

Admit == /\ Allowed /\ Used < Limit /\ held < 2 * Parts
         /\ held' = held + 1
         /\ UNCHANGED <<retiring, mode, phase, returned>>
Ask == /\ retiring < held /\ retiring' = retiring + 1
       /\ UNCHANGED <<held, mode, phase, returned>>
Finish == /\ retiring > 0 /\ retiring' = retiring - 1
          /\ held' = held - 1 /\ returned' = TRUE
          /\ UNCHANGED <<mode, phase>>
Invalidate == /\ mode = "open" /\ phase = "first"
              /\ mode' = "unknown" /\ phase' = "refresh"
              /\ UNCHANGED <<held, retiring, returned>>
Refresh == /\ mode = "unknown"
           /\ mode' = "open" /\ phase' = "again"
           /\ UNCHANGED <<held, retiring, returned>>
Close == /\ mode # "closed" /\ mode' = "closed"
         /\ UNCHANGED <<held, retiring, phase, returned>>

Next == Admit \/ Ask \/ Finish \/ Invalidate \/ Refresh \/ Close
        \/ (mode = "closed" /\ held = 0 /\ UNCHANGED vars)

Spec == Init /\ [][Next]_vars /\ WF_vars(Close) /\ WF_vars(Ask) /\ WF_vars(Finish)
Billed == retiring <= held /\ held <= Parts /\ Cost(held) <= Free
Fresh == [][held' > held => mode = "open"]_vars
Empties == <>(mode = "closed" /\ held = 0)
\* A counterexample must include a return, a refresh and a fully utilised offer.
NoReuse == ~(phase = "again" /\ held = Limit /\ returned)
=============================================================================
