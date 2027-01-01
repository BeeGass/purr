-------------------------- MODULE QuorumScan --------------------------
(*
The scanner has already bound the store's device and inode after seeing a
regular, nonempty WAL. Two eligible files represent an atomic key and a
positional WAL. A send stands for all its chunks acknowledged by quorum.
A later notification can arrive at any point. Two generations suffice to
exercise the capture race and stale results. A third local write tests
counter exhaustion. There is one scanner and at most one injected fault.
*)
EXTENDS Naturals
CONSTANT Mutations
Last == 2
Files == {"key", "wal"}
FinalFaults == {"Moved", "LostLeader", "Shutdown"}

VARIABLES mode, local, published, confirmed, target, phase, listed, sent, error,
          certified, repaired, raced, replayed
scan == <<target, phase, listed, sent, error>>
history == <<certified, repaired, raced, replayed>>
vars == <<mode, local, published, confirmed, scan, history>>
Dirty == IF local > Last THEN Last ELSE local

Init == /\ mode \in {"AsyncPush","Quorum"}
        /\ local = 0 /\ published = 0 /\ confirmed = 0
        /\ target = 0 /\ phase = "idle" /\ listed = {} /\ sent = {} /\ error = "ok"
        /\ certified = {} /\ repaired = "none" /\ raced = FALSE /\ replayed = FALSE

\* Local persistence is enough for AsyncPush. A quorum wait cannot reuse
\* a saturated generation as evidence for the next write.
Notify == /\ phase # "stopped" /\ local <= Last
          /\ local' = local + 1
          /\ published' = IF mode = "AsyncPush" THEN local' ELSE published
          /\ UNCHANGED <<mode, confirmed, scan, history>>
Publish == /\ mode = "Quorum" /\ published < local
           /\ LET next == published + 1
                  gate == IF next > Last /\ "Saturate" \in Mutations THEN Last ELSE next
              IN /\ confirmed >= gate /\ published' = next
           /\ UNCHANGED <<mode, local, confirmed, scan, history>>

Capture == /\ phase = "idle" /\ confirmed < Dirty
           /\ target' = Dirty /\ phase' = "list" /\ listed' = {} /\ sent' = {}
           /\ UNCHANGED <<mode, local, published, confirmed, error, history>>
Enumerate == /\ phase = "list"
             /\ \E f \in Files \ listed : listed' = listed \cup {f}
             /\ phase' = IF listed' = Files THEN "send" ELSE "list"
             /\ UNCHANGED <<mode, local, published, confirmed, target, sent, error, history>>
Send == /\ phase = "send"
        /\ sent' = IF sent = {} THEN {"key"} ELSE Files
        /\ phase' = IF sent' = Files THEN "check" ELSE "send"
        /\ UNCHANGED <<mode, local, published, confirmed, target, listed, error, history>>

\* Missing and empty paths cannot supply a manifest. An iterator or
\* metadata error can follow a valid entry. A replacement path can even
\* present a plausible WAL, so check identity and authority at completion.
Faults == CASE phase = "list" /\ listed = {} -> {"Missing","Unreadable","Empty","Replaced"}
            [] phase = "list" /\ listed # {} ->
                 {"Iterator","Metadata","NonRegular"} \cup
                 (IF listed = {"key"} THEN {"GoneWal","ZeroWal"} ELSE {})
            [] phase = "send" /\ sent = {} -> {"Read"}
            [] phase = "send" /\ sent # {} -> {"Disappeared","ShortRead","Partial"}
            [] phase = "check" -> FinalFaults
            [] OTHER -> {}
Fail == /\ repaired = "none" /\ error = "ok" /\ error' \in Faults
        /\ phase' = "check"
        /\ UNCHANGED <<mode, local, published, confirmed, target, listed, sent, history>>

\* The evidence set records completed transfers independently of the
\* reported boolean. A named fault mutant misreports that error as success.
Covered == listed = Files /\ sent = Files /\ error \notin FinalFaults
Mark(g) == IF g > confirmed \/ "Regress" \in Mutations THEN g ELSE confirmed
Finish ==
    LET ok == error = "ok" \/ error \in Mutations
        credit == IF "Latest" \in Mutations THEN Dirty ELSE target
    IN /\ phase = "check"
       /\ confirmed' = IF ok THEN Mark(credit) ELSE confirmed
       /\ certified' = IF Covered THEN certified \cup {target} ELSE certified
       /\ raced' = (raced \/ (Covered /\ target < Dirty))
       /\ phase' = CASE error = "ok" -> "idle" [] error = "Shutdown" -> "stopped"
                     [] OTHER -> "retry"
       /\ UNCHANGED <<mode, local, published, target, listed, sent, error, repaired, replayed>>
Restore == /\ phase = "retry" /\ repaired' = error
           /\ error' = "ok" /\ phase' = "idle"
           /\ UNCHANGED <<mode, local, published, confirmed, target, listed, sent,
                          certified, raced, replayed>>

\* Exercise the monotonic mark operation with an old successful result.
Replay == /\ ~replayed /\ certified = {1,2} /\ replayed' = TRUE
          /\ confirmed' = Mark(1)
          /\ UNCHANGED <<mode, local, published, scan, certified, repaired, raced>>
Done == phase = "stopped" \/ (phase = "idle" /\ local > Last /\ confirmed = Last)
Next == Notify \/ Publish \/ Capture \/ Enumerate \/ Send \/ Fail \/ Finish
        \/ Restore \/ Replay \/ (Done /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Capture) /\ WF_vars(Enumerate)
        /\ WF_vars(Send) /\ WF_vars(Finish) /\ WF_vars(Restore)

\* Together Sound and Monotone force the confirmed generation to stay
\* unchanged when a failed scan adds no certificate.
Sound == confirmed = 0 \/ confirmed \in certified
Monotone == \A g \in certified : g <= confirmed
Publication == IF mode = "Quorum" THEN published <= confirmed ELSE published = local
QuorumEvidence == mode = "Quorum" /\ published > 0 => \E g \in certified : published <= g
\* Retry assumes the one transient fault clears. A stopped scanner has
\* no obligation to complete a pending write or wake a successful waiter.
Progress == \A g \in 1..Last : (Dirty >= g) ~> (confirmed >= g \/ phase = "stopped")
NoRecovery == ~(mode = "Quorum" /\ repaired = "Missing" /\ raced /\ replayed
                /\ published = Last /\ confirmed = Last)
NoLocalOnly == ~(mode = "AsyncPush" /\ phase = "retry" /\ error = "Empty"
                 /\ published = 1 /\ confirmed = 0)
=======================================================================
