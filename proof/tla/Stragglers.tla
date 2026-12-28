-------------------------- MODULE Stragglers --------------------------
(*
One running job with at most one retry. One device and one collective
per attempt. A pause or lost node connection breaks the sampling streak.
First warning per key is durable. A reconnect may redeliver an old event.
Sample denotes a distinct interval as checked in PurrProofs.Stragglers.
*)
EXTENDS Naturals, FiniteSets
CONSTANT Mutations
Keys == {"clock","fence"}
VARIABLES run, paused, restarted, streak, expected, log, count, invalid
vars == <<run,paused,restarted,streak,expected,log,count,invalid>>
Init == /\ run = 1 /\ paused = FALSE /\ restarted = FALSE
        /\ streak = 0 /\ expected = 0 /\ log = {}
        /\ count = [k \in Keys |-> 0] /\ invalid = FALSE
Pause == /\ paused' = ~paused /\ expected' = 0
         /\ streak' = IF "Carry" \in Mutations THEN streak ELSE 0
         /\ UNCHANGED <<run,restarted,log,count,invalid>>
Restart == /\ ~restarted /\ restarted' = TRUE
           /\ streak' = 0 /\ expected' = 0
           /\ log' = IF "Forget" \in Mutations THEN {} ELSE log
           /\ UNCHANGED <<run,paused,count,invalid>>
Retry == /\ run = 1 /\ run' = 2 /\ paused' = FALSE
         /\ streak' = 0 /\ expected' = 0 /\ log' = {}
         /\ count' = [k \in Keys |-> 0] /\ UNCHANGED <<restarted,invalid>>
Sample == /\ ~paused /\ streak < 3 /\ streak' = streak + 1 /\ expected' = expected + 1
          /\ UNCHANGED <<run,paused,restarted,log,count,invalid>>
Reset == /\ streak' = 0 /\ expected' = 0
         /\ UNCHANGED <<run,paused,restarted,log,count,invalid>>
Warn(k,r) == /\ k \notin log \/ "Twice" \in Mutations
             /\ count[k] < 2
             /\ r = run \/ "Stale" \in Mutations
             /\ ~paused \/ "Paused" \in Mutations
             /\ k = "fence" \/ streak = 3
             /\ invalid' = (invalid \/ paused \/ r # run \/ (k = "clock" /\ expected < 3))
             /\ log' = log \cup {k}
             /\ count' = [count EXCEPT ![k] = @ + 1]
             /\ UNCHANGED <<run,paused,restarted,streak,expected>>
Next == Pause \/ Restart \/ Retry \/ Sample \/ Reset
        \/ \E k \in Keys, r \in 1..run : Warn(k,r)
Spec == Init /\ [][Next]_vars /\ WF_vars(Restart) /\ WF_vars(Retry)
        /\ WF_vars(Warn("clock",2))
Valid == ~invalid
Unique == \A k \in Keys : count[k] <= 1
Retained == log = {k \in Keys : count[k] > 0}
Progress == (<>[](~paused /\ streak = 3)) => <>("clock" \in log /\ run = 2)
NoReport == ~(log = Keys /\ run = 2 /\ restarted)
=============================================================================
