------------------------- MODULE Tenant -------------------------
(*
Two attempts share a numeric identity in sequence. Each has a distinct
fresh credential and an isolated network. Losing the daemon revokes the
current registration before recovery. A process can survive withdrawal.
The model assumes the fabric gateway checks the live generation and TTL.
*)
EXTENDS Naturals
CONSTANTS Mutations
VARIABLES attempt, state, holder, registered, process, isolated, crash, age, bad
vars == <<attempt,state,holder,registered,process,isolated,crash,age,bad>>
Init == /\ attempt = 0 /\ state = "free" /\ holder = 0 /\ registered = 0
        /\ process = FALSE /\ isolated = FALSE /\ crash = FALSE /\ age = 0 /\ bad = FALSE
Reserve == /\ state = "free" /\ attempt < 2
           /\ state' = "reserved" /\ attempt' = attempt + 1 /\ holder' = attempt + 1
           /\ age' = 0 /\ isolated' = TRUE /\ UNCHANGED <<process,registered,crash,bad>>
Activate == /\ state = "reserved" /\ registered' = attempt /\ state' = "live"
            /\ process' = TRUE /\ isolated' = ("Unsealed" \notin Mutations)
            /\ UNCHANGED <<attempt,holder,age,crash,bad>>
Tick == /\ state = "live" /\ age < 2 /\ age' = age + 1
        /\ UNCHANGED <<attempt,state,holder,registered,process,isolated,crash,bad>>
Use == /\ process /\ \E presented \in 1..attempt :
          /\ (presented = registered \/ "Stale" \in Mutations)
          /\ (age < 2 \/ "Expiry" \in Mutations)
          /\ bad' = (bad \/ state # "live" \/ presented # attempt \/ age >= 2)
       /\ UNCHANGED <<attempt,state,holder,registered,process,isolated,crash,age>>
Revoke == /\ state = "live" /\ state' = "revoked" /\ registered' = 0
          /\ UNCHANGED <<attempt,holder,process,isolated,crash,age,bad>>
Crash == /\ ~crash /\ state \in {"reserved","live"} /\ crash' = TRUE
         /\ state' = "revoked" /\ registered' = (IF "Restart" \in Mutations THEN registered ELSE 0)
         /\ UNCHANGED <<attempt,holder,process,isolated,age,bad>>
Reap == /\ state = "revoked" /\ process /\ process' = FALSE
        /\ UNCHANGED <<attempt,state,holder,registered,isolated,crash,age,bad>>
Free == /\ state = "revoked" /\ (~process \/ "Early" \in Mutations)
        /\ state' = "free" /\ holder' = 0 /\ isolated' = FALSE
        /\ UNCHANGED <<attempt,registered,process,crash,age,bad>>
Advance == Reserve \/ Activate \/ Revoke \/ Reap \/ Free
Next == Advance \/ Tick \/ Use \/ Crash \/ UNCHANGED vars
Spec == Init /\ [][Next]_vars /\ WF_vars(Advance)
Confined == /\ ~bad /\ (process => (holder = attempt /\ isolated))
            /\ (state # "live" => registered = 0)
            /\ (state = "free" => ~process)
EventuallyFree == <>(state = "free" /\ attempt = 2)
NoReissue == ~(state = "live" /\ attempt = 2 /\ crash)
=====================================================================
