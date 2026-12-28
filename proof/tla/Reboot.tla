------------------------ MODULE Reboot ------------------------
(*
One maintenance ticket. A committed dispatch may be lost. Its delivery
can also be duplicated, so the worker syncs a receipt before the effect.
A restart may discard the worker's in-memory command after that sync.
The boot identity changes independently of the daemon connection.
Progress requires an idle node and eventual clock expiry, never a
successful reboot or a functioning health program.
*)
EXTENDS Naturals
CONSTANT Mutations
VARIABLES phase, busy, committed, receipt, armed, starts, newBoot,
          checked, expired, fault, unsafe, recovered
vars == <<phase,busy,committed,receipt,armed,starts,newBoot,
          checked,expired,fault,unsafe,recovered>>
Done == phase \in {"blocked", "ready"}
Init ==
    /\ phase = "waiting" /\ busy = TRUE
    /\ committed = FALSE /\ receipt = FALSE /\ armed = FALSE
    /\ starts = 0 /\ newBoot = FALSE /\ checked = FALSE
    /\ expired = FALSE /\ fault = FALSE /\ unsafe = FALSE /\ recovered = FALSE
Idle ==
    /\ busy /\ busy' = FALSE
    /\ UNCHANGED <<phase,committed,receipt,armed,starts,newBoot,checked,expired,fault,unsafe,recovered>>
Issue ==
    /\ phase = "waiting" /\ (~busy \/ "Busy" \in Mutations)
    /\ phase' = "issuing" /\ unsafe' = (unsafe \/ busy)
    /\ UNCHANGED <<busy,committed,receipt,armed,starts,newBoot,checked,expired,fault,recovered>>
Commit ==
    /\ phase = "issuing" /\ phase' = "issued" /\ committed' = TRUE
    /\ UNCHANGED <<busy,receipt,armed,starts,newBoot,checked,expired,fault,unsafe,recovered>>
Accept ==
    /\ phase = "issued" \/ ("Early" \in Mutations /\ phase = "issuing")
    /\ ~expired /\ ~newBoot /\ ~armed /\ starts < 2
    /\ ~receipt \/ "Replay" \in Mutations
    /\ receipt' = TRUE /\ armed' = TRUE
    /\ unsafe' = (unsafe \/ ~committed)
    /\ UNCHANGED <<phase,busy,committed,starts,newBoot,checked,expired,fault,recovered>>
Execute ==
    /\ armed /\ ~newBoot /\ phase = "issued"
    /\ ~expired \/ "Late" \in Mutations
    /\ unsafe' = (unsafe \/ expired)
    /\ starts' = starts + 1 /\ armed' = FALSE
    /\ UNCHANGED <<phase,busy,committed,receipt,newBoot,checked,expired,fault,recovered>>
Crash ==
    /\ ~recovered /\ recovered' = TRUE /\ armed' = FALSE
    /\ phase' = IF phase = "issuing" THEN "waiting" ELSE phase
    /\ UNCHANGED <<busy,committed,receipt,starts,newBoot,checked,expired,fault,unsafe>>
ChangeBoot ==
    /\ phase = "issued" /\ ~newBoot /\ newBoot' = TRUE /\ armed' = FALSE
    /\ UNCHANGED <<phase,busy,committed,receipt,starts,checked,expired,fault,unsafe,recovered>>
Register ==
    /\ phase = "issued" /\ ~expired
    /\ newBoot \/ "Reconnect" \in Mutations
    /\ phase' = "checking"
    /\ UNCHANGED <<busy,committed,receipt,armed,starts,newBoot,checked,expired,fault,unsafe,recovered>>
Fault ==
    /\ phase = "checking" /\ ~fault /\ fault' = TRUE
    /\ phase' = IF "Override" \in Mutations THEN phase ELSE "blocked"
    /\ UNCHANGED <<busy,committed,receipt,armed,starts,newBoot,checked,expired,unsafe,recovered>>
Result(current) ==
    /\ phase = "checking"
    /\ current \/ "Stale" \in Mutations
    /\ ~expired \/ "Timeout" \in Mutations
    /\ checked' = current /\ phase' = "ready"
    /\ UNCHANGED <<busy,committed,receipt,armed,starts,newBoot,expired,fault,unsafe,recovered>>
Tick ==
    /\ phase \in {"issued","checking"} /\ ~expired /\ expired' = TRUE
    /\ UNCHANGED <<phase,busy,committed,receipt,armed,starts,newBoot,checked,fault,unsafe,recovered>>
Timeout ==
    /\ expired /\ ~Done /\ phase' = "blocked" /\ armed' = FALSE
    /\ UNCHANGED <<busy,committed,receipt,starts,newBoot,checked,expired,fault,unsafe,recovered>>
Next == Idle \/ Issue \/ Commit \/ Accept \/ Execute \/ Crash \/ ChangeBoot
     \/ Register \/ Fault \/ Result(TRUE) \/ Result(FALSE) \/ Tick \/ Timeout
     \/ (Done /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Idle) /\ WF_vars(Issue)
             /\ WF_vars(Commit) /\ WF_vars(Tick) /\ WF_vars(Timeout)
Fenced == ~unsafe
Once == starts <= 1
Verified == phase = "ready" => (newBoot /\ checked /\ ~expired /\ ~fault)
NoReturn == ~(recovered /\ starts = 1 /\ phase = "ready")
NoLost == ~(recovered /\ receipt /\ starts = 0 /\ phase = "blocked")
Progress == <>Done
======================================================================
