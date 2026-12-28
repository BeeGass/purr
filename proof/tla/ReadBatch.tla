--------------------------- MODULE ReadBatch ---------------------------
(*
A read captures a snapshot and the commit ticket together. Two users can
present the same uid with distinct scope histories. Two workers can miss
the cache simultaneously. The controller may advance without waiting for
either response. An old request still has a valid old snapshot.
*)
EXTENDS Naturals, FiniteSets
CONSTANT Mutations
Clients == {1,2}
Views == {1,2}
Filters == {1,2}
Protocols == {1,4}
Empty == <<0,0,0,0>>
VARIABLES turn, durable, requests, cache, answers, delivered
vars == <<turn,durable,requests,cache,answers,delivered>>
Init == /\ turn = 1 /\ durable = 0
        /\ requests = [i \in Clients |-> Empty]
        /\ answers = requests /\ delivered = {}
        /\ cache = [t \in 1..2 |-> Empty]
Ask(i) == /\ requests[i] = Empty
          /\ \E v \in Views, f \in Filters, p \in Protocols :
               requests' = [requests EXCEPT ![i] = <<turn,v,f,p>>]
          /\ UNCHANGED <<turn,durable,cache,answers,delivered>>
Advance == /\ turn = 1 /\ turn' = 2
           /\ UNCHANGED <<durable,requests,cache,answers,delivered>>
Commit == /\ durable < turn /\ durable' = durable + 1
          /\ UNCHANGED <<turn,requests,cache,answers,delivered>>
Read(i) ==
  LET key == requests[i]
      t == key[1]
  IN /\ key # Empty /\ answers[i] = Empty
     /\ LET hit == IF "Old" \in Mutations THEN cache[1] ELSE cache[t]
            same == /\ hit # Empty
                    /\ hit[2] = key[2] \/ "Viewer" \in Mutations
                    /\ hit[3] = key[3] \/ "Query" \in Mutations
                    /\ hit[4] = key[4] \/ "Protocol" \in Mutations
        IN /\ answers' = [answers EXCEPT ![i] = IF same THEN hit ELSE key]
           /\ cache' = IF cache[t] = Empty THEN [cache EXCEPT ![t] = key] ELSE cache
     /\ UNCHANGED <<turn,durable,requests,delivered>>
Send(i) == /\ i \notin delivered /\ answers[i] # Empty
           /\ requests[i][1] <= durable \/ "Early" \in Mutations
           /\ delivered' = delivered \cup {i}
           /\ UNCHANGED <<turn,durable,requests,cache,answers>>
Next == Advance \/ Commit \/ (\E i \in Clients : Ask(i) \/ Read(i) \/ Send(i))
        \/ (delivered = Clients /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Commit) /\ WF_vars(Advance)
        /\ \A i \in Clients : WF_vars(Ask(i)) /\ WF_vars(Read(i)) /\ WF_vars(Send(i))
RightFormat == \A i \in delivered : requests[i][4] = answers[i][4]
RightView == \A i \in delivered : requests[i][2] = answers[i][2]
RightQuestion == \A i \in delivered : requests[i][3] = answers[i][3]
ExactSnapshot == \A i \in delivered : requests[i][1] = answers[i][1]
Committed == \A i \in delivered : requests[i][1] <= durable
Complete == <>(delivered = Clients /\ turn = 2 /\ durable = 2)
NoOverlap == ~(durable = 2 /\ requests[1][1] = 1 /\ answers[1] = Empty /\ 2 \in delivered)
=============================================================================
