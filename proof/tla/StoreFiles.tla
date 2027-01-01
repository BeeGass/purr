-------------------------- MODULE StoreFiles --------------------------
(*
What the files of the store hold, and what each kind of failure takes from them.

A commit goes into one of two front files, which are in memory and outlive the
process, and then by way of the writer into the log: written, then synced. Its
record goes into the history, which is not synced with it: a snapshot says how
far the history goes, and what came later is made anew from the log.

With front files an answer waits until a commit is kept there, without them
until it is on disk. `CommitModes.tla` says what may be told then. This module is
about whether a start finds it all again.

A process can end at any step, also while it recovers. A power cut takes the
front files, what is not synced, and the names of files whose directory is not.
An older program may run in between, which knows nothing of the front files.
*)
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS Early, Mutations, MaxCommits, MaxCrashes, MaxCuts, MaxForeign

Limit == 1          \* commits in a front file before the other one is used
Full == 2           \* records in a history file

VARIABLES
    phase,          \* "up", or a step of the recovery
    births,         \* commits so far; each is another one, whatever its number
    parent,         \* of each commit, the one that it was decided after
    mem,            \* what the controller has decided, as a log
    log, synced,    \* the log file, and how much of it is on disk
    told,           \* commits that the writer has called durable
    front, at,      \* two sets of <<number, commit>>, and the one in use
    kept,           \* commits up to here are in a front file or on disk
    hist,           \* history files: [from, to, disk, named]
    snap, cut,      \* the last commit of the snapshot and of the one being made
    base,           \* the log up to here is gone
    answered,       \* commits that somebody was told of
    sworn,          \* those of them that were on disk then
    crashes, cuts, foreign

vars == <<phase, births, parent, mem, log, synced, told, front, at, kept, hist, snap, cut,
          base, answered, sworn, crashes, cuts, foreign>>
files == <<log, synced, hist, snap, base>>
limits == <<crashes, cuts, foreign>>

Mut(m) == m \in Mutations
Max(a, b) == IF a > b THEN a ELSE b
Min(a, b) == IF a < b THEN a ELSE b
Numbers(S) == {x[1] : x \in S}
Top(S) == IF S = {} THEN 0 ELSE CHOOSE t \in Numbers(S) : \A u \in Numbers(S) : t >= u
Last(s) == s[Len(s)]
HistEnd(h) == IF h = <<>> THEN 0 ELSE Last(h).to

Init ==
    /\ phase = "up" /\ births = 0 /\ parent = <<>> /\ mem = <<>> /\ log = <<>> /\ synced = 0
    /\ told = 0 /\ front = <<{}, {}>> /\ at = 1 /\ kept = 0 /\ hist = <<>> /\ snap = 0
    /\ cut = 0 /\ base = 0 /\ answered = 0 /\ sworn = 0
    /\ crashes = 0 /\ cuts = 0 /\ foreign = 0

-----------------------------------------------------------------------------
(* The controller, `Front::keep` *)

Commit ==
    /\ phase = "up" /\ births < MaxCommits
    /\ births' = births + 1
    /\ parent' = Append(parent, IF mem = <<>> THEN 0 ELSE Last(mem))
    /\ mem' = Append(mem, births + 1)
    /\ LET n == Len(mem) + 1
           other == 3 - at
           turn == /\ Cardinality(front[at]) >= Limit
                   /\ Top(front[other]) <= told \/ Mut("turn-early")
           use == IF turn THEN other ELSE at
           before == IF turn THEN {} ELSE front[use]
       IN  \/ /\ Early                  \* kept, if what comes before it is
              /\ Max(kept, told) + 1 = n \/ Mut("keep-over-gap")
              /\ front' = [front EXCEPT ![use] = before \cup {<<n, births + 1>>}]
              /\ at' = use
              /\ kept' = n
           \/ UNCHANGED <<front, at, kept>>     \* there are none, or the write failed
    /\ UNCHANGED <<phase, told, cut, answered, sworn, files, limits>>

Answer ==
    /\ phase = "up" /\ answered < Max(kept, told)
    /\ answered' = Max(kept, told) /\ sworn' = Max(sworn, told)
    /\ UNCHANGED <<phase, births, parent, mem, told, front, at, kept, cut, files, limits>>

-----------------------------------------------------------------------------
(* The writer: write, sync, add to the history, say so *)

