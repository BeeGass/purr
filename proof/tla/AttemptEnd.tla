------------------------ MODULE AttemptEnd ------------------------
(*
One batch allocation under --no-requeue. A peer reports its own launch
failure. The leader may never start, complete, lose contact after a visible
effect, or fail cleanup. A durable report or its acknowledgement may have
to be replayed. No manual requeue or job exit rule is requested.
*)
EXTENDS Naturals, FiniteSets
CONSTANT Mutations
VARIABLES outcome, heard, first, step, retry, done, crashed
vars == <<outcome,heard,first,step,retry,done,crashed>>
Init ==
    /\ outcome \in {"never", "completed", "lost", "cleanup"}
    /\ heard = {} /\ first = "none"
    /\ step = FALSE /\ retry = FALSE /\ done = FALSE /\ crashed = FALSE
Hear(who) ==
    LET leader == who = "leader"
        result == IF leader /\ outcome # "never" THEN outcome ELSE "badnode"
        lost == leader /\ outcome = "lost" /\ first = "badnode"
        replace == first = "none" \/ (lost /\ "Lost" \notin Mutations)
                    \/ (result = "cleanup" /\ "Cleanup" \notin Mutations)
    IN /\ ~done /\ who \in {"leader", "peer"} \ heard
       /\ heard' = heard \cup {who}
       /\ first' = IF replace THEN result ELSE first
       /\ step' = (step \/ (leader /\ outcome = "completed"))
       /\ UNCHANGED <<outcome,crashed,retry,done>>
Restore ==
    /\ ~crashed /\ crashed' = TRUE
    /\ step' = (step /\ "Forget" \notin Mutations)
    /\ UNCHANGED <<heard,first,outcome,retry,done>>
Decide ==
    /\ ~done /\ (Cardinality(heard) = 2 \/ "Early" \in Mutations)
    /\ done' = TRUE
    /\ retry' = (first = "badnode" /\ (~step \/ "Ignore" \in Mutations))
    /\ UNCHANGED <<outcome,crashed,heard,first,step>>
Report == \E who \in {"leader", "peer"} : Hear(who)
Next == Report \/ Restore \/ Decide \/ (done /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Report) /\ WF_vars(Decide)
NoDuplicate == retry => outcome = "never"
NotEarly == done => Cardinality(heard) = 2
NoRetryWitness == ~(retry /\ crashed)
Progress == <>done
=======================================================================
