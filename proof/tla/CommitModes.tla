------------------------- MODULE CommitModes -------------------------
(*
When the controller may speak, by `CommitMode`.

A decision is first in the controller's memory, then handed to the kernel
(written), then on disk (synced). A crash of the controller loses what is not
written. A power cut of its machine loses any end of what is not synced; the
nodes go on meanwhile, which is the harder case.

  disk   answers and orders wait for the disk
  crash  answers wait for the kernel, orders for the disk
  fast   answers and launches wait for the kernel

An answer tells somebody the number of their job. An order lets a node start a
run, or forget the report of one that is over.

Three fences keep a number and an attempt from being used twice after a power
cut. `floor` is on disk: no number from it on was ever given away. In `fast`,
only the first attempt of a job may overtake the disk, jobs that may have been
started without a trace get a new one, and nothing starts before every node has
said what it runs and has ended what it should not run.
*)
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS Mode, Mutations, MaxSubmits, MaxLog, MaxCrashes, MaxCuts

Nodes == {1, 2}
Step == 2                       \* how far the floor is raised at once
Ids == 1..(MaxSubmits + Step * (MaxCuts + 1))

VARIABLES
    log,        \* decisions: [k, id, att, n, birth]; "again" ends a run and queues its job
    written, synced, floor,
    births,     \* submissions so far; each is a different job, whatever its number
    answered,   \* positions in the log whose answer has been given
    ordered,    \* positions whose order has gone out
    told,       \* <<id, birth>> that people know
    started,    \* every start: [id, att, n, birth], and how often
    running, reports,   \* what the nodes hold
    heard,      \* nodes that have said what they run since the last start
    forgot,     \* runs whose report a node has dropped
    lostCrash, lostCut, \* answers that the controller forgot, by cause
    crashes, cuts, cutting

vars == <<log, written, synced, floor, births, answered, ordered, told, started,
          running, reports, heard, forgot, lostCrash, lostCut, crashes, cuts, cutting>>

Mut(m) == m \in Mutations
Early == Mode # "disk"
Fast == Mode = "fast"

Recs(L, k) == {i \in 1..Len(L) : L[i].k = k}
Subs(L) == {<<L[i].id, L[i].birth>> : i \in Recs(L, "submit")}
IdsOf(L) == {L[i].id : i \in 1..Len(L)}
Max(S) == IF S = {} THEN 0 ELSE CHOOSE x \in S : \A y \in S : x >= y
NextId(L) == Max({Max(IdsOf(L)) + 1, IF Early /\ cuts > 0 /\ ~Mut("no-floor")
                                       THEN floor ELSE 1})
\* The attempt a job is at: one more for each that is over or given up.
Att(L, id) == Cardinality({i \in 1..Len(L) : L[i].id = id /\ L[i].k \in {"again", "bump"}})
Birth(L, id) == L[CHOOSE i \in Recs(L, "submit") : L[i].id = id].birth
Launched(L) == {[id |-> L[i].id, att |-> L[i].att, n |-> L[i].n, birth |-> L[i].birth]
                   : i \in Recs(L, "launch")}
Ends(L) == Recs(L, "end") \cup Recs(L, "again")
Over(L) == {[id |-> L[i].id, att |-> L[i].att, n |-> L[i].n, birth |-> L[i].birth]
                   : i \in Ends(L)}
