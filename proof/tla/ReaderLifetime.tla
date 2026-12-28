------------------------ MODULE ReaderLifetime ------------------------
(*
The controller holds a connection after one question. Only the worker
that removes its payload can start it. A disconnected connection ID
cannot be reused. Skipped queue positions contain no snapshot. Shutdown
joins active workers but abandons unclaimed work. No I/O time bound.
*)
EXTENDS Naturals, FiniteSets
CONSTANT Mutations
Clients == 1..3
VARIABLES slots, queued, busy, gone, closed, bad, finished
vars == <<slots, queued, busy, gone, closed, bad, finished>>
Init == /\ slots = Clients /\ queued = Clients
        /\ busy = {} /\ gone = {} /\ closed = FALSE
        /\ bad = FALSE /\ finished = {}
Disconnect(i) ==
  /\ i \notin gone
  /\ gone' = gone \cup {i}
  /\ queued' = IF "Keep" \in Mutations THEN queued ELSE queued \ {i}
  /\ UNCHANGED <<slots,busy,closed,bad,finished>>
Take(i) ==
  /\ i \in slots /\ Cardinality(busy) < 2
  /\ ~closed \/ "Drain" \in Mutations
  /\ LET claimed == i \in queued \/ "Ignore" \in Mutations
     IN /\ slots' = slots \ {i} /\ queued' = queued \ {i}
        /\ busy' = IF claimed THEN busy \cup {i} ELSE busy
        /\ bad' = (bad \/ closed \/ (claimed /\ i \in gone))
  /\ UNCHANGED <<gone,closed,finished>>
Finish(i) ==
  /\ i \in busy
  /\ busy' = busy \ {i} /\ finished' = finished \cup {i}
  /\ UNCHANGED <<slots,queued,gone,closed,bad>>
Stop == /\ ~closed /\ closed' = TRUE
        /\ queued' = IF "Leak" \in Mutations THEN queued ELSE {}
        /\ UNCHANGED <<slots,busy,gone,bad,finished>>
Done == busy = {} /\ (closed \/ slots = {})
Next == Stop \/ (\E i \in Clients : Disconnect(i) \/ Take(i) \/ Finish(i))
        \/ (Done /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ \A i \in Clients : WF_vars(Take(i)) /\ WF_vars(Finish(i))
Detached == queued \cap gone = {}
Released == closed => queued = {}
LiveClaim == ~bad
Distinct == /\ queued \subseteq slots /\ busy \cap slots = {}
            /\ finished \cap busy = {} /\ Cardinality(busy) <= 2
Served == Done => closed \/ finished \cup gone = Clients
Quiescent == <>Done
NoOverlap == ~(closed /\ busy # {} /\ gone \cap busy # {})
========================================================================
