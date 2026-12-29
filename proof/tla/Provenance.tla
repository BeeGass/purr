--------------------------- MODULE Provenance ---------------------------
(*
Two distinct working tree revisions and one explicitly selected input set.
The body includes the script, code, data, manifest, arguments and defaults.
The model treats comparison with the recorded identity as exact. Honest
retry after repair, one controller restart, one mutable workspace change.
*)
EXTENDS Naturals
CONSTANT Mutations
VARIABLES live, captured, saved, runs, damaged, checked, restarted,
          wrong, corrupt, escaped, disclosed
vars == <<live, captured, saved, runs, damaged, checked, restarted,
          wrong, corrupt, escaped, disclosed>>
None == 2
SecretFields == {"env", "token", "body"}
Fields == {"digest", "path", "kind"} \cup SecretFields
MemberKinds == {"file", "link", "parent", "absolute"}
Init == /\ live = 0 /\ captured = None /\ saved = None /\ runs = 0
        /\ damaged = 0 /\ checked = FALSE /\ restarted = FALSE
        /\ wrong = FALSE /\ corrupt = FALSE /\ escaped = {} /\ disclosed = {}
Capture == /\ captured = None /\ captured' = live
           /\ UNCHANGED <<live, saved, runs, damaged, checked, restarted,
                          wrong, corrupt, escaped, disclosed>>
Edit == /\ live = 0 /\ live' = 1
        /\ UNCHANGED <<captured, saved, runs, damaged, checked, restarted,
                       wrong, corrupt, escaped, disclosed>>
Save == /\ captured # None /\ saved = None
        /\ saved' = (IF "Rescan" \in Mutations THEN live ELSE captured)
        /\ UNCHANGED <<live, captured, runs, damaged, checked, restarted,
                       wrong, corrupt, escaped, disclosed>>
Verify == /\ saved # None /\ damaged # 1 /\ checked' = TRUE
          /\ disclosed' = (IF "Leak" \in Mutations THEN Fields ELSE Fields \ SecretFields)
          /\ UNCHANGED <<live, captured, saved, runs, damaged, restarted,
                         wrong, corrupt, escaped>>
Tamper == /\ saved # None /\ damaged = 0 /\ damaged' = 1
          /\ UNCHANGED <<live, captured, saved, runs, checked, restarted,
                         wrong, corrupt, escaped, disclosed>>
Repair == /\ damaged = 1 /\ damaged' = 2
          /\ UNCHANGED <<live, captured, saved, runs, checked, restarted,
                         wrong, corrupt, escaped, disclosed>>
Restart == /\ ~restarted /\ restarted' = TRUE
           /\ UNCHANGED <<live, captured, saved, runs, damaged, checked,
                          wrong, corrupt, escaped, disclosed>>
Source == IF runs = 0 THEN captured ELSE IF "Live" \in Mutations THEN live ELSE saved
Run == /\ runs < 2 /\ captured # None
       /\ runs = 0 \/ (saved # None /\ (damaged # 1 \/ ("Stale" \in Mutations /\ checked)))
       /\ runs' = runs + 1
       /\ wrong' = (wrong \/ Source # captured)
       /\ corrupt' = (corrupt \/ (runs = 1 /\ damaged = 1))
       /\ UNCHANGED <<live, captured, saved, damaged, checked, restarted, escaped, disclosed>>
BadMember == /\ saved # None
             /\ \E kind \in MemberKinds :
                  LET accepted == kind = "file" \/ ("Follow" \in Mutations /\ kind = "link")
                      destination == IF kind = "file" THEN "child" ELSE "outside"
                  IN escaped' = (IF accepted THEN escaped \cup {destination} ELSE escaped)
             /\ UNCHANGED <<live, captured, saved, runs, damaged, checked, restarted,
                            wrong, corrupt, disclosed>>
Next == Capture \/ Edit \/ Save \/ Verify \/ Tamper \/ Repair \/ Restart \/ Run \/ BadMember
Spec == Init /\ [][Next]_vars /\ WF_vars(Capture) /\ WF_vars(Save) /\ WF_vars(Repair) /\ WF_vars(Run)
Pinned == ~wrong
Verified == ~corrupt
Confined == escaped \subseteq {"child"}
Private == disclosed \cap SecretFields = {}
Progress == <>(runs = 2)
NoRerun == ~(runs = 2 /\ live # captured /\ restarted /\ damaged = 2 /\ checked
             /\ "child" \in escaped /\ "digest" \in disclosed)
=========================================================================
