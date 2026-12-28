------------------------- MODULE BatchNodes ---------------------------
(*
One job needs two eligible nodes. A third node has the same CPU and
memory sizes but insufficient configured TmpDisk. The two participating
supervisors complete prologs independently. A client can collect replies
in either order while the controller requeues or terminates the attempt.
*)
EXTENDS Naturals
CONSTANT Mutations
Eligible == {1,2}
Nodes == {1,2,3}
VARIABLES assigned, attempt, observed, ready, replies, ended, result
vars == <<assigned, attempt, observed, ready, replies, ended, result>>
Init == /\ assigned = {} /\ attempt = 0 /\ observed = 2
        /\ ready = {} /\ replies = {} /\ ended = FALSE /\ result = "wait"
Waiting == result = "wait"
Launch == /\ Waiting /\ ~ended /\ assigned = {}
          /\ assigned' \in (IF "Shortcut" \in Mutations THEN {{1,2},{1,3}} ELSE {Eligible})
          /\ UNCHANGED <<attempt, observed, ready, replies, ended, result>>
Observe == /\ Waiting /\ ~ended /\ assigned # {} /\ observed # attempt
           /\ observed' = attempt /\ replies' = {}
           /\ UNCHANGED <<assigned, attempt, ready, ended, result>>
Prolog == /\ Waiting /\ ~ended /\ ready # assigned
          /\ \E node \in assigned \ ready : ready' = ready \cup {node}
          /\ UNCHANGED <<assigned, attempt, observed, replies, ended, result>>
Answerable == IF "Early" \in Mutations THEN assigned ELSE ready
Reply == /\ Waiting /\ ~ended /\ observed = attempt
         /\ \E node \in Answerable \ replies : replies' = replies \cup {node}
         /\ UNCHANGED <<assigned, attempt, observed, ready, ended, result>>
Requeue == /\ Waiting /\ ~ended /\ attempt = 0 /\ assigned # {}
           /\ attempt' = 1 /\ ready' = {}
           /\ UNCHANGED <<assigned, observed, replies, ended, result>>
End == /\ Waiting /\ ~ended /\ ended' = TRUE
       /\ UNCHANGED <<assigned, attempt, observed, ready, replies, result>>
Confirm == /\ Waiting /\ assigned # {}
           /\ (observed = attempt \/ "Stale" \in Mutations)
           /\ (replies = assigned \/ ("One" \in Mutations /\ replies # {}))
           /\ (~ended \/ "End" \in Mutations)
           /\ result' = "ok"
           /\ UNCHANGED <<assigned, attempt, observed, ready, replies, ended>>
Fail == /\ Waiting /\ ended /\ result' = "failed"
        /\ UNCHANGED <<assigned, attempt, observed, ready, replies, ended>>
Next == Launch \/ Observe \/ Prolog \/ Reply \/ Requeue \/ End \/ Confirm \/ Fail
        \/ (~Waiting /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Launch) /\ WF_vars(Observe)
             /\ WF_vars(Prolog) /\ WF_vars(Reply) /\ WF_vars(Confirm) /\ WF_vars(Fail)
Qualified == assigned \subseteq Eligible
Acknowledged == result # "ok" \/ (~ended /\ observed = attempt /\
                                    replies = assigned /\ ready = assigned /\ assigned # {})
Progress == <>~Waiting
NoRecovery == ~(result = "ok" /\ attempt = 1)
NoCancellation == ~(result = "failed" /\ replies = assigned /\ assigned # {})
=======================================================================
