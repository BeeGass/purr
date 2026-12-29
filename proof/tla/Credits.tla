------------------------------ MODULE Credits ------------------------------
(* Two clients quote the same balance. A quote is advisory. Admission
   reserves the current price, cleanup leaves the hold in place, and
   replay of committed records preserves debits. Job 2 opts into spot. *)
EXTENDS Integers
CONSTANT Mutations
VARIABLES stage, quoted, rate, age, reserved, free, spent, cheap, restart, closed, retried
vars == <<stage, quoted, rate, age, reserved, free, spent, cheap, restart, closed, retried>>
Jobs == {1,2}
Credit == 5
Active == {"pending", "running", "stopping"}
Price(j) == IF j = 2 \/ cheap THEN 1 ELSE 2
Init ==
  /\ stage = [j \in Jobs |-> "new"]
  /\ quoted = [j \in Jobs |-> 0]
  /\ rate = quoted /\ age = quoted /\ reserved = quoted
  /\ free = Credit /\ spent = 0
  /\ cheap = FALSE /\ restart = FALSE /\ closed = FALSE /\ retried = {}
Quote(j) ==
  /\ ~closed /\ stage[j] = "new"
  /\ quoted' = [quoted EXCEPT ![j] = free]
  /\ stage' = [stage EXCEPT ![j] = "quoted"]
  /\ UNCHANGED <<rate, age, reserved, free, spent, cheap, restart, closed, retried>>
Admit(j) ==
  /\ ~closed /\ stage[j] = "quoted"
  /\ 2 * Price(j) <= (IF "Stale" \in Mutations THEN quoted[j] ELSE free)
  /\ stage' = [stage EXCEPT ![j] = "pending"]
  /\ rate' = [rate EXCEPT ![j] = Price(j)]
  /\ reserved' = [reserved EXCEPT ![j] = 2 * Price(j)]
  /\ free' = free - 2 * Price(j)
  /\ UNCHANGED <<quoted, age, spent, cheap, restart, closed, retried>>
Start(j) ==
  /\ stage[j] = "pending" /\ (j # 2 \/ cheap)
  /\ stage' = [stage EXCEPT ![j] = "running"]
  /\ UNCHANGED <<quoted, rate, age, reserved, free, spent, cheap, restart, closed, retried>>
Tick(j) ==
  /\ stage[j] = "running" /\ age[j] < 2
  /\ age' = [age EXCEPT ![j] = @ + 1]
  /\ UNCHANGED <<stage, quoted, rate, reserved, free, spent, cheap, restart, closed, retried>>
Cancel(j) ==
  /\ stage[j] \in {"pending", "running"}
  /\ stage' = [stage EXCEPT ![j] = "stopping"]
  /\ free' = (IF "Early" \in Mutations THEN free + reserved[j] ELSE free)
  /\ UNCHANGED <<quoted, rate, age, reserved, spent, cheap, restart, closed, retried>>
Due(j) == age[j] * rate[j]
Report(j) ==
  /\ stage[j] \in {"running", "stopping"}
  /\ stage' = [stage EXCEPT ![j] = "done"]
  /\ free' = free + reserved[j] - Due(j)
  /\ spent' = spent + Due(j)
  /\ reserved' = [reserved EXCEPT ![j] = 0]
  /\ UNCHANGED <<quoted, rate, age, cheap, restart, closed, retried>>
Retry(j) ==
  /\ ~closed /\ stage[j] = "running" /\ j \notin retried /\ free >= Due(j)
  /\ stage' = [stage EXCEPT ![j] = "pending"]
  /\ retried' = retried \cup {j}
  /\ free' = free - Due(j) /\ spent' = spent + Due(j)
  /\ age' = [age EXCEPT ![j] = 0]
  /\ UNCHANGED <<quoted, rate, reserved, cheap, restart, closed>>
Restart ==
  /\ ~restart /\ restart' = TRUE
  /\ reserved' = (IF "Forget" \in Mutations THEN [j \in Jobs |-> 0] ELSE reserved)
  /\ UNCHANGED <<stage, quoted, rate, age, free, spent, cheap, closed, retried>>
Window ==
  /\ ~cheap /\ cheap' = TRUE
  /\ UNCHANGED <<stage, quoted, rate, age, reserved, free, spent, restart, closed, retried>>
Close ==
  /\ ~closed /\ closed' = TRUE
  /\ UNCHANGED <<stage, quoted, rate, age, reserved, free, spent, cheap, restart, retried>>
Done == closed /\ \A j \in Jobs : stage[j] \notin Active
Next == Restart \/ Window \/ Close \/ (Done /\ UNCHANGED vars)
    \/ \E j \in Jobs : Quote(j) \/ Admit(j) \/ Start(j) \/ Tick(j)
                     \/ Cancel(j) \/ Report(j) \/ Retry(j)
Spec == Init /\ [][Next]_vars /\ WF_vars(Close)
    /\ \A j \in Jobs : WF_vars(Cancel(j)) /\ WF_vars(Report(j))
Conserved == free >= 0 /\ spent >= 0 /\ free + spent + reserved[1] + reserved[2] = Credit
Funded == \A j \in Jobs : reserved[j] = (IF stage[j] \in Active THEN 2 * rate[j] ELSE 0)
Progress == <>Done
NoRecovery == ~(restart /\ retried # {} /\ spent > 0 /\ stage[1] = "done" /\ stage[2] = "done")
=============================================================================
