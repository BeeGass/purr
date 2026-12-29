------------------------- MODULE GuestReclaim -------------------------
(*
One cooperative guest. A memory emergency can start teardown before the
controller receives the notice. Acknowledgement and notice use separate
connections. No fairness on delivery or retry is assumed. Missing the
deadline must leave a hold, and never silently restart on an older save.
The idle path needs two current, independently observed nodes.
*)
EXTENDS Naturals, FiniteSets
CONSTANT Mutations
Nodes == {1,2}
VARIABLES current, idle, pending, stopping, window, durable, cancelled,
          early, bad, retries, down, state, owner
vars == <<current,idle,pending,stopping,window,durable,cancelled,
          early,bad,retries,down,state,owner>>
Init == /\ current = {} /\ idle = {} /\ pending = FALSE
        /\ stopping = FALSE /\ window = FALSE /\ durable = FALSE
        /\ cancelled = FALSE /\ early = FALSE /\ bad = FALSE
        /\ retries = 0 /\ down = FALSE /\ state = "live" /\ owner = TRUE
Rest == <<pending,stopping,window,durable,cancelled,early,bad,retries,down,state,owner>>
Observe == /\ ~stopping
           /\ \E n \in Nodes : /\ current' = current \cup {n}
                                /\ idle' \in {idle \cup {n}, idle \ {n}}
           /\ UNCHANGED Rest
Expire == /\ ~stopping /\ \E n \in current : current' = current \ {n}
          /\ UNCHANGED <<idle,Rest>>
IdleEnd == /\ ~stopping /\ idle = Nodes
           /\ current = Nodes \/ "Stale" \in Mutations
           /\ stopping' = TRUE /\ window' = TRUE /\ bad' = (current # Nodes)
           /\ UNCHANGED <<current,idle,pending,durable,cancelled,early,retries,down,state,owner>>
Emergency == /\ ~stopping /\ stopping' = TRUE /\ pending' = TRUE
             /\ UNCHANGED <<current,idle,window,durable,cancelled,early,bad,retries,down,state,owner>>
Notice == /\ pending /\ ~cancelled
          /\ \E correct \in BOOLEAN :
             /\ correct \/ "Alien" \in Mutations
             /\ pending' = FALSE /\ window' = TRUE /\ bad' = (bad \/ ~correct)
          /\ UNCHANGED <<current,idle,stopping,durable,cancelled,early,retries,down,state,owner>>
Ack == /\ stopping /\ ~cancelled /\ retries < 2
       /\ retries' = retries + 1
       /\ early' = (early \/ ~window)
       /\ durable' = (window \/ "Before" \in Mutations)
       /\ bad' = (bad \/ (durable' /\ ~window))
       /\ UNCHANGED <<current,idle,pending,stopping,window,cancelled,down,state,owner>>
Cancel == /\ ~cancelled /\ cancelled' = TRUE /\ stopping' = TRUE
          /\ UNCHANGED <<current,idle,pending,window,durable,early,bad,retries,down,state,owner>>
Recover == /\ ~down /\ down' = TRUE /\ current' = {}
           /\ UNCHANGED <<idle,pending,stopping,window,durable,cancelled,early,bad,retries,state,owner>>
Finish == /\ stopping /\ state = "live"
          /\ state' = IF cancelled /\ "Forget" \notin Mutations THEN "cancelled"
                      ELSE IF durable \/ "Missing" \in Mutations THEN "restart" ELSE "hold"
          /\ owner' = FALSE
          /\ UNCHANGED <<current,idle,pending,stopping,window,durable,cancelled,early,bad,retries,down>>
Run == Observe \/ Expire \/ IdleEnd \/ Emergency \/ Notice \/ Ack \/ Cancel \/ Recover \/ Finish
Next == IF state = "live" THEN Run ELSE UNCHANGED vars
Spec == Init /\ [][Next]_vars /\ WF_vars(Finish)
Authorized == ~bad
Saved == state = "restart" => durable /\ window
Cancelled == cancelled => state \in {"live","cancelled"}
Protected == owner = (state = "live")
Progress == stopping ~> (state # "live")
NoRetry == ~(early /\ retries = 2 /\ down /\ state = "restart")
NoHold == ~(early /\ ~durable /\ state = "hold")
=======================================================================
