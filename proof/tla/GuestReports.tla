------------------------- MODULE GuestReports -------------------------
(*
One yielding batch job, three independent terminal reports. Rank 0's
script exited naturally. Rank 1 acknowledged the order to yield. Rank 2
either acknowledged it or failed independently. Preserve the delivery
order in the state so TLC explores all six permutations. The required
outcome comes from the original reports, never from the folded state.
*)
EXTENDS Naturals, Sequences
CONSTANT Mutations
VARIABLES peer, exitCode, order, remembered, result
vars == <<peer, exitCode, order, remembered, result>>
Ranks == {0,1,2}
Failures == {"TimeLimit", "OutOfMemory", "ShardLimit", "BadJob"}
Init == /\ peer \in Failures \cup {"Yielded"} /\ exitCode \in {0,2}
        /\ order = <<>> /\ remembered = "Ended" /\ result = "waiting"
Heard == {order[i] : i \in DOMAIN order}
Report(r) == CASE r = 0 -> "Ended" [] r = 1 -> "Yielded" [] r = 2 -> peer

\* A script exit supersedes an acknowledgement. After that exit an
\* acknowledgement is late, but a peer's own failure still counts.
Fold(r) ==
    LET fresh == remembered = "Ended" /\ ~(0 \in Heard /\ Report(r) = "Yielded")
        ack == remembered = "Yielded"
        ownFailure == Report(r) \in Failures /\ "StickyYield" \notin Mutations
    IN IF fresh \/ (ack /\ (r = 0 \/ ownFailure)) THEN Report(r) ELSE remembered
Receive == /\ result = "waiting"
           /\ \E r \in Ranks \ Heard :
                 /\ order' = Append(order,r)
                 /\ remembered' = Fold(r)
           /\ UNCHANGED <<peer, exitCode, result>>
Record == /\ result = "waiting"
          /\ (Heard = Ranks \/ ("Early" \in Mutations /\ 0 \in Heard))
          /\ result' = CASE remembered = "TimeLimit" -> "timeout"
                          [] remembered \in {"OutOfMemory","ShardLimit"} -> "oom"
                          [] remembered = "Yielded" -> "preempted"
                          [] remembered = "BadJob" -> "failed"
                          [] remembered = "Ended" /\ exitCode # 0 -> "failed"
                          [] OTHER -> "completed"
          /\ UNCHANGED <<peer, exitCode, order, remembered>>
Done == result # "waiting"
Next == Receive \/ Record \/ (Done /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Receive) /\ WF_vars(Record)

Complete == Done => Heard = Ranks
Expected == CASE peer = "TimeLimit" -> "timeout"
              [] peer \in {"OutOfMemory","ShardLimit"} -> "oom"
              [] peer = "BadJob" -> "failed"
              [] peer = "Yielded" -> IF exitCode = 2 THEN "failed" ELSE "completed"
Classified == Done => result = Expected
Progress == <>Done
Seed == peer = "TimeLimit" /\ exitCode = 2
NoSeed == ~(Seed /\ order = <<1,2,0>> /\ result = "timeout")
=======================================================================
