---------------------------- MODULE Soak ----------------------------
(*
Two ranks run two rounds of memory, reduction, broadcast and thermal checks.
A message may be lost, repeated, delayed past a restart or received from a
superseded round. "evidence" is an independent history of current replies.
One outage and one failed probe (or deadline) are possible. Only an operator
can start a fresh ladder after failure. Successful delivery and repair are
weakly fair in the progress check.
*)
EXTENDS Naturals, FiniteSets
CONSTANTS Mutations
Ranks == 0..1
Stages == 1..8
VARIABLES mode, stage, epoch, votes, evidence, failed, restarted
vars == <<mode, stage, epoch, votes, evidence, failed, restarted>>

Init == /\ mode = "soak" /\ stage = 1 /\ epoch = 0 /\ votes = {}
        /\ evidence = {} /\ failed = FALSE /\ restarted = FALSE

Answer(n, e, s) ==
  /\ mode = "soak"
  /\ (e = epoch \/ "Stale" \in Mutations)
  /\ s = stage
  /\ (n \notin votes \/ "Duplicate" \in Mutations)
  /\ LET full == Cardinality(votes) + 1 = Cardinality(Ranks)
         final == stage = 8 \/ ("Early" \in Mutations /\ stage = 7)
     IN /\ mode' = (IF full /\ final THEN "up" ELSE mode)
        /\ votes' = (IF full THEN {} ELSE votes \cup {n})
        /\ stage' = (IF full /\ ~final THEN stage + 1 ELSE stage)
  /\ evidence' = (IF e = epoch THEN evidence \cup {<<s,n>>} ELSE evidence)
  /\ UNCHANGED <<epoch,failed,restarted>>

Deliver == \E n \in Ranks, e \in 0..epoch, s \in 1..stage : Answer(n,e,s)
Fault == /\ ~failed /\ mode # "quarantine"
         /\ mode' = "quarantine" /\ failed' = TRUE
         /\ evidence' = {} /\ votes' = {} /\ stage' = 1
         /\ epoch' = epoch + 1 /\ UNCHANGED restarted
Repair == /\ mode = "quarantine" /\ mode' = "soak"
          /\ UNCHANGED <<stage,epoch,votes,evidence,failed,restarted>>
Restart == /\ ~restarted /\ restarted' = TRUE
           /\ epoch' = epoch + 1 /\ evidence' = {}
           /\ mode' = (IF mode = "quarantine" THEN mode ELSE "soak")
           /\ stage' = (IF "Restart" \in Mutations THEN stage ELSE 1)
           /\ votes' = {} /\ UNCHANGED failed
Resume == /\ mode = "quarantine" /\ "Resume" \in Mutations
          /\ mode' = "up" /\ UNCHANGED <<stage,epoch,votes,evidence,failed,restarted>>
Next == Deliver \/ Fault \/ Repair \/ Restart \/ Resume \/ UNCHANGED vars
Spec == Init /\ [][Next]_vars /\ WF_vars(Deliver) /\ WF_vars(Repair)
Qualified == mode = "up" => evidence = (Stages \X Ranks)
EventuallyUp == <>[](mode = "up")
NoRecovery == ~(mode = "up" /\ failed /\ restarted)
====================================================================
