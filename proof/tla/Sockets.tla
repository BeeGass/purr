--------------------------- MODULE Sockets ---------------------------
(*
Two packages, one rank and one whole GPU per package. Registration is
immutable during a grant, but a reconnect before admission may withdraw or
replace its evidence. A narrower step is checked after a grant.
*)
EXTENDS Naturals, FiniteSets
CONSTANT Mutations
VARIABLES stage, map, free, known, fenced, rejoined, granted, allowed, bound, visible
vars == <<stage,map,free,known,fenced,rejoined,granted,allowed,bound,visible>>
Packages == {0,1}
Cores == 0..3
CPUs(p) == {2*p,2*p+1}
GPU(p) == {d \in Packages : map[d] = p}
Nothing == [p \in Packages |-> {}]
Done == stage \in {"run","denied"}
Init == /\ stage="queue" /\ map \in [Packages -> Packages]
        /\ known \in BOOLEAN /\ fenced \in BOOLEAN /\ free \in SUBSET Cores
        /\ rejoined=FALSE /\ granted={} /\ allowed={}
        /\ bound=Nothing /\ visible=Nothing
Reconnect == /\ stage="queue" /\ ~rejoined /\ rejoined'=TRUE
             /\ map' \in [Packages -> Packages] /\ known' \in BOOLEAN
             /\ UNCHANGED <<stage,free,fenced,granted,allowed,bound,visible>>
Feasible == /\ (known \/ "Missing" \in Mutations)
            /\ (fenced \/ "Fence" \in Mutations)
            /\ \A p \in Packages : /\ (GPU(p) # {} \/ "Count" \in Mutations)
                                      /\ (CPUs(p) \cap free # {} \/ "Busy" \in Mutations)
Grant == /\ stage="queue" /\ stage'=IF Feasible THEN "grant" ELSE "denied"
         /\ granted'=IF ~Feasible THEN {} ELSE
            IF "Busy" \in Mutations THEN Cores ELSE free
         /\ UNCHANGED <<map,free,known,fenced,rejoined,allowed,bound,visible>>
Step == /\ stage="grant" /\ allowed' \in SUBSET granted /\ stage'="step"
        /\ UNCHANGED <<map,free,known,fenced,rejoined,granted,bound,visible>>
Room == IF "Widen" \in Mutations THEN granted ELSE allowed
CanBind == \A p \in Packages : CPUs(p) \cap Room # {}
Place == /\ stage="step" /\ stage'=IF CanBind THEN "run" ELSE "denied"
         /\ bound'=IF CanBind THEN [p \in Packages |->
               CPUs(IF "Cap" \in Mutations THEN 0 ELSE p) \cap Room] ELSE Nothing
         /\ visible'=IF CanBind THEN [p \in Packages |->
               IF "Remote" \in Mutations THEN Packages ELSE GPU(p)] ELSE Nothing
         /\ UNCHANGED <<map,free,known,fenced,rejoined,granted,allowed>>
Next == Reconnect \/ Grant \/ Step \/ Place \/ (Done /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Grant) /\ WF_vars(Step) /\ WF_vars(Place)
Verified == stage="grant" => known /\ fenced
PerSocket == stage="grant" => \A p \in Packages : Cardinality(GPU(p))=1
Ownership == granted \subseteq free
Permitted == stage="run" => \A p \in Packages : bound[p] \subseteq allowed
Capped == stage="run" => \A p \in Packages : bound[p] # {} /\ bound[p] \subseteq CPUs(p)
Local == stage="run" => \A p \in Packages : visible[p]=GPU(p) /\ Cardinality(visible[p])=1
Progress == <>Done
NoNarrowed == ~(stage="run" /\ rejoined /\ Cardinality(allowed)<Cardinality(granted))
=====================================================================