Write ==
    /\ phase = "up" /\ Len(log) < Len(mem) /\ told = synced
    /\ \E n \in Len(log) + 1 .. Len(mem) : log' = SubSeq(mem, 1, n)
    /\ UNCHANGED <<phase, births, parent, mem, synced, told, front, at, kept, hist, snap, cut,
                   base, answered, sworn, limits>>

Sync ==
    /\ phase = "up" /\ synced < Len(log) /\ synced' = Len(log)
    /\ UNCHANGED <<phase, births, parent, mem, log, told, front, at, kept, hist, snap, cut,
                   base, answered, sworn, limits>>

\* One more record. A file is made when there is none or the last is full; neither it nor
\* its name is synced.
Recorded(h) ==
    LET n == HistEnd(h)
    IN  IF h = <<>> \/ Last(h).to - Last(h).from >= Full
        THEN Append(h, [from |-> n, to |-> n + 1, disk |-> n, named |-> FALSE])
        ELSE [h EXCEPT ![Len(h)].to = n + 1]

Record ==
    /\ phase = "up" /\ HistEnd(hist) < synced /\ hist' = Recorded(hist)
    /\ UNCHANGED <<phase, births, parent, mem, log, synced, told, front, at, kept, snap, cut,
                   base, answered, sworn, limits>>

Tell ==
    /\ phase = "up" /\ told < synced /\ HistEnd(hist) = synced /\ told' = synced
    /\ UNCHANGED <<phase, births, parent, mem, front, at, kept, cut, answered, sworn, files,
                   limits>>

-----------------------------------------------------------------------------
(* Snapshots, `Writer::start_snapshot` and `Task::write` *)

Cut ==
    /\ phase = "up" /\ cut = 0 /\ told = Len(log) /\ told > snap /\ cut' = told
    /\ UNCHANGED <<phase, births, parent, mem, told, front, at, kept, answered, sworn, files,
                   limits>>

Held(f, upto) == f.named /\ f.disk >= Min(f.to, upto)

SyncHistory ==
    /\ phase = "up" /\ cut > 0
    /\ hist' = [i \in DOMAIN hist |->
                  IF hist[i].from >= cut THEN hist[i]
                  ELSE [hist[i] EXCEPT !.disk = IF Mut("last-file-only") /\ i < Len(hist)
                                                THEN @ ELSE Max(@, hist[i].to),
                                       !.named = @ \/ ~Mut("forget-the-name")]]
    /\ hist' # hist
    /\ UNCHANGED <<phase, births, parent, mem, log, synced, told, front, at, kept, snap, cut,
                   base, answered, sworn, limits>>

Done(h, upto) == \A i \in DOMAIN h : h[i].from < upto =>
                    \/ Held(h[i], upto)
                    \/ Mut("forget-the-name") /\ h[i].disk >= Min(h[i].to, upto)
                    \/ Mut("last-file-only") /\ i < Len(h) /\ h[i].named

Snapshot ==                 \* it is complete, and then the log before it goes
    /\ phase = "up" /\ cut > 0 /\ (Done(hist, cut) \/ Mut("snapshot-first"))
    /\ snap' = cut /\ base' = cut /\ cut' = 0
    /\ UNCHANGED <<phase, births, parent, mem, log, synced, told, front, at, kept, hist,
                   answered, sworn, limits>>

-----------------------------------------------------------------------------
(* Failures *)

Down == phase' = "start" /\ cut' = 0

Crash ==
    /\ crashes < MaxCrashes /\ crashes' = crashes + 1 /\ Down
    /\ UNCHANGED <<births, parent, mem, told, front, at, kept, answered, sworn, files, cuts,
                   foreign>>

PowerCut ==
    /\ cuts < MaxCuts /\ cuts' = cuts + 1 /\ Down
    /\ front' = <<{}, {}>>
    /\ \E n \in synced .. Len(log) : log' = SubSeq(log, 1, n) /\ synced' = n
    \* Of the history at least what was synced is there, under the names that were.
    /\ \E all \in BOOLEAN :
          hist' = IF all THEN [i \in DOMAIN hist |-> [hist[i] EXCEPT !.disk = hist[i].to,
                                                                    !.named = TRUE]]
                  ELSE LET there == SelectSeq(hist, LAMBDA f : f.named)
                       IN  [i \in DOMAIN there |-> [there[i] EXCEPT !.to = there[i].disk]]
    /\ answered' = Min(answered, Max(sworn, 0))
    /\ UNCHANGED <<births, parent, mem, told, at, kept, snap, base, sworn, crashes, foreign>>

