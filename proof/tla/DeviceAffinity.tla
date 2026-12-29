------------------------ MODULE DeviceAffinity ------------------------
(*
A registered set of ports, with independent NCCL and UCX constraints.
The last active-state check can drop any subset. The task's selected
physical GPU has one closest port, and the others tie by port ID. Reversing
the visibility map distinguishes physical selection from driver ordinals.
Step launch is the boundary of this model. No guarantee follows about a
future physical link failure after the readiness check.
*)
EXTENDS Naturals
CONSTANTS Count, Mutations
Ports == 1..Count
VARIABLES requested, current, reported, mask, visible, compatible, phase, bound
vars == <<requested, current, reported, mask, visible, compatible, phase, bound>>
inputs == <<requested, reported, mask, visible, compatible>>

Init == /\ requested \in BOOLEAN /\ compatible \in BOOLEAN
        /\ visible \in Ports /\ reported \in SUBSET Ports
        /\ mask \in SUBSET Ports /\ current = Ports
        /\ bound = 0 /\ phase = "registered"

Refresh == /\ phase = "registered" /\ current' \in SUBSET Ports
           /\ phase' = "resolved"
           /\ UNCHANGED <<inputs, bound>>

Eligible == reported \cap current \cap mask
Pick(S, g) == IF S = {} THEN 0 ELSE IF g \in S THEN g
              ELSE CHOOSE p \in S : \A q \in S : p <= q
Bind ==
    /\ phase = "resolved"
    /\ LET online == IF "Stale" \in Mutations THEN Ports ELSE current
           known == IF "Blind" \in Mutations THEN Ports ELSE reported
           allowed == IF "Mask" \in Mutations THEN Ports ELSE mask
           gpu == IF "Index" \in Mutations THEN Count + 1 - visible ELSE visible
           use == requested \/ "Disabled" \in Mutations
           ok == compatible \/ "Old" \in Mutations
           port == IF use /\ ok THEN Pick(online \cap known \cap allowed, gpu) ELSE 0
       IN /\ bound' = port
          /\ phase' = IF use /\ port = 0 THEN "refused" ELSE "started"
    /\ UNCHANGED <<inputs, current>>

Complete == phase \in {"started","refused"}
Next == Refresh \/ Bind \/ (Complete /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Refresh) /\ WF_vars(Bind)
Authorized == bound = 0 \/ bound \in mask
Fresh == bound = 0 \/ bound \in current
OptIn == requested \/ bound = 0
Measured == bound = 0 \/ bound \in reported
Compatible == (phase = "started" /\ requested) => compatible
Nearest == (Complete /\ requested /\ compatible) => bound = Pick(Eligible,visible)
FailClosed == (requested /\ phase = "started") => bound # 0
EventuallyDecided == <>Complete
=============================================================================
