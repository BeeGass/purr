------------------------------ MODULE Sizing ------------------------------
(*
Two template and hardware identities. Only A ever has matching telemetry.
One advisory quote can race a fault, a restart or a different request.
The original budget is 1024 MiB, the floor 600 and measured peak 200.
Time stays within the 30-day veto window. Restart must retain a veto.
*)
EXTENDS Naturals
CONSTANT Mutations
VARIABLES consent, runs, fault, veto, target, quoted, restarted, chosen, replayed
vars == <<consent, runs, fault, veto, target, quoted, restarted, chosen, replayed>>
Init == /\ consent \in BOOLEAN /\ runs = 0 /\ fault = "none" /\ veto = FALSE
        /\ target = "A" /\ quoted = FALSE /\ restarted = FALSE
        /\ chosen = 0 /\ replayed = FALSE
Measure == /\ chosen = 0 /\ runs < 5 /\ runs' = runs + 1
           /\ UNCHANGED <<consent, fault, veto, target, quoted, restarted, chosen, replayed>>
Failure == /\ chosen = 0 /\ fault = "none" /\ fault' \in {"oom", "missing", "retry"}
           /\ veto' = (fault' # "missing" \/ "Partial" \notin Mutations)
           /\ UNCHANGED <<consent, runs, target, quoted, restarted, chosen, replayed>>
Switch == /\ chosen = 0 /\ target = "A" /\ target' = "B"
          /\ UNCHANGED <<consent, runs, fault, veto, quoted, restarted, chosen, replayed>>
Restart == /\ chosen = 0 /\ ~restarted /\ restarted' = TRUE
           /\ veto' = IF "Forget" \in Mutations THEN FALSE ELSE veto
           /\ UNCHANGED <<consent, runs, fault, target, quoted, chosen, replayed>>
Eligible == /\ consent \/ "Implicit" \in Mutations
            /\ runs >= 5 /\ ~veto /\ (target = "A" \/ "NameOnly" \in Mutations)
Quote == /\ chosen = 0 /\ Eligible /\ quoted' = TRUE
         /\ UNCHANGED <<consent, runs, fault, veto, target, restarted, chosen, replayed>>
Admit == /\ chosen = 0
         /\ chosen' = IF Eligible \/ (quoted /\ "StaleQuote" \in Mutations)
                      THEN IF "Below" \in Mutations THEN 512 ELSE 600
                      ELSE 1024
         /\ replayed' = restarted
         /\ UNCHANGED <<consent, runs, fault, veto, target, quoted, restarted>>
Next == Measure \/ Failure \/ Switch \/ Restart \/ Quote \/ Admit \/ (chosen > 0 /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Admit)
Authorized == chosen = 0 \/ chosen = 1024 \/
              (consent /\ runs = 5 /\ target = "A" /\ fault = "none")
Floor == chosen = 0 \/ chosen \in 600..1024
Progress == <>(chosen > 0)
NoReduction == ~(chosen = 600 /\ replayed /\ quoted)
NoVeto == ~(chosen = 1024 /\ replayed /\ quoted /\ fault = "oom")
===========================================================================