-----------------------------------------------------------------------------
(* Recovery, `recover::recover` *)

\* The history up to the snapshot, and then the records of the log.
RECURSIVE Redone(_, _)
Redone(h, n) == IF HistEnd(h) >= n THEN h ELSE Redone(Recorded(h), n)
Cropped(h) == LET some == SelectSeq(h, LAMBDA f : f.from < snap)
              IN  [i \in DOMAIN some |->
                     [some[i] EXCEPT !.to = Min(@, snap), !.disk = Min(@, snap)]]

There == front[1] \cup front[2]
\* They are of the same past: what both have is the same.
Fits == Mut("no-comparison")
        \/ \A x \in There : x[1] \in base + 1 .. Len(log) => log[x[1]] = x[2]
RECURSIVE Longer(_)
Longer(l) == LET next == {x \in There : x[1] = Len(l) + 1}
             IN  IF next = {} THEN l ELSE Longer(Append(l, (CHOOSE x \in next : TRUE)[2]))

CatchUp ==
    /\ phase = "start"
    /\ log' = IF Fits THEN Longer(log) ELSE log
    /\ hist' = Redone(Cropped(hist), Len(log'))
    /\ phase' = "caught-up"
    /\ UNCHANGED <<births, parent, mem, synced, told, front, at, kept, snap, cut, base, answered,
                   sworn, limits>>

\* With this mistake the files go before the log has what is in them.
RemoveFirst ==
    /\ Mut("remove-first") /\ phase = "start" /\ front' = <<{}, {}>> /\ There # {}
    /\ UNCHANGED <<phase, births, parent, mem, told, at, kept, cut, answered, sworn, files,
                   limits>>

SyncLog ==
    /\ phase = "caught-up" /\ synced' = Len(log) /\ phase' = "synced"
    /\ UNCHANGED <<births, parent, mem, log, told, front, at, kept, hist, snap, cut, base,
                   answered, sworn, limits>>

Open ==
    /\ phase = "synced" /\ phase' = "up" /\ front' = <<{}, {}>> /\ at' = 1
    /\ mem' = log /\ told' = Len(log) /\ kept' = Len(log)
    /\ UNCHANGED <<births, parent, cut, answered, sworn, files, limits>>

Foreign ==                  \* an older program starts, decides something and ends
    /\ phase = "start" /\ foreign < MaxForeign /\ births < MaxCommits
    /\ foreign' = foreign + 1 /\ births' = births + 1
    /\ parent' = Append(parent, IF log = <<>> THEN 0 ELSE Last(log))
    /\ log' = Append(log, births + 1) /\ synced' = Len(log')
    /\ hist' = Redone(Cropped(hist), Len(log'))
    \* It has lost what only the front files had, and that is known of such a change.
    /\ answered' = Min(answered, Len(log))
    /\ UNCHANGED <<phase, mem, told, front, at, kept, snap, cut, base, sworn, crashes, cuts>>

Next ==
    \/ Commit \/ Answer \/ Write \/ Sync \/ Record \/ Tell \/ Cut \/ SyncHistory \/ Snapshot
    \/ Crash \/ PowerCut \/ CatchUp \/ RemoveFirst \/ SyncLog \/ Open \/ Foreign
    \/ UNCHANGED vars

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* Whoever was told of a commit finds it after any start. Only a power cut may take what was
\* told before the disk had it.
Found == phase = "up" => Len(mem) >= answered
\* What was on disk when it was told is there after a power cut too.
Sworn == phase # "up" => Len(log) >= sworn
\* A log is one past, never two put together.
OnePast == \A i \in DOMAIN log : parent[log[i]] = (IF i = 1 THEN 0 ELSE log[i - 1])
\* A snapshot says nothing of the history that a power cut could take.
HistoryHeld == \A i \in DOMAIN hist : hist[i].from < snap => Held(hist[i], snap)
\* So every record is there once the log is read again.
HistoryWhole == phase = "up" /\ told = Len(log) => HistEnd(hist) = Len(log)
\* The log goes on where the snapshot ends.
NoGap == base <= snap /\ snap <= synced

\* To be reached.
NeverAhead == ~(phase = "up" /\ answered > synced)
NeverCaughtUp == ~(phase = "caught-up" /\ Len(log) > synced /\ crashes = 1 /\ cuts = 0)
NeverRefused == ~(phase = "start" /\ ~Fits)
=============================================================================
