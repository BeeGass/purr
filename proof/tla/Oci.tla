------------------------------ MODULE Oci ------------------------------
(*
One task and its OCI request. A step can be rejected after the controller
has already accepted a job. Parsing belongs to the ordinary owner only.
A rejected task must never turn into an ordinary host launch. A selected
rank must not expose the runtime supervisor as a debug target.
*)
EXTENDS Naturals
CONSTANT Mutations
VARIABLES enabled, owner, supported, runtime, configured, phase, dropped,
          fenced, opened, executed, host, selected, revoked
vars == <<enabled,owner,supported,runtime,configured,phase,dropped,
          fenced,opened,executed,host,selected,revoked>>
facts == <<enabled,owner,supported,runtime,configured>>
Init == /\ enabled \in BOOLEAN /\ owner \in BOOLEAN /\ supported \in BOOLEAN
        /\ runtime \in BOOLEAN /\ configured \in BOOLEAN
        /\ phase = "asked" /\ dropped = FALSE /\ fenced = FALSE
        /\ opened = FALSE /\ executed = FALSE /\ host = FALSE
        /\ selected = FALSE /\ revoked = FALSE
Admit == /\ phase = "asked"
         /\ phase' = IF enabled /\ owner /\ supported THEN "accepted" ELSE "denied"
         /\ UNCHANGED <<facts,dropped,fenced,opened,executed,host,selected,revoked>>
Revoke == /\ phase = "accepted" /\ ~revoked /\ revoked' = TRUE
          /\ UNCHANGED <<facts,dropped,fenced,opened,executed,host,selected,phase>>
Launch == /\ phase = "accepted"
          /\ phase' = IF revoked /\ "Stale" \notin Mutations THEN "denied" ELSE "born"
          /\ fenced' = ("Escape" \notin Mutations)
          /\ UNCHANGED <<facts,dropped,opened,executed,host,selected,revoked>>
Drop == /\ phase = "born" /\ phase' = "unprivileged" /\ dropped' = TRUE
        /\ UNCHANGED <<facts,fenced,opened,executed,host,selected,revoked>>
Open == /\ (phase = "unprivileged" \/ (phase = "born" /\ "Early" \in Mutations))
        /\ phase' = "checked" /\ opened' = TRUE
        /\ UNCHANGED <<facts,dropped,fenced,executed,host,selected,revoked>>
Run == /\ phase = "checked"
       /\ executed' = (runtime /\ (configured \/ "Hooks" \in Mutations))
       /\ host' = (~runtime /\ "Fallback" \in Mutations)
       /\ phase' = IF executed' THEN "running" ELSE "denied"
       /\ UNCHANGED <<facts,dropped,fenced,opened,selected,revoked>>
Debug == /\ phase = "running" /\ "Debug" \in Mutations /\ ~selected /\ selected' = TRUE
         /\ UNCHANGED <<facts,dropped,fenced,opened,executed,host,phase,revoked>>
Stop == /\ phase = "running" /\ phase' = "stopped"
        /\ UNCHANGED <<facts,dropped,fenced,opened,executed,host,selected,revoked>>
Done == phase \in {"denied","stopped"}
Next == Admit \/ Revoke \/ Launch \/ Drop \/ Open \/ Run \/ Debug \/ Stop \/ (Done /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Next)
Private == opened => owner /\ dropped
Permitted == opened => enabled /\ ~revoked /\ supported
Confined == opened => fenced
NoHooks == executed => configured /\ runtime
NeverHost == ~host
NoDebug == ~selected
Progress == <>Done
NoExecution == ~executed
=======================================================================
