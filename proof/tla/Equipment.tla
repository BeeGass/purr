------------------------- MODULE Equipment -------------------------
(*
Two successive hardware owners. Device writes, readback, workload, cleanup
and removal of the durable intent are separate steps. A failure can occur
after a partial application. The previous owner can try a delayed restore.
The controller or supervisor can fail once at any boundary. For eventual
release assume the containment group empties and repair succeeds.
*)
EXTENDS Naturals
CONSTANT Mutations
VARIABLES phase, run, intent, device, verified, live, crash, fault, peak, cap
vars == <<phase,run,intent,device,verified,live,crash,fault,peak,cap>>
Init == /\ phase = "free" /\ run = 0 /\ intent = 0 /\ device = 0
        /\ verified = FALSE /\ live = FALSE /\ crash = FALSE
        /\ fault = FALSE /\ peak = FALSE /\ cap = 0
Reserve == /\ phase = "free" /\ run < 2
           /\ run' = run + 1 /\ intent' = run + 1 /\ phase' = "reserved"
           /\ UNCHANGED <<device,verified,live,crash,fault,peak,cap>>
Apply == /\ phase = "reserved" /\ device = 0
         /\ device' = run /\ cap' = (IF peak THEN 1 ELSE 2)
         /\ phase' = "applied" /\ UNCHANGED <<run,intent,verified,live,crash,fault,peak>>
Verify == /\ phase = "applied" /\ device = run /\ verified' = TRUE
          /\ phase' = "ready" /\ UNCHANGED <<run,intent,device,live,crash,fault,peak,cap>>
Start == /\ phase = "ready" \/ (phase = "applied" /\ "Unverified" \in Mutations)
         /\ phase' = "live" /\ live' = TRUE
         /\ UNCHANGED <<run,intent,device,verified,crash,fault,peak,cap>>
Peak == /\ phase = "live" /\ ~peak /\ peak' = TRUE
        /\ cap' = (IF "Cap" \in Mutations THEN 2 ELSE 1)
        /\ UNCHANGED <<phase,run,intent,device,verified,live,crash,fault>>
Stop == /\ phase = "live" /\ live' = FALSE /\ phase' = "restore"
        /\ UNCHANGED <<run,intent,device,verified,crash,fault,peak,cap>>
Fail == /\ ~fault /\ phase \in {"applied","restore"} /\ fault' = TRUE
        /\ phase' = "blocked"
        /\ UNCHANGED <<run,intent,device,verified,live,crash,peak,cap>>
Repair == /\ phase = "blocked" /\ phase' = "restore"
          /\ UNCHANGED <<run,intent,device,verified,live,crash,fault,peak,cap>>
Restore == /\ phase = "restore" /\ intent = run /\ device \in {0,run}
           /\ phase' = "restored" /\ device' = 0 /\ cap' = 0 /\ verified' = FALSE
           /\ UNCHANGED <<run,intent,live,crash,fault,peak>>
Release == /\ phase = "restored" \/ (phase = "restore" /\ "Early" \in Mutations)
           /\ intent' = 0 /\ phase' = "free"
           /\ UNCHANGED <<run,device,verified,live,crash,fault,peak,cap>>
OldRelease == /\ run = 2 /\ phase = "live" /\ "Stale" \in Mutations
              /\ device' = 0 /\ cap' = 0
              /\ UNCHANGED <<phase,run,intent,verified,live,crash,fault,peak>>
Restart == /\ ~crash /\ crash' = TRUE
           /\ phase' = (IF intent = 0 THEN "free" ELSE "restore")
           /\ live' = FALSE
           /\ intent' = (IF "Forget" \in Mutations THEN 0 ELSE intent)
           /\ UNCHANGED <<run,device,verified,fault,peak,cap>>
Advance == Reserve \/ Apply \/ Verify \/ Start \/ Stop \/ Restore \/ Repair \/ Release
Next == Advance \/ Fail \/ Peak \/ OldRelease \/ Restart \/ UNCHANGED vars
Spec == Init /\ [][Next]_vars /\ WF_vars(Advance)
Fenced == /\ (phase # "free" => intent = run)
          /\ (device # 0 => device = intent)
          /\ (live => (verified /\ device = run /\ cap = (IF peak THEN 1 ELSE 2)))
          /\ (phase = "free" => (device = 0 /\ cap = 0))
Done == phase = "free" /\ run = 2
EventuallyFree == <>Done
NoRecovery == ~(Done /\ fault /\ crash /\ peak)
=====================================================================
