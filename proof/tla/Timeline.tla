---------------------------- MODULE Timeline ----------------------------
(*
One slot, two policies, three admitted jobs and a recorded drain. The
factual owner A released at 4. In the fast policy it starts at 4, after B
and its dependent C. Fair clocks reach the end of the comparison window.
*)
EXTENDS Naturals, FiniteSets
CONSTANT Mutations
VARIABLES fast, now, live, started, ended, charged, occupied
vars == <<fast,now,live,started,ended,charged,occupied>>
Jobs == {"A","B","C"}
None == "none"
Duration(j) == IF j = "A" THEN 4 ELSE 1
Open(t) == t < 1 \/ t >= 3
Ready(j) == /\ j \notin DOMAIN started
            /\ (j # "C" \/ "B" \in DOMAIN ended \/ "Dependency" \in Mutations)
Queue == {j \in Jobs : Ready(j)}
First == IF ~fast /\ "A" \in Queue THEN "A" ELSE
         IF "C" \in Queue /\ "Dependency" \in Mutations THEN "C" ELSE
         IF "B" \in Queue THEN "B" ELSE IF "C" \in Queue THEN "C" ELSE "A"
CanStart == live = None /\ Queue # {} /\ (Open(now) \/ "Drain" \in Mutations)
Complete == IF live = None THEN FALSE
            ELSE now = started[live] + Duration(live)
                 \/ ("Factual" \in Mutations /\ live = "A" /\ now = 4)
Add(map,j,t) == [i \in DOMAIN map \cup {j} |-> IF i = j THEN t ELSE map[i]]

Init == /\ fast \in BOOLEAN /\ now = 0 /\ live = None
        /\ started = [i \in {} |-> 0] /\ ended = started
        /\ charged = 0 /\ occupied = 0

Start == /\ CanStart
         /\ live' = First
         /\ started' = Add(started,First,now)
         /\ UNCHANGED <<fast,now,ended,charged,occupied>>

Release == /\ Complete
           /\ ended' = Add(ended,live,now) /\ live' = None
           /\ charged' = charged + IF "Twice" \in Mutations THEN 2 ELSE 1
           /\ UNCHANGED <<fast,now,started,occupied>>

Tick == /\ ~Complete /\ ~CanStart /\ now < 8
        /\ now' = now + 1
        /\ occupied' = occupied + IF live # None \/ "Idle" \in Mutations THEN 1 ELSE 0
        /\ UNCHANGED <<fast,live,started,ended,charged>>

Stop == now = 8 /\ ~Complete /\ ~CanStart
Next == Start \/ Release \/ Tick \/ (Stop /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Start) /\ WF_vars(Release) /\ WF_vars(Tick)
Count == charged = Cardinality(DOMAIN ended)
Durations == \A j \in DOMAIN ended : ended[j] = started[j] + Duration(j)
Availability == \A j \in DOMAIN started : Open(started[j])
Dependency == "C" \in DOMAIN started =>
              ("B" \in DOMAIN ended /\ ended["B"] <= started["C"])
Used(j) == IF j \notin DOMAIN started THEN 0 ELSE
           (IF j \in DOMAIN ended THEN ended[j] ELSE now) - started[j]
Integrated == occupied = Used("A") + Used("B") + Used("C")
Done == <>(Stop /\ DOMAIN ended = Jobs)
NoShift == ~(fast /\ Stop /\ started["A"] = 4 /\ ended["A"] = 8)
========================================================================
