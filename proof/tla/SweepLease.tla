------------------------- MODULE SweepLease -------------------------
(*
One element, two workers. The controller serializes durable grants and receipts.
A worker can disappear or delay any report indefinitely. A tick consumes one
unit of the controller lease. A process may still send an old ticket after loss,
reassignment or restart. The bound models the finite retry limit.
*)
EXTENDS Naturals, FiniteSets
CONSTANTS Attempts, Lease, Mutations
VARIABLES phase, epoch, worker, left, sent, lost, highest, accepted, invalid,
          restarted, rejected, moved
vars == <<phase, epoch, worker, left, sent, lost, highest, accepted, invalid,
          restarted, rejected, moved>>
Workers == 1..2
Init == /\ phase = "ready" /\ epoch = 0 /\ worker = 0 /\ left = 0
        /\ sent = {} /\ lost = 0 /\ highest = 0 /\ accepted = 0
        /\ invalid = FALSE /\ restarted = FALSE /\ rejected = FALSE /\ moved = FALSE
Pull == /\ phase = "ready" /\ epoch < Attempts
        /\ \E w \in Workers :
            /\ worker' = w
            /\ moved' = (moved \/ (lost # 0 /\ w # lost))
        /\ phase' = "live" /\ epoch' = epoch + 1 /\ highest' = highest + 1
        /\ left' = Lease
        /\ UNCHANGED <<sent, lost, accepted, invalid, restarted, rejected>>
Report == /\ phase = "live" /\ <<worker,epoch>> \notin sent
          /\ sent' = sent \cup {<<worker,epoch>>}
          /\ UNCHANGED <<phase, epoch, worker, left, lost, highest, accepted,
                         invalid, restarted, rejected, moved>>
Disappear == /\ phase = "live" /\ lost = 0
             /\ lost' = worker
             /\ UNCHANGED <<phase, epoch, worker, left, sent, highest, accepted,
                            invalid, restarted, rejected, moved>>
Tick == /\ phase = "live" /\ left > 0 /\ left' = left - 1
        /\ UNCHANGED <<phase, epoch, worker, sent, lost, highest, accepted,
                       invalid, restarted, rejected, moved>>
Expire == /\ phase = "live" /\ left = 0
          /\ phase' = IF epoch = Attempts THEN "exhausted" ELSE "ready"
          /\ worker' = 0
          /\ UNCHANGED <<epoch, left, sent, lost, highest, accepted, invalid,
                         restarted, rejected, moved>>
Fresh(t) == phase = "live" /\ t = <<worker,epoch>> /\ left > 0
Deliver == \E t \in sent :
             /\ LET ok == phase = "live"
                          /\ (t = <<worker,epoch>> \/ "Stale" \in Mutations)
                          /\ (left > 0 \/ "Expired" \in Mutations)
                    duplicate == phase = "done" /\ t = <<worker,epoch>>
                IN /\ accepted' = IF ok \/ (duplicate /\ "Double" \in Mutations)
                                  THEN accepted + 1 ELSE accepted
                   /\ invalid' = (invalid \/ (ok /\ ~Fresh(t)))
                   /\ rejected' = (rejected \/ (~ok /\ phase = "live" /\ t[2] < epoch))
                   /\ phase' = IF ok THEN "done" ELSE phase
             /\ UNCHANGED <<epoch, worker, left, sent, lost, highest, restarted, moved>>
Restart == /\ ~restarted /\ phase = "live"
           /\ restarted' = TRUE
           /\ epoch' = IF "Reset" \in Mutations THEN 0 ELSE epoch
           /\ UNCHANGED <<phase, worker, left, sent, lost, highest, accepted,
                          invalid, rejected, moved>>
Terminal == phase \in {"done", "exhausted"}
Next == Pull \/ Report \/ Disappear \/ Tick \/ Expire \/ Deliver \/ Restart
        \/ (Terminal /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Pull) /\ WF_vars(Tick) /\ WF_vars(Expire)
Current == ~invalid
Unique == accepted <= 1
Durable == highest = epoch
Finite == <>Terminal
NoRecovery == ~(moved /\ restarted /\ rejected /\ phase = "done")
=====================================================================
