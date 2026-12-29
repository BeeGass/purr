----------------------- MODULE MemoryFabric -----------------------
(*
Two independent partitions share a pool initially holding three units.
Controller failure reconstructs live grants from the durable record. A
network loss can leave an old attachment on a remote machine. No member
may start until the stale attachment was fenced and the member returned.
A shrink can preserve old debt but cannot create it on admission.
*)
EXTENDS Naturals, FiniteSets
CONSTANT Mutations
Jobs == 1..2
VARIABLES state, held, journal, physical, online, capacity, restarted, bad
vars == <<state,held,journal,physical,online,capacity,restarted,bad>>
Init == /\ state = [i \in Jobs |-> "waiting"]
        /\ held = [i \in Jobs |-> 0]
        /\ journal = held /\ physical = held /\ online = Jobs
        /\ capacity = 3 /\ restarted = FALSE /\ bad = FALSE
Grant(i,w) ==
  LET amount == IF "Wide" \in Mutations THEN 1 ELSE w
      use == held[1]+held[2]+amount
  IN /\ state[i] = "waiting" /\ i \in online
     /\ online = Jobs \/ "Offline" \in Mutations
     /\ use <= capacity \/ "Debt" \in Mutations
     /\ state' = [state EXCEPT ![i] = "live"]
     /\ held' = [held EXCEPT ![i] = amount] /\ journal' = held'
     /\ physical' = [physical EXCEPT ![i] = w]
     /\ bad' = (bad \/ physical[1]+physical[2]+w > capacity \/ online # Jobs)
     /\ UNCHANGED <<online,capacity,restarted>>
End(i) ==
  /\ state[i] = "live"
  /\ state' = [state EXCEPT ![i] = "ending"]
  /\ held' = IF "Early" \in Mutations THEN [held EXCEPT ![i] = 0] ELSE held
  /\ journal' = held' /\ UNCHANGED <<physical,online,capacity,restarted,bad>>
Loss(i) ==
  /\ state[i] = "live" /\ i \in online
  /\ state' = [state EXCEPT ![i] = "lost"]
  /\ online' = online \ {i} /\ held' = [held EXCEPT ![i] = 0]
  /\ journal' = held' /\ UNCHANGED <<physical,capacity,restarted,bad>>
Cleanup(i) ==
  /\ state[i] \in {"ending","lost"}
  /\ state' = [state EXCEPT ![i] = "done"]
  /\ online' = online \cup {i}
  /\ held' = [held EXCEPT ![i] = 0] /\ journal' = held'
  /\ physical' = [physical EXCEPT ![i] = 0]
  /\ UNCHANGED <<capacity,restarted,bad>>
Recover == /\ ~restarted /\ restarted' = TRUE
           /\ held' = IF "Forget" \in Mutations THEN [i \in Jobs |-> 0] ELSE journal
           /\ UNCHANGED <<state,journal,physical,online,capacity,bad>>
Shrink == /\ capacity = 3 /\ capacity' = 2
          /\ UNCHANGED <<state,held,journal,physical,online,restarted,bad>>
Start(i) == \E w \in 1..2 : Grant(i,w)
Done == \A i \in Jobs : state[i] = "done"
Next == Recover \/ Shrink \/ (Done /\ UNCHANGED vars)
        \/ (\E i \in Jobs : Start(i) \/ End(i) \/ Loss(i) \/ Cleanup(i))
Spec == Init /\ [][Next]_vars
        /\ \A i \in Jobs : WF_vars(Start(i)) /\ WF_vars(End(i)) /\ WF_vars(Cleanup(i))
Exact == \A i \in online : held[i] = physical[i]
Replayed == held = journal
Admitted == ~bad
NoDebtWitness == ~(restarted /\ held[1]+held[2] > capacity)
NoRemoteWitness == ~(\E i \in Jobs : i \notin online /\ physical[i] > 0 /\ held[i] = 0)
Progress == <>Done
=======================================================================