Expected(L) == Launched(L) \ Over(L)
Pending(L) == {id \in {s[1] : s \in Subs(L)} :
                  /\ \A r \in Launched(L) : r.id # id \/ r.att # Att(L, id)
                  /\ \A i \in Recs(L, "end") : L[i].id # id}
Strays == {r \in running : r.n \in heard /\ r \notin Expected(log)}

Init ==
    /\ log = <<>> /\ written = 0 /\ synced = 0 /\ floor = 1 + Step
    /\ births = 0 /\ answered = {} /\ ordered = {} /\ told = {} /\ started = {}
    /\ running = {} /\ reports = {} /\ heard = Nodes /\ forgot = {}
    /\ lostCrash = {} /\ lostCut = {} /\ crashes = 0 /\ cuts = 0 /\ cutting = FALSE

Room == Len(log) < MaxLog /\ ~cutting
Add(k, id, att, n, birth) ==
    log' = Append(log, [k |-> k, id |-> id, att |-> att, n |-> n, birth |-> birth])

Submit ==
    /\ Room /\ births < MaxSubmits
    /\ births' = births + 1
    /\ Add("submit", NextId(log), 0, 0, births + 1)
    /\ UNCHANGED <<written, synced, floor, answered, ordered, told, started, running,
                   reports, heard, forgot, lostCrash, lostCut, crashes, cuts, cutting>>

Decide ==                   \* the scheduler starts a job somewhere
    /\ Room
    /\ Fast /\ cuts > 0 /\ ~Mut("no-barrier") => heard = Nodes /\ Strays = {}
    /\ \E id \in Pending(log), n \in heard :
          Add("launch", id, Att(log, id), n, Birth(log, id))
    /\ UNCHANGED <<written, synced, floor, births, answered, ordered, told, started,
                   running, reports, heard, forgot, lostCrash, lostCut, crashes, cuts, cutting>>

Write ==                    \* one call hands everything to the kernel
    /\ written < Len(log) /\ written' = Len(log)
    /\ UNCHANGED <<log, synced, floor, births, answered, ordered, told, started, running,
                   reports, heard, forgot, lostCrash, lostCut, crashes, cuts, cutting>>

Sync ==
    /\ synced < written /\ synced' = written
    /\ UNCHANGED <<log, written, floor, births, answered, ordered, told, started, running,
                   reports, heard, forgot, lostCrash, lostCut, crashes, cuts, cutting>>

Raise ==                    \* in the background, and synced before it counts
    /\ Early /\ floor <= Max(IdsOf(log)) + 1 /\ floor + Step \in Ids
    /\ floor' = floor + Step
    /\ UNCHANGED <<log, written, synced, births, answered, ordered, told, started, running,
                   reports, heard, forgot, lostCrash, lostCut, crashes, cuts, cutting>>

Fenced(i) == log[i].id < floor \/ Mut("no-floor")

Answer(i) ==
    /\ i \in Recs(log, "submit") \ answered
    /\ \/ i <= synced
       \/ Early /\ i <= written /\ Fenced(i)
       \/ Mut("answer-unwritten")
    /\ answered' = answered \cup {i}
    /\ told' = told \cup {<<log[i].id, log[i].birth>>}
    /\ UNCHANGED <<log, written, synced, floor, births, ordered, started, running, reports,
                   heard, forgot, lostCrash, lostCut, crashes, cuts, cutting>>

Order(i) ==                 \* and the node starts the run
    /\ i \in Recs(log, "launch") \ ordered
    /\ log[i].n \in heard
    /\ \/ i <= synced
       \/ Fast /\ i <= written /\ Fenced(i) /\ (log[i].att = 0 \/ Mut("early-attempts"))
       \/ Mut("early-orders") /\ i <= written
    /\ ordered' = ordered \cup {i}
    /\ LET r == [id |-> log[i].id, att |-> log[i].att, n |-> log[i].n, birth |-> log[i].birth]
           again == Cardinality({s \in started : s[1].id = r.id /\ s[1].att = r.att})
       IN  /\ running' = running \cup {r}
           /\ started' = started \cup {<<r, again>>}
    /\ UNCHANGED <<log, written, synced, floor, births, answered, told, reports, heard,
                   forgot, lostCrash, lostCut, crashes, cuts, cutting>>

Finish(r) ==
    /\ r \in running /\ running' = running \ {r} /\ reports' = reports \cup {r}
    /\ UNCHANGED <<log, written, synced, floor, births, answered, ordered, told, started,
                   heard, forgot, lostCrash, lostCut, crashes, cuts, cutting>>

TakeReport(r) ==            \* a report is decided on once
    /\ Room /\ r \in reports /\ r.n \in heard /\ r \in Expected(log)
    /\ \E k \in {"end", "again"} : Add(k, r.id, r.att, r.n, r.birth)
    /\ UNCHANGED <<written, synced, floor, births, answered, ordered, told, started, running,
                   reports, heard, forgot, lostCrash, lostCut, crashes, cuts, cutting>>

Confirm(i) ==               \* the node forgets the report
    /\ i \in Ends(log) \ ordered
    /\ i <= synced \/ (Mut("early-confirm") /\ i <= written)
    /\ ordered' = ordered \cup {i}
    /\ LET r == [id |-> log[i].id, att |-> log[i].att, n |-> log[i].n, birth |-> log[i].birth]
       IN  reports' = reports \ {r} /\ forgot' = forgot \cup {r}
    /\ UNCHANGED <<log, written, synced, floor, births, answered, told, started, running,
                   heard, lostCrash, lostCut, crashes, cuts, cutting>>

\* What a controller finds when it starts again with the first k decisions.
Resume(k, bump) ==
    LET L == SubSeq(log, 1, k)
        gone == {<<s[1], s[2]>> : s \in told} \ Subs(L)
        open == IF bump THEN {id \in Pending(L) : Att(L, id) = 0} ELSE {}
        \* One decision for each job that may have been started without a trace.
        RECURSIVE Bumped(_, _)
        Bumped(M, S) == IF S = {} THEN M ELSE
            LET id == CHOOSE x \in S : TRUE
            IN  Bumped(Append(M, [k |-> "bump", id |-> id, att |-> 0, n |-> 0,
                                  birth |-> Birth(L, id)]), S \ {id})
        New == Bumped(L, open)
    IN  /\ log' = New /\ written' = Len(New) /\ synced' = Len(New)
        /\ answered' = {i \in answered : i <= k}
        /\ ordered' = {i \in ordered : i <= k}
        /\ heard' = {}
        /\ told' = told
        /\ gone = gone

Gone(k) == told \ Subs(SubSeq(log, 1, k))

Crash ==                    \* of the process: what the kernel has survives
    /\ crashes < MaxCrashes /\ crashes' = crashes + 1
    /\ lostCrash' = lostCrash \cup (Gone(written) \ lostCut)
    /\ Resume(written, FALSE)
    /\ UNCHANGED <<floor, births, started, running, reports, forgot, lostCut, cuts, cutting>>

PowerCut ==                 \* the kernel may have synced more than it was asked to
    /\ cuts < MaxCuts /\ cuts' = cuts + 1
    /\ \E k \in synced..written :
          /\ lostCut' = lostCut \cup Gone(k)
          /\ Resume(k, Fast /\ ~Mut("no-bump"))
    /\ UNCHANGED <<floor, births, started, running, reports, forgot, lostCrash, crashes, cutting>>

Hello(n) ==                 \* from then on a run it should not have is a stray
    /\ n \notin heard /\ heard' = heard \cup {n}
    /\ reports' = {r \in reports : r.n # n \/ r \in Launched(log)}
    \* An order that went out and did not arrive is given again, one that did is not.
    /\ ordered' = ordered \cup {i \in Recs(log, "launch") :
                      \E r \in running \cup reports :
                          r = [id |-> log[i].id, att |-> log[i].att, n |-> log[i].n,
                               birth |-> log[i].birth]}
    /\ UNCHANGED <<log, written, synced, floor, births, answered, told, started, running,
                   forgot, lostCrash, lostCut, crashes, cuts, cutting>>

