------------------------ MODULE PlacementBounds ------------------------
(*
One nonexclusive task needs one CPU. The simulator charges a two-thread
core on every selected node. Node 0 has alpha, 1 beta, 2 both, 3 neither.
The ordinary shape and --prefer are alternatives. An alpha*1 & beta*1
placement needs two distinct nodes. Seed 75003619 has only 0 and 2 free.
*)
EXTENDS Naturals, FiniteSets
CONSTANT Mutations
VARIABLES ordinary, preferred, maxNodes, free, metric, limit, used, chosen, done
request == <<ordinary, preferred, maxNodes, free, metric, limit, used>>
vars == <<request, chosen, done>>

\* Enumerate actual node sets independently of the observer's formula.
Plans(s) == CASE s = "!alpha" -> {{1}, {3}}
              [] s = "alpha*1" -> {{0}, {2}}
              [] s = "alpha*1&beta*1" -> {{0,1}, {0,2}, {1,2}}
Allowed(s) == {p \in Plans(s) : Cardinality(p) <= maxNodes}
Ready(s) == {p \in Allowed(s) : p \subseteq free}
Charge(p) == IF metric = "group" THEN used + 2 * Cardinality(p) ELSE 2
Fits(s) == {p \in Ready(s) : Charge(p) <= limit}

Init == /\ ordinary \in {"!alpha", "alpha*1", "alpha*1&beta*1"}
        /\ preferred \in {"alpha*1", "alpha*1&beta*1"}
        /\ maxNodes \in 1..2 /\ Allowed(ordinary) # {}
        /\ free \in SUBSET (0..3)
        /\ metric \in {"group", "perNode"}
        /\ limit \in 1..4
        /\ used \in (IF metric = "group" /\ limit >= 2 THEN {0,2} ELSE {0})
        /\ chosen = {} /\ done = FALSE

\* Try an affordable preference first. If the ordinary placement is
\* unavailable the preferred owner placement can explain a limit wait.
Candidates ==
    IF Fits(preferred) # {} THEN Fits(preferred)
    ELSE IF "SkipFallback" \in Mutations /\ Ready(preferred) # {} THEN Ready(preferred)
    ELSE IF Ready(ordinary) # {} THEN Ready(ordinary)
    ELSE Ready(preferred)
Schedule == /\ ~done /\ done' = TRUE
            /\ chosen' \in (IF Candidates = {} THEN {{}} ELSE Candidates)
            /\ UNCHANGED request
Next == Schedule \/ (done /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Schedule)

\* The observer has the request, not the scheduler's chosen placement.
Count(s) == CASE s = "!alpha" -> 0
              [] s = "alpha*1" -> 1
              [] s = "alpha*1&beta*1" -> 1 + 1
Max(x,y) == IF x >= y THEN x ELSE y
PreferredCount ==
    IF "OrdinaryOnly" \in Mutations
       \/ (Count(preferred) > maxNodes /\ "IgnoreCap" \notin Mutations)
    THEN 0 ELSE Count(preferred)
Tasks == IF "AddShapes" \in Mutations THEN Count(ordinary) + PreferredCount
         ELSE Max(Count(ordinary), PreferredCount)
Total == 2 * Max(1, Tasks)
Estimate == IF metric = "group" THEN used + Total
            ELSE IF "TotalPerNode" \in Mutations THEN Total ELSE 2

Waiting == done /\ chosen # {} /\ Charge(chosen) > limit
CoversWait == Waiting => Estimate > limit
Shapes == Allowed(ordinary) \cup Allowed(preferred)
CoversBoth == done => \A p \in Shapes : Charge(p) <= Estimate
Attainable == done => Estimate \in {Charge(p) : p \in Shapes}
TryOrdinary == done /\ Fits(ordinary) # {} => chosen # {} /\ Charge(chosen) <= limit
Progress == <>done
Seed == metric = "group" /\ limit = 3 /\ used = 0 /\ maxNodes = 2
        /\ ordinary = "!alpha" /\ preferred = "alpha*1&beta*1" /\ free = {0,2}
NoSeed == ~(Seed /\ Waiting /\ chosen = {0,2})
=======================================================================
