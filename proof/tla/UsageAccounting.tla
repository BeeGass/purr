------------------------- MODULE UsageAccounting -------------------------
(*
One physical GPU, owners 1 and 2, no owner (0), or a shared device (3).
Step 0 stands for ambiguous processes. Each meter sample can report either
step, or an unknown one. The epoch changes independently of samples, so a
short-lived second tenant still invalidates the baseline. A completed
node report can be redelivered after commit and a lost confirmation.
*)
EXTENDS Naturals
CONSTANTS Mutations, Ceiling
VARIABLES owner, old, prevStep, before, fresh, charged, stepCharged,
          mayCharge, mayChargeStep, phase, copies, recovered
vars == <<owner, old, prevStep, before, fresh, charged, stepCharged,
          mayCharge, mayChargeStep, phase, copies, recovered>>

Init == /\ owner = 0 /\ old = 0 /\ prevStep = 0 /\ before = 0
        /\ fresh = FALSE /\ charged = FALSE /\ stepCharged = FALSE
        /\ mayCharge = FALSE /\ mayChargeStep = FALSE
        /\ phase = "open" /\ copies = 0 /\ recovered = FALSE

(* The same action covers an ownership change and loss of continuity
   across an unobserved gap, daemon restart or meter failure. *)
Change ==
    /\ phase = "open" /\ owner' \in 0..3 /\ fresh' = FALSE
    /\ old' = IF "Stale" \in Mutations THEN old ELSE 0
    /\ UNCHANGED <<prevStep, before, charged, stepCharged, mayCharge,
                   mayChargeStep, phase, copies, recovered>>

Tick ==
    /\ phase = "open"
    /\ \E now \in 0..Ceiling, step \in 0..2 :
        LET whole == owner \in 1..2
            grant == whole \/ (owner = 3 /\ "Shared" \in Mutations)
            agrees == step # 0 /\ prevStep = step
            valid == fresh /\ whole /\ now >= before
            bill == grant /\ old = owner /\ (now >= before \/ "Reset" \in Mutations)
        IN  /\ mayCharge' = valid
            /\ mayChargeStep' = (valid /\ agrees)
            /\ charged' = bill
            /\ stepCharged' = (bill /\ (agrees \/ "Invent" \in Mutations))
            /\ old' = IF grant THEN owner ELSE 0
            /\ fresh' = whole /\ prevStep' = step /\ before' = now
    /\ UNCHANGED <<owner, phase, copies, recovered>>

measurement == <<owner, old, prevStep, before, fresh, charged, stepCharged,
                 mayCharge, mayChargeStep>>

Close == /\ phase = "open" /\ phase' = "spooled"
         /\ UNCHANGED <<measurement, copies, recovered>>
Deliver == /\ phase = "spooled" /\ phase' = "durable"
           /\ copies' = IF copies = 0 \/ "Replay" \in Mutations THEN copies + 1 ELSE copies
           /\ UNCHANGED <<measurement, recovered>>
Restart == /\ phase = "durable" /\ ~recovered
           /\ recovered' = TRUE /\ phase' = "spooled"
           /\ UNCHANGED <<measurement, copies>>
Confirm == /\ phase = "durable" /\ phase' = "confirmed"
           /\ UNCHANGED <<measurement, copies, recovered>>
ForgetEarly == /\ "Early" \in Mutations /\ phase = "spooled"
               /\ phase' = "confirmed" /\ UNCHANGED <<measurement, copies, recovered>>

Next == Change \/ Tick \/ Close \/ Deliver \/ Restart \/ Confirm \/ ForgetEarly
        \/ (phase = "confirmed" /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Close) /\ WF_vars(Deliver) /\ WF_vars(Confirm)
Exclusive == charged = mayCharge
Attribution == stepCharged = mayChargeStep
Once == copies <= 1 /\ (phase = "confirmed" => copies = 1)
EventuallyRecorded == <>(phase = "confirmed" /\ copies = 1)
=============================================================================
