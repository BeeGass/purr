------------------------- MODULE ClientReports ------------------------
(*
Two nodes of an srun report ClientGone and TimeLimit. The controller can
order a disconnect first. Without that order the first report initiates
EndCause::Done. The same ClientGone report can therefore be a spontaneous
cancellation or an acknowledgement. Keep the event order as a witness
independent of the cause and terminal report stored by the controller.
*)
EXTENDS Naturals, Sequences
CONSTANT Mutations
VARIABLES events, cause, retained, result
vars == <<events, cause, retained, result>>
Init == /\ events = <<>> /\ cause = "none"
        /\ retained = "none" /\ result = "waiting"
Remaining == {"ClientGone","TimeLimit"} \ {events[i] : i \in DOMAIN events}

Disconnect == /\ cause = "none"
              /\ cause' = "ClientGone"
              /\ events' = Append(events,"order")
              /\ UNCHANGED <<retained, result>>
Receive ==
    \E report \in Remaining :
        LET ack == cause = "ClientGone" \/ "Overwrite" \in Mutations
            replace == retained = "ClientGone" /\ report = "TimeLimit"
                       /\ ack /\ "Sticky" \notin Mutations
        IN /\ events' = Append(events,report)
           /\ cause' = IF cause = "none" THEN "Done" ELSE cause
           /\ retained' = IF retained = "none" \/ replace THEN report ELSE retained
           /\ UNCHANGED result
Record == /\ Remaining = {} /\ result = "waiting"
          /\ result' = IF retained = "ClientGone" THEN "cancelled" ELSE "timeout"
          /\ UNCHANGED <<events, cause, retained>>
Done == result # "waiting"
Next == Disconnect \/ Receive \/ Record \/ (Done /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Receive) /\ WF_vars(Record)

Spontaneous == Done /\ events[1] = "ClientGone" => result = "cancelled"
TimeoutCounts == Done /\ events[1] # "ClientGone" => result = "timeout"
Progress == <>Done
NoCancellation == ~(events = <<"ClientGone","TimeLimit">> /\ result = "cancelled")
NoOrderedTimeout == ~(events = <<"order","ClientGone","TimeLimit">> /\ result = "timeout")
=======================================================================
