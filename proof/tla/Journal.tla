--------------------------- MODULE Journal ---------------------------
(*
Sparse projections of the same write-ahead log positions used by the
controller. One subscriber persists its cursor. The feed retains three
visible events. A crash can discard one outstanding transaction.
*)
EXTENDS Naturals, FiniteSets
CONSTANT Mutations
VARIABLES prepared, disk, seen, crash, history, skipped, leak
vars == <<prepared, disk, seen, crash, history, skipped, leak>>
Limit == 6
Visible == {1, 2, 4, 5, 6}
Mine == {1, 4, 6}
Journal(n) == {p \in Visible : p <= n}
Retained(n) == {p \in Journal(n) : Cardinality({q \in Journal(n) : q > p}) < 3}
Floor(n) == CHOOSE p \in 0..n :
  /\ \A q \in Journal(n) \ Retained(n) : q <= p
  /\ p = 0 \/ p \in Journal(n) \ Retained(n)
Through == IF "Early" \in Mutations THEN prepared ELSE disk
Available == IF crash /\ "Volatile" \in Mutations THEN {} ELSE Retained(Through)

Init == /\ prepared = 0 /\ disk = 0 /\ seen = 0 /\ crash = FALSE
        /\ history = {} /\ skipped = {} /\ leak = FALSE
Append == /\ prepared = disk /\ prepared < Limit /\ prepared' = prepared + 1
          /\ UNCHANGED <<disk, seen, crash, history, skipped, leak>>
Commit == /\ prepared > disk /\ disk' = prepared
          /\ UNCHANGED <<prepared, seen, crash, history, skipped, leak>>
Restart == /\ ~crash /\ crash' = TRUE /\ prepared' = disk
           /\ UNCHANGED <<disk, seen, history, skipped, leak>>
Read ==
  /\ Through > seen
  /\ LET allowed == IF "Unfiltered" \in Mutations THEN Visible ELSE Mine
         sent == {p \in Available \cap allowed : p > seen}
         gone == {p \in Mine : p > seen /\ p <= Floor(Through)}
     IN /\ history' = history \cup sent
        /\ skipped' = IF "Silent" \in Mutations THEN skipped ELSE skipped \cup gone
        /\ leak' = (leak \/ ~(sent \subseteq Mine))
  /\ seen' = Through
  /\ UNCHANGED <<prepared, disk, crash>>
Done == disk = Limit /\ seen = Limit
Next == Append \/ Commit \/ Restart \/ Read \/ (Done /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Append) /\ WF_vars(Commit) /\ WF_vars(Read)
Durable == seen <= disk
Scoped == ~leak
Complete == history \cup skipped = Journal(seen) \cap Mine
Disjoint == history \cap skipped = {}
CatchesUp == <>Done
NoReplay == ~(Done /\ crash /\ history = Mine)
=====================================================================
