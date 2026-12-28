----------------------------- MODULE RankShell -----------------------------
(*
The lookup happened in attempt 0. The PID and rank can be reused. A change
before launch, loss of the target and parent teardown race a shell client.
The child is a separate leaf inside the target's managed step. Closing it
must leave a sibling alone. Only a completed cleanup may retire its parent.
*)
EXTENDS Naturals
CONSTANTS Retries, Mutations
VARIABLES owner, supported, epoch, task, parent, sibling, shell, retired
vars == <<owner, supported, epoch, task, parent, sibling, shell, retired>>
identity == <<owner, supported, epoch>>

Init == /\ owner \in BOOLEAN /\ supported \in BOOLEAN
        /\ epoch = 0 /\ task = TRUE /\ parent = TRUE
        /\ sibling = TRUE /\ shell = "lookup" /\ retired = FALSE

Retry == /\ shell = "lookup" /\ epoch < Retries /\ parent
         /\ epoch' = epoch + 1 /\ task' = TRUE
         /\ UNCHANGED <<owner, supported, parent, sibling, shell, retired>>

Admit == /\ shell = "lookup"
         /\ LET ok == /\ task /\ parent
                      /\ (owner \/ "Owner" \in Mutations)
                      /\ (supported \/ "Legacy" \in Mutations)
                      /\ (epoch = 0 \/ "Retry" \in Mutations)
            IN shell' = IF ok THEN "open" ELSE "done"
         /\ UNCHANGED <<identity, task, parent, sibling, retired>>

Close == /\ shell = "open" /\ shell' = "closing"
         /\ sibling' = IF "Sibling" \in Mutations THEN FALSE ELSE sibling
         /\ UNCHANGED <<identity, task, parent, retired>>

Fenced == IF shell = "open" /\ "Linger" \notin Mutations THEN "closing" ELSE shell
TargetExit == /\ task /\ task' = FALSE /\ shell' = Fenced
              /\ UNCHANGED <<identity, parent, sibling, retired>>
EndJob == /\ parent /\ parent' = FALSE /\ task' = FALSE
          /\ sibling' = FALSE /\ shell' = Fenced
          /\ UNCHANGED <<identity, retired>>
Reap == /\ shell = "closing" /\ shell' = "done"
        /\ UNCHANGED <<identity, task, parent, sibling, retired>>
Retire == /\ ~parent /\ ~retired
          /\ (shell = "done" \/ "Early" \in Mutations)
          /\ retired' = TRUE
          /\ UNCHANGED <<identity, task, parent, sibling, shell>>

Next == Retry \/ Admit \/ Close \/ TargetExit \/ EndJob \/ Reap \/ Retire
        \/ (retired /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Admit) /\ WF_vars(EndJob)
        /\ WF_vars(Reap) /\ WF_vars(Retire)
Authorized == shell = "open" => owner
Compatible == shell = "open" => supported
Fresh == shell = "open" => (task /\ parent /\ epoch = 0)
Isolated == sibling = parent
Retained == retired => shell = "done"
EventuallyRemoved == <>(retired /\ shell = "done")
===============================================================================
