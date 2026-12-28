--------------------------- MODULE Fanout ---------------------------
(* A verified root, two children, one grandchild. A peer may decline to
   relay. A corrupt transmission cannot be published. One final rescan
   and direct repairs precede the launch barrier. *)
EXTENDS Naturals
CONSTANT Mutations
Nodes == 0..3
VARIABLES hit, valid, reported, stage, damaged, failed, executed
vars == <<hit,valid,reported,stage,damaged,failed,executed>>
Init == /\ hit = {0} /\ valid = hit /\ reported = {}
        /\ stage = "tree" /\ damaged = FALSE /\ failed = FALSE /\ executed = FALSE
Send == /\ stage = "tree" /\ ~failed
        /\ \E n \in Nodes \ hit :
            /\ ((n-1) \div 2) \in valid
            /\ hit' = hit \cup {n}
            /\ valid' = valid \cup {n}
        /\ UNCHANGED <<reported,stage,damaged,failed,executed>>
Corrupt == /\ stage = "tree" /\ ~damaged /\ damaged' = TRUE
           /\ \E n \in Nodes \ hit : hit' = hit \cup {n}
           /\ UNCHANGED <<valid,reported,stage,failed,executed>>
Fail == /\ stage = "tree" /\ ~failed /\ failed' = TRUE
        /\ UNCHANGED <<hit,valid,reported,stage,damaged,executed>>
Inspect == /\ stage = "tree" /\ stage' = "repair"
           /\ reported' = IF "Trust" \in Mutations THEN hit ELSE valid
           /\ UNCHANGED <<hit,valid,damaged,failed,executed>>
Repair == /\ stage = "repair"
          /\ \E n \in Nodes \ reported :
                /\ hit' = hit \cup {n}
                /\ valid' = valid \cup {n}
                /\ reported' = reported \cup {n}
          /\ UNCHANGED <<stage,damaged,failed,executed>>
Launch == /\ stage = "repair" /\ (reported = Nodes \/ "Partial" \in Mutations)
          /\ stage' = "done" /\ executed' = TRUE
          /\ UNCHANGED <<hit,valid,reported,damaged,failed>>
Next == Send \/ Corrupt \/ Fail \/ Inspect \/ Repair \/ Launch
        \/ (executed /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Inspect) /\ WF_vars(Repair) /\ WF_vars(Launch)
OnlyValid == reported \subseteq valid
Barrier == executed => valid = Nodes
Progress == <>executed
NoSuccess == ~(executed /\ damaged /\ failed)
=============================================================================
