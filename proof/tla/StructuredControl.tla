------------------------ MODULE StructuredControl ------------------------
(*
An administrative order may lose its connection before authentication,
after send, or after commit. A dropped response proves neither application
nor denial. Successful auxiliary reads must not erase a known refusal.
*)
EXTENDS Naturals
CONSTANTS Mutations
VARIABLES caller, order, valid, stage, reconnected, attempts, applied, lost, answer
inputs == <<caller, order, valid>>
state == <<inputs, stage, reconnected, attempts, applied, lost, answer>>

Init == /\ caller \in {"operator", "scope", "guest", "badToken"}
        /\ order \in {"reset", "reload", "shutdown"} /\ valid \in BOOLEAN
        /\ stage = "auth" /\ reconnected = FALSE /\ attempts = 0
        /\ applied = 0 /\ lost = FALSE /\ answer = "pending"

Expected == CASE caller = "badToken" -> "authentication"
              [] caller # "operator" -> "denied"
              [] order = "reload" /\ ~valid -> "invalid"
              [] OTHER -> "ok"

Reconnect == /\ stage = "auth" /\ ~reconnected /\ reconnected' = TRUE
             /\ UNCHANGED <<inputs, stage, attempts, applied, lost, answer>>

Auth == /\ stage = "auth"
        /\ stage' = IF caller = "badToken" THEN "received" ELSE "ready"
        /\ answer' = IF caller = "badToken" THEN "authentication" ELSE answer
        /\ UNCHANGED <<inputs, reconnected, attempts, applied, lost>>

Send == /\ stage = "ready" /\ stage' = "flight" /\ attempts' = attempts + 1
        /\ UNCHANGED <<inputs, reconnected, applied, lost, answer>>

Process == /\ stage = "flight" /\ stage' = "answered"
           /\ LET permitted == caller = "operator" \/ "Access" \in Mutations
                  commit == permitted /\ (order # "reload" \/ valid)
              IN applied' = applied + IF commit THEN 1 ELSE 0
           /\ UNCHANGED <<inputs, reconnected, attempts, lost, answer>>

Receive == /\ stage = "answered" /\ stage' = "received" /\ answer' = Expected
           /\ UNCHANGED <<inputs, reconnected, attempts, applied, lost>>

Drop == /\ stage \in {"flight", "answered"} /\ lost' = TRUE
        /\ stage' = IF "Replay" \in Mutations /\ attempts = 1 THEN "ready" ELSE "received"
        /\ answer' = IF "Assume" \in Mutations THEN "ok" ELSE "unknown"
        /\ UNCHANGED <<inputs, reconnected, attempts, applied>>

Finish == /\ stage = "received" /\ stage' = "done"
          /\ answer' = IF "Mask" \in Mutations THEN "ok" ELSE answer
          /\ UNCHANGED <<inputs, reconnected, attempts, applied, lost>>

Next == Reconnect \/ Auth \/ Send \/ Process \/ Receive \/ Drop \/ Finish
        \/ (stage = "done" /\ UNCHANGED state)
Spec == Init /\ [][Next]_state /\ WF_state(Next)

Authorized == applied > 0 => (caller = "operator" /\ Expected = "ok")
Once == attempts <= 1 /\ applied <= 1
Known == stage = "done" /\ ~lost => (answer = Expected /\ (answer = "ok" <=> applied = 1))
Unknown == stage = "done" /\ lost => answer = "unknown"
Terminal == <>(stage = "done")
============================================================================
