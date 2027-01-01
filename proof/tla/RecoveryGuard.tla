------------------------ MODULE RecoveryGuard ------------------------
(*
An online snapshot copies the marker. The live log can advance after that
instant. Only the originating (boot, directory) may replay its volatile tail.
A later generation can supersede a reader before it tries to retire the files.
A disconnected worker can time out while still running a lost first attempt.
*)
EXTENDS Naturals, FiniteSets
CONSTANT Mutations
Mut(name) == name \in Mutations
VARIABLES snapshot, written, boot, directory, generation, phase, seen, removed,
          healthy, heard, strays, timeout, launched
vars == <<snapshot, written, boot, directory, generation, phase, seen, removed,
          healthy, heard, strays, timeout, launched>>
Nodes == {1, 2}
Original == boot = 1 /\ directory = 1
Readable == Original \/ Mut("copy-reads")
SameGeneration == generation = 1 \/ Mut("stale-reader")

Init == /\ snapshot = 1 /\ written = 1
        /\ boot \in {1,2} /\ directory \in {1,2}
        /\ generation = 1 /\ phase = "closed"
        /\ seen = 0 /\ removed = FALSE /\ healthy \in BOOLEAN
        /\ heard = {} /\ strays \in SUBSET Nodes /\ timeout = {} /\ launched = FALSE

Advance == /\ phase = "closed" /\ written = 1
           /\ written' = 2
           /\ UNCHANGED <<snapshot, boot, directory, generation, phase, seen,
                          removed, healthy, heard, strays, timeout, launched>>
Read == /\ phase = "closed"
        /\ phase' = IF healthy \/ ~Readable \/ Mut("bad-header")
                       THEN "read" ELSE "refused"
        /\ seen' = IF Readable /\ healthy THEN written ELSE snapshot
        /\ UNCHANGED <<snapshot, written, boot, directory, generation, removed,
                       healthy, heard, strays, timeout, launched>>
Replace == /\ phase = "read" /\ generation = 1
           /\ generation' = 2
           /\ UNCHANGED <<snapshot, written, boot, directory, phase, seen, removed,
                          healthy, heard, strays, timeout, launched>>
Retire == /\ phase = "read"
          /\ removed' = ((Original \/ Mut("copy-removes")) /\ SameGeneration)
          /\ phase' = "done"
          /\ UNCHANGED <<snapshot, written, boot, directory, generation, seen,
                         healthy, heard, strays, timeout, launched>>
Worker(n) ==
    /\ ~launched
    /\ \/ /\ n \notin heard /\ heard' = heard \cup {n} /\ UNCHANGED <<strays, timeout>>
       \/ /\ n \notin heard /\ n \notin timeout /\ timeout' = timeout \cup {n}
          /\ UNCHANGED <<heard, strays>>
       \/ /\ n \in heard \cap strays /\ strays' = strays \ {n} /\ UNCHANGED <<heard, timeout>>
    /\ UNCHANGED <<snapshot, written, boot, directory, generation, phase, seen,
                   removed, healthy, launched>>
Launch ==
    /\ ~launched /\ phase = "done"
    /\ (heard = Nodes \/ (Mut("timeout") /\ heard \cup timeout = Nodes))
    /\ strays \cap heard = {}
    /\ launched' = TRUE
    /\ UNCHANGED <<snapshot, written, boot, directory, generation, phase, seen, removed,
                   healthy, heard, strays, timeout>>
Next == Advance \/ Read \/ Replace \/ Retire \/ Launch
        \/ (\E n \in Nodes : Worker(n)) \/ UNCHANGED vars
Spec == Init /\ [][Next]_vars

PointInTime == phase # "closed" /\ ~Original => seen = snapshot
OwnedCleanup == removed => Original
FreshCleanup == removed => generation = 1
FailClosed == Original /\ ~healthy => phase \in {"closed", "refused"}
NoOverlap == launched => strays = {}
Confirmed == launched => heard = Nodes
OriginalReplay == Original /\ healthy /\ phase # "closed" => seen = written
ReachedLaunch == ~launched
======================================================================