EndStray(r) ==              \* which takes its time
    /\ r \in Strays /\ running' = running \ {r}
    /\ UNCHANGED <<log, written, synced, floor, births, answered, ordered, told, started,
                   reports, heard, forgot, lostCrash, lostCut, crashes, cuts, cutting>>

Next ==
    \/ Submit \/ Decide \/ Write \/ Sync \/ Raise \/ Crash \/ PowerCut
    \/ \E i \in 1..Len(log) : Answer(i) \/ Order(i) \/ Confirm(i)
    \/ \E r \in running : Finish(r) \/ EndStray(r)
    \/ \E r \in reports : TakeReport(r)
    \/ \E n \in Nodes : Hello(n)
    \/ UNCHANGED vars                 \* the bounds above are reached

Fairness == WF_vars(Write) /\ WF_vars(Sync) /\ WF_vars(Raise)
            /\ \A i \in 1..MaxLog : WF_vars(Answer(i))
Spec == Init /\ [][Next]_vars /\ Fairness

-----------------------------------------------------------------------------
TypeOK == synced <= written /\ written <= Len(log) /\ floor \in Ids

\* Whoever was told of a job finds it again after any crash of the controller.
CrashSafe == lostCrash = {}
\* In `disk` also after a power cut.
DiskSafe == Mode = "disk" => lostCut = {}
\* A number that somebody knows, or that ran, never means another job.
NoReuse == \A x, y \in told \cup {<<s[1].id, s[1].birth>> : s \in started} :
              x[1] = y[1] => x[2] = y[2]
\* No attempt is started twice, and no two attempts of a job run side by side.
StartedOnce == \A s \in started : s[2] = 0
OneAtATime == \A r, s \in running : r.id = s.id => r = s
\* Unless launches may overtake the disk, every run is one the controller remembers.
Remembered == ~Fast => \A r \in running : r \in Launched(log)
\* A report is dropped only when the end of the run is on disk.
KeptReports == \A r \in forgot : \E i \in 1..synced :
                  log[i].k \in {"end", "again"} /\ log[i].id = r.id /\ log[i].att = r.att

\* Everybody gets an answer in the end.
Answered == \A i \in 1..MaxLog :
               (i <= Len(log) /\ log[i].k = "submit") ~> (i \in answered \/ i > Len(log)
                                                          \/ log[i].k # "submit")
\* To be reached: an answer that came before the disk, and a launch.
NoEarlyAnswer == ~\E i \in answered : i > synced
NoEarlyLaunch == ~\E i \in ordered : i > synced /\ log[i].k = "launch"
=============================================================================
