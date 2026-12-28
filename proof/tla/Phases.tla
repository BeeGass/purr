---------------------------- MODULE Phases ----------------------------
(*
The controller records its own successful schedule, then accepts at most one
report from each of two active ranks. One free slot after scheduling forces
an omission in the first attempt. The second has room for both ranks.
A duplicate, a stale report and a replay can each intervene once. The first
attempt is archived and requeued, the second completes. Late reports are
acknowledged outside this model. No clock readings influence the transitions.
*)
EXTENDS Naturals, Sequences
CONSTANT Mutations
VARIABLES run, enabled, active, kept, disk, lost, archive, done, stale, dup, replay
vars == <<run, enabled, active, kept, disk, lost, archive, done, stale, dup, replay>>
Ranks == {0,1}
Capacity == IF run = 0 THEN 2 ELSE 3
Begin(n) == IF enabled THEN << <<n, 2>> >> ELSE << >>
Init == /\ enabled \in BOOLEAN /\ run = 0 /\ active = Ranks
        /\ kept = Begin(0) /\ disk = kept /\ lost = 0 /\ archive = << >>
        /\ done = FALSE /\ stale = FALSE /\ dup = FALSE /\ replay = FALSE

Take(n,r,allowed) ==
    LET capture == allowed /\ (enabled \/ "Disabled" \in Mutations)
        fits == Len(kept) < Capacity \/ "Overflow" \in Mutations
    IN /\ kept' = IF capture /\ fits THEN Append(kept, <<n,r>>) ELSE kept
       /\ disk' = kept'
       /\ lost' = IF capture /\ ~fits THEN lost + 1 ELSE lost

Report(r) ==
    /\ r \in active /\ active' = active \ {r}
    /\ Take(run,r,TRUE)
    /\ UNCHANGED <<run, enabled, archive, done, stale, dup, replay>>

Duplicate(r) ==
    /\ ~done /\ ~dup /\ r \in Ranks \ active /\ dup' = TRUE
    /\ Take(run,r,"Duplicate" \in Mutations)
    /\ UNCHANGED <<run, enabled, active, archive, done, stale, replay>>

Old ==
    /\ ~done /\ run = 1 /\ ~stale /\ stale' = TRUE
    /\ Take(0,1,"Stale" \in Mutations)
    /\ UNCHANGED <<run, enabled, active, archive, done, dup, replay>>

Restart ==
    /\ ~done /\ ~replay /\ replay' = TRUE
    /\ kept' = IF "Restart" \in Mutations THEN << >> ELSE disk
    /\ UNCHANGED <<run, enabled, active, disk, lost, archive, done, stale, dup>>

Close ==
    /\ ~done /\ active = {}
    /\ archive' = Append(archive, <<kept,lost>>)
    /\ IF run = 0
       THEN /\ run' = 1 /\ active' = Ranks /\ done' = FALSE
            /\ kept' = IF "Carry" \in Mutations THEN kept ELSE Begin(1)
            /\ disk' = kept' /\ lost' = 0
       ELSE /\ done' = TRUE /\ UNCHANGED <<run, active, kept, disk, lost>>
    /\ UNCHANGED <<enabled, stale, dup, replay>>

Progress == (\E r \in Ranks: Report(r)) \/ Close
Next == Progress \/ Old \/ Restart \/ (\E r \in Ranks: Duplicate(r)) \/
        (done /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Progress)

Bounded == Len(kept) <= Capacity
Current == \A i \in DOMAIN kept: kept[i][1] = run
Private == enabled \/ (kept = << >> /\ lost = 0)
Recovered == kept = disk
Unique == \A i,j \in DOMAIN kept: i # j => kept[i] # kept[j]
Counted == enabled => Len(kept) + lost = (IF active = Ranks THEN 1 ELSE
                                          IF active = {} THEN 3 ELSE 2)
Archived == \A i \in DOMAIN archive:
                /\ archive[i][2] = (IF enabled /\ i = 1 THEN 1 ELSE 0)
                /\ \A j \in DOMAIN archive[i][1]: archive[i][1][j][1] = i-1
Terminates == <>done
NoRecovery == ~(done /\ enabled /\ Len(archive) = 2 /\ stale /\ dup /\ replay)
=======================================================================
