------------------------------ MODULE Mail ------------------------------
(*
One durable message, three attempts. The provider may have accepted before
the receipt is stored. A restart then spends the interrupted claim as an
unknown outcome. The external ledger can deduplicate by message id only.
*)
EXTENDS Naturals, FiniteSets
CONSTANT Mutations
VARIABLES phase, stored, calls, ledger, key, recovered, early, stale
vars == <<phase,stored,calls,ledger,key,recovered,early,stale>>
Init == /\ phase = "queued" /\ stored = 0 /\ calls = 0 /\ ledger = {}
        /\ key = 1 /\ recovered = FALSE /\ early = FALSE /\ stale = FALSE
Claim == /\ phase = "queued" /\ phase' = "written"
         /\ UNCHANGED <<stored,calls,ledger,key,recovered,early,stale>>
Sync == /\ phase = "written" /\ phase' = "durable" /\ stored' = stored + 1
        /\ UNCHANGED <<calls,ledger,key,recovered,early,stale>>
Invoke == /\ (phase = "durable" \/ (phase = "written" /\ "Early" \in Mutations))
          /\ phase' = "sent" /\ calls' = calls + 1
          /\ ledger' = ledger \cup {key} /\ early' = (early \/ phase # "durable")
          /\ UNCHANGED <<stored,key,recovered,stale>>
Done == phase \in {"accepted","exhausted"}
Accept == /\ phase = "sent" /\ phase' = "accepted"
          /\ UNCHANGED <<stored,calls,ledger,key,recovered,early,stale>>
AdmitStale == /\ phase = "durable" /\ stored > 1 /\ "Stale" \in Mutations
              /\ phase' = "accepted" /\ stale' = TRUE
              /\ UNCHANGED <<stored,calls,ledger,key,recovered,early>>
Retry(crash) ==
    /\ IF crash THEN phase \in {"durable","sent"} ELSE phase = "sent"
    /\ phase' = IF stored >= 3 THEN "exhausted" ELSE "queued"
    /\ key' = IF "Renumber" \in Mutations THEN key + 1 ELSE key
    /\ stored' = IF crash /\ "Forget" \in Mutations THEN 0 ELSE stored
    /\ recovered' = (recovered \/ crash)
    /\ UNCHANGED <<calls,ledger,early,stale>>
Next == Claim \/ Sync \/ Invoke \/ Accept \/ AdmitStale \/ Retry(TRUE)
        \/ Retry(FALSE) \/ (Done /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Next)
Durable == ~early
Bound == calls <= stored /\ stored <= 3
Stable == Cardinality(ledger) <= 1
Current == ~stale
Progress == <>Done
NoRetry == ~(recovered /\ phase = "accepted" /\ calls > 1)
=======================================================================
