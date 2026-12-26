------------------------------ MODULE Purr ------------------------------
(*
The controller of Core.tla in its world: a log of which a prefix is on disk,
effects that leave only when their events are durable, one connection per node
that can break and lose what is in flight, node daemons with a spool, shepherds
that outlive them, clients, operators and faults.

The parts that are not crates/core are the contract the other parts must keep:

  controller process (ctld)
    - releases the effects of a batch only after its events are durable, and
      batches in the order they were made, also batches without events;
    - appends a batch as a whole or not at all;
    - sends to the connection of the last Accept it carried out; what cannot be
      sent is dropped;
    - reports NodeLost for every node connection that ends, also one whose
      Accept it has not carried out yet, after the messages read from it;
    - hands a node's messages to the core in the order they arrived;
    - on recovery derives the history records from the log again, keyed by
      (job, attempt).

  node daemon and shepherd
    - records a run in the spool before starting it, and ignores an order for a
      run it has recorded. It does not wait for the disk: a crash of the daemon
      loses nothing, a reboot may lose any of what was written just before;
    - after saying hello on a new connection never reads an older one;
    - lists as running every recorded run without an exit record, started or
      not, and as finished every exit record that was not confirmed;
    - at start, turns a record that has no live process and no exit record into
      a report "lost"; a daemon with an empty spool kills every job cgroup it
      finds before it says hello;
    - forgets a run only on Confirm; answers End for a run it does not know
      with a report; Freeze and Limit may arrive more than once;
    - ends a run of srun and reports it when srun goes away or does not come;
    - told to end a run because its client has gone, says so in the report only
      if there was something left to end.
    - told to make room (Yield), reports the guest as having left only from the
      node that speaks for the job and if something was left to end; it may send
      a guest away by itself, from any node of it.

Each of these is a mutation that makes TLC find what goes wrong without it.

A controller action takes s, the runs a scheduling pass starts in the same
batch (the model leaves it empty and schedules with Schedule; the trace check
of Trace.tla fills it in).
*)
EXTENDS Core

CONSTANTS
    Endless,        \* jobs whose processes end only when they are told to
    Crashes, Breaks, DaemonCrashes, Reboots, SpoolLosses, LaunchFailures,
    Cancels, Requeues, ClientDeaths, AdminOps, Suspends,   \* how often at most
    Failures,       \* how often processes end in failure by themselves, at most
    Evictions,      \* how often a guest is told or made to leave, at most
    MaxPend,        \* batches that may wait for the disk at once
    MaxAtt,         \* highest attempt the fault budgets can reach
    AllowFalseDown  \* a node may be declared down while it is merely cut off

VARIABLES
    st, vol, bad,   \* the controller: state, volatile state, contradiction seen
    disk, pend,     \* the durable events replayed, and the batches not yet synced
    rel,            \* per node: the connection of the last released Accept
    net,            \* per node: the node's connection and what is in flight
    node,           \* per node: daemon, spool and shepherds
    cli,            \* per job: whether its client is there
    ghost,          \* history of what happened, for the properties
    left            \* fault and request budgets still unspent

vars == <<st, vol, bad, disk, pend, rel, net, node, cli, ghost, left>>

Attempts == 0..MaxAtt
Ordinals == 1..Cardinality(Nodes)

-----------------------------------------------------------------------------
(* The start: both nodes registered, nothing submitted *)

InitLog == [i \in Ordinals |-> NodeSeen(i, 0, 0)]

(* History the properties need. The d fields record what the durable log holds:
   recovery only needs the replayed state (disk), and keeping the whole ordered
   log would tell apart states that differ in nothing else. *)
NoGhost == [hist |-> {}, hdup |-> FALSE, acked |-> {}, ackedSub |-> {}, cancelAcked |-> {},
            reqd |-> {}, exec |-> {}, twice |-> FALSE, forgot |-> {},
            dStarted |-> {}, dDone |-> {}, dFinished |-> {}, dConcluded |-> {},
            scripts |-> {}, rerun |-> FALSE,
            \* what happened on the nodes, as <<node, job, attempt>>: processes that
            \* ended by themselves (in failure), runs a node ended because the client
            \* had gone; and runs the controller recorded as lost or not launched
            selfDone |-> {}, selfFailed |-> {}, blamedOn |-> {}, lostOn |-> {},
            \* runs a node ended to make room, told to or by itself
            awayOn |-> {},
            \* and, when a job ended: cancelled because of its client, a result kept
            \* although the run was being ended for its client, a COMPLETED that the
            \* nodes do not bear out
            byClient |-> {}, kept |-> {}, falsely |-> FALSE,
            \* runs of tied jobs that were ended because their clients had gone
            \* and the runs during which this controller saw them go
            abandoned |-> {}, gone |-> {}]

BlankDaemon == [up |-> TRUE, open |-> {}, done |-> {}, shep |-> {}, todo |-> {},
                frozen |-> {}, killed |-> {}, sent |-> {}, epoch |-> 0, boot |-> 0,
                blamed |-> {},      \* killed runs that will report their client gone
                leaving |-> {}]     \* killed runs that will report that they left

Init ==
    /\ st = Replay(EmptyState, InitLog)
    /\ vol = [NoVol EXCEPT !.link = [n \in Nodes |-> 1]]
    /\ bad = FALSE
    /\ disk = Replay(EmptyState, InitLog) /\ pend = <<>>
    /\ rel = [n \in Nodes |-> 1]
    /\ net = [n \in Nodes |-> [conn |-> 1, last |-> 1, cut |-> FALSE,
                             down |-> <<>>, up |-> <<>>, old |-> <<>>]]
    /\ node = [n \in Nodes |-> BlankDaemon]
    /\ cli = [j \in Jobs |-> "none"]
    /\ ghost = NoGhost
    /\ left = [crash |-> Crashes, break |-> Breaks, dcrash |-> DaemonCrashes,
               reboot |-> Reboots, spool |-> SpoolLosses, badlaunch |-> LaunchFailures,
               cancel |-> Cancels, requeue |-> Requeues, client |-> ClientDeaths,
               admin |-> AdminOps, suspend |-> Suspends, fail |-> Failures, evict |-> Evictions]

-----------------------------------------------------------------------------
(* Effects, carried out by the controller process *)

Env(n1, g1) == [rel |-> rel, net |-> n1, ghost |-> g1]

RECURSIVE Deliver(_, _)
Deliver(env, eff) ==
    IF eff = <<>> THEN env
    ELSE LET f == Head(eff)
             e2 ==
               CASE f.f = "accept" -> [env EXCEPT !.rel[f.n] = f.c]
                 [] f.f = "send" ->
                       IF /\ env.rel[f.n] # NoConn /\ env.rel[f.n] = env.net[f.n].conn
                          /\ ~env.net[f.n].cut
                       THEN [env EXCEPT !.net[f.n].down = Append(@, f.m)]
                       ELSE env                                    \* dropped
                 [] f.f = "record" ->
                       [env EXCEPT !.ghost.hdup = @ \/ R(f.j, f.a) \in env.ghost.hist,
                                   \* accounting is where a user reads how a job ended
                                   !.ghost.acked =
                                       IF f.last THEN @ \cup {[j |-> f.j, a |-> f.a, s |-> f.s]}
                                       ELSE @,
                                   !.ghost.hist = @ \cup {R(f.j, f.a)}]
                 [] f.f = "submitted" -> [env EXCEPT !.ghost.ackedSub = @ \cup {f.j}]
                 [] f.f = "finished" ->
                       [env EXCEPT !.ghost.acked = @ \cup {[j |-> f.j, a |-> f.a, s |-> f.s]}]
                 [] f.f = "reply" ->
                       IF f.op = "cancel" /\ f.ok
                       THEN [env EXCEPT !.ghost.cancelAcked = @ \cup {R(f.j, f.a)}]
                       ELSE env
         IN Deliver(e2, Tail(eff))

\* The context of one input, and what happens with its result.
Ctx == [st |-> st, vol |-> vol, ev |-> <<>>, eff |-> <<>>, bad |-> bad]
CanStep == Len(pend) < MaxPend

RECURSIVE Starts(_, _)
Starts(c, s) ==             \* the starts a pass decided, each of which must be legal
    IF s = <<>> THEN c
    ELSE IF CanStart(c, Head(s).j, Head(s).n)
         THEN Starts(StartRun(c, Head(s).j, Head(s).n), Tail(s))
         ELSE [c EXCEPT !.bad = TRUE]

Commit(c, n1, g1) ==
    /\ st' = c.st /\ vol' = c.vol /\ bad' = c.bad
    /\ UNCHANGED disk
    /\ IF \/ Mut("early-release")
          \/ Mut("confirm-jumps-queue") /\ c.ev = <<>>
       THEN LET env == Deliver(Env(n1, g1), c.eff)
            IN /\ rel' = env.rel /\ net' = env.net /\ ghost' = env.ghost
               /\ pend' = IF c.ev = <<>> THEN pend
                          ELSE Append(pend, [ev |-> c.ev, eff |-> <<>>])
       ELSE /\ rel' = rel /\ net' = n1 /\ ghost' = g1
            /\ pend' = IF c.ev = <<>> /\ c.eff = <<>> THEN pend
                       ELSE Append(pend, [ev |-> c.ev, eff |-> c.eff])

\* Events reaching the disk: replayed into disk and noted in the history.
RECURSIVE Persist(_, _)
Persist(p, evs) ==          \* p is [disk, ghost]
    IF evs = <<>> THEN p
    ELSE LET e == Head(evs)
             g == p.ghost
             g1 == CASE e.e = "started" ->
                        [g EXCEPT !.dStarted = @ \cup {<<n, e.j, e.a>> : n \in e.n}]
                     [] e.e = "ending" /\ e.c = "clientgone" /\ e.j \in Tied ->
                        [g EXCEPT !.abandoned = @ \cup {R(e.j, e.a)}]
                     [] e.e = "nodedone" ->
                        LET J == p.disk.job[e.j] IN
                        [g EXCEPT !.dDone = @ \cup {<<e.n, e.j, e.a>>},
                                  \* a batch script that finished by itself
                                  !.scripts =
                                      IF /\ Batch(e.j) /\ Over(e.x)
                                         /\ J.ending \in {"none", "yield", "clientgone"}
                                         /\ J.nend \notin {"lost", "badnode"}
                                         /\ e.n = Min(J.alloc)
                                      THEN @ \cup {R(e.j, e.a)} ELSE @,
                                  !.lostOn =
                                      IF e.x \in {"lost", "badnode"}
                                      THEN @ \cup {<<e.n, e.j, e.a>>} ELSE @]
                     [] e.e = "finished" ->
                        LET J == p.disk.job[e.j]
                            \* a run that had started is cancelled by nobody's cancel:
                            \* then it is because of its client
                            because == /\ e.s = "cancelled" /\ J.alloc # {}
                                       /\ J.ending \notin {"cancel", "requeue"}
                            \* left: this controller had seen the client go; again: the
                            \* run would have been queued again otherwise; failed: a
                            \* node was lost or failed it, or was taken from it
                            run == [r |-> R(e.j, e.a), alloc |-> J.alloc,
                                    left |-> R(e.j, e.a) \in g.gone,
                                    again |-> WouldRequeue([st |-> p.disk], e.j),
                                    failed |-> J.ending = "nodefail"
                                               \/ \E n \in J.alloc : <<n, e.j, e.a>> \in g.lostOn]
                            kept == J.ending = "clientgone" /\ e.s \in {"completed", "failed"}
                            ok(n) == /\ <<n, e.j, e.a>> \in g.selfDone
                                     /\ <<n, e.j, e.a>> \notin g.selfFailed
                            \* what speaks for the job ran to a successful end: the
                            \* script, every task of an srun, the allocation of an
                            \* salloc unless its command gave it back
                            real == CASE Batch(e.j) -> ok(Min(J.alloc))
                                      [] e.j \in Srun -> \A n \in J.alloc : ok(n)
                                      [] OTHER -> J.ending = "released"
                                                  \/ \E n \in J.alloc : ok(n)
                        IN [g EXCEPT !.falsely = @ \/ (e.s = "completed" /\ ~real),
                                     !.dFinished = @ \cup {[j |-> e.j, a |-> e.a, s |-> e.s]},
                                     !.dConcluded = @ \cup {R(e.j, e.a)},
                                     !.byClient = IF because THEN @ \cup {run} ELSE @,
                                     !.kept = IF kept
                                              THEN @ \cup {[r |-> run.r, alloc |-> J.alloc, s |-> e.s]}
                                              ELSE @]
                     [] e.e = "requeued" ->
                        LET J == p.disk.job[e.j]
                            \* the script ran to its end on its node, and no node
                            \* failed or was taken from it and nobody asked for another
                            over == /\ J.alloc # {} /\ <<Min(J.alloc), e.j, e.a>> \in g.selfDone
                                    /\ ~\E n \in J.alloc : <<n, e.j, e.a>> \in g.lostOn
                                    /\ J.ending \notin {"requeue", "nodefail"}
                        IN [g EXCEPT !.dConcluded = @ \cup {R(e.j, e.a)},
                                     !.rerun = @ \/ (R(e.j, e.a) \notin g.reqd
                                                  /\ (R(e.j, e.a) \in g.scripts \/ over))]
                     [] OTHER -> g
         IN Persist([disk |-> Apply(p.disk, e), ghost |-> g1], Tail(evs))

Release ==                  \* the oldest batch is synced; its effects happen
    /\ pend # <<>>
    /\ LET p == Persist([disk |-> disk, ghost |-> ghost], Head(pend).ev)
           env == Deliver(Env(net, p.ghost), Head(pend).eff)
       IN /\ disk' = p.disk
          /\ rel' = env.rel /\ net' = env.net /\ ghost' = env.ghost
    /\ pend' = Tail(pend)
    /\ UNCHANGED <<st, vol, bad, node, cli, left>>

-----------------------------------------------------------------------------
(* The controller process *)

Broken(n, c) == net[n].conn # c \/ net[n].cut

\* The next message a node sent, in order of arrival.
Read(n, s) ==
    /\ CanStep /\ net[n].up # <<>>
    /\ LET x == Head(net[n].up)
           c == IF x.m.m = "hello" THEN Hello(Ctx, x.c, n, x.m)
                ELSE IF vol.link[n] = x.c THEN Report(Ctx, n, x.m.rep)    \* is_link
                     ELSE Ctx
       IN Commit(Starts(c, s), [net EXCEPT ![n].up = Tail(@)], ghost)
    /\ UNCHANGED <<node, cli, left>>

CtlLost(n, s) ==            \* the io loop sees the connection end
    /\ CanStep /\ vol.link[n] # NoConn /\ Broken(n, vol.link[n])
    /\ \A i \in 1..Len(net[n].up) : net[n].up[i].c # vol.link[n]
    /\ Commit(Starts(NodeLost(Ctx, n), s), net, ghost)
    /\ UNCHANGED <<node, cli, left>>

\* Nothing of a run is left on the node or can still appear there.
Dead(n) ==
    /\ node[n].shep = {} /\ node[n].todo = {}
    /\ \A m \in {net[n].down[i] : i \in 1..Len(net[n].down)}
              \cup {net[n].old[i] : i \in 1..Len(net[n].old)} : m.m # "launch"

Silent(n, s) ==             \* SlurmdTimeout has passed since the link was lost
    /\ CanStep /\ vol.armed[n] /\ vol.link[n] = NoConn
    /\ AllowFalseDown \/ Dead(n)
    /\ st.node[n].admin # "down" \/ OnNode(st, n) # {}
    /\ Commit(Starts(SilentTimer(Ctx, n), s), net, ghost)
    /\ UNCHANGED <<node, cli, left>>

\* The controller learns that the last client of a tied job has gone: what it
\* knew of it then, in the context c, noted in g.
GoneIn(c, j, g) ==
    IF j \in Tied /\ Depends(c.st, j) /\ c.st.job[j].s # "absent" /\ ~c.st.job[j].done
    THEN [g EXCEPT !.gone = @ \cup {R(j, c.st.job[j].att)}] ELSE g
Gone(j) == GoneIn(Ctx, j, ghost)

Orphan(j, s) ==             \* the grace for a client after a restart is over
    /\ ~Mut("no-orphan-timer")
    /\ CanStep /\ j \in vol.orphan
    /\ Commit(Starts(OrphanTimer(Ctx, j), s), net, IF j \in vol.owner THEN ghost ELSE Gone(j))
    /\ UNCHANGED <<node, cli, left>>

Schedule(j) ==              \* a scheduling pass starts j
    /\ CanStep
    /\ \E S \in SUBSET Nodes :
          /\ CanStart(Ctx, j, S)
          /\ Commit(StartRun(Ctx, j, S), net, ghost)
    /\ UNCHANGED <<node, cli, left>>

RECURSIVE Events(_)
Events(batches) == IF batches = <<>> THEN <<>> ELSE Head(batches).ev \o Events(Tail(batches))

\* What can survive a crash beyond what is on disk: any number of whole batches
\* that were not released yet (with the mutation, any prefix of their events).
Survivors ==
    IF Mut("torn-batches")
    THEN {SubSeq(Events(pend), 1, k) : k \in 0..Len(Events(pend))}
    ELSE {Events(SubSeq(pend, 1, k)) : k \in 0..Len(pend)}

\* The controller dies and recovers from what survived. No effect of the batches
\* that were waiting happens.
Crash ==
    /\ left.crash > 0
    /\ \E evs \in Survivors :
          LET p == Persist([disk |-> disk, ghost |-> ghost], evs)
              c == Recover(p.disk)
          IN /\ st' = c.st /\ vol' = c.vol /\ bad' = c.bad
             /\ disk' = p.disk /\ pend' = <<>>
             /\ rel' = [n \in Nodes |-> NoConn]
             /\ net' = [n \in Nodes |->
                          [net[n] EXCEPT !.cut = net[n].conn # NoConn, !.up = <<>>]]
             \* a client without an answer gives up, or tries again
             /\ cli' = [j \in Jobs |->
                          IF cli[j] = "here" /\ j \notin ghost.ackedSub
                          THEN (IF c.st.job[j].s = "absent" THEN "none" ELSE "gone")
                          ELSE cli[j]]
             \* accounting is derived from the log again on recovery
             \* what this controller had seen of clients going is forgotten
             /\ ghost' = [IF Mut("history-only-from-effects") THEN p.ghost
                          ELSE [p.ghost EXCEPT !.hist = @ \cup p.ghost.dConcluded]
                            EXCEPT !.gone = {}]
    /\ left' = [left EXCEPT !.crash = @ - 1]
    /\ UNCHANGED node

-----------------------------------------------------------------------------
(* Clients and operators *)

Durable(j) == disk.job[j].s # "absent"

ClientSubmit(j, s) ==
    /\ CanStep /\ cli[j] = "none" /\ st.job[j].s = "absent"
    /\ \A i \in Jobs : i < j => st.job[i].s # "absent"
    /\ cli' = [cli EXCEPT ![j] = "here"]
    /\ Commit(Starts(Submit(Ctx, j), s), net, ghost)
    /\ UNCHANGED <<node, left>>

ClientCancel(j, s) ==
    /\ CanStep /\ left.cancel > 0 /\ j \in ghost.ackedSub /\ ~st.job[j].done
    /\ Commit(Starts(Cancel(Ctx, j), s), net, ghost)
    /\ left' = [left EXCEPT !.cancel = @ - 1]
    /\ UNCHANGED <<node, cli>>

ClientRequeue(j, s) ==
    /\ CanStep /\ left.requeue > 0 /\ j \in ghost.ackedSub /\ Batch(j)
    /\ Commit(Starts(UserRequeue(Ctx, j), s), net,
              IF st.job[j].done THEN [ghost EXCEPT !.reqd = @ \cup {R(j, st.job[j].att)}]
              ELSE ghost)
    /\ left' = [left EXCEPT !.requeue = @ - 1]
    /\ UNCHANGED <<node, cli>>

ClientDies(j) ==
    /\ left.client > 0 /\ j \in Watched /\ cli[j] = "here"
    /\ cli' = [cli EXCEPT ![j] = "gone"]
    /\ left' = [left EXCEPT !.client = @ - 1]
    /\ UNCHANGED <<st, vol, bad, disk, pend, rel, net, node, ghost>>

CtlClosed(j, s) ==          \* the io loop sees the client's connection end
    /\ CanStep /\ j \in vol.owner /\ cli[j] = "gone"
    /\ Commit(Starts(Closed(Ctx, j), s), net, Gone(j))
    /\ UNCHANGED <<node, cli, left>>

ClientRelinquish(j, s) ==   \* the command of an salloc ends, and salloc with it
    /\ CanStep /\ j \in Interactive \ Srun /\ cli[j] = "here" /\ j \in ghost.ackedSub
    /\ ~st.job[j].done
    /\ cli' = [cli EXCEPT ![j] = "gone"]
    /\ Commit(Starts(Relinquish(Ctx, j), s), net, ghost)
    /\ UNCHANGED <<node, left>>

ClientReattach(j, s) ==     \* a live client finds its controller again
    /\ CanStep /\ j \in Watched /\ cli[j] = "here" /\ j \in ghost.ackedSub
    /\ j \notin vol.owner /\ st.job[j].s # "absent"
    /\ ~\E x \in ghost.acked : x.j = j                  \* not yet told how it ended
    /\ Commit(Starts(Reattach(Ctx, j), s), net,
              IF st.job[j].done THEN ghost                  \* it is back after all
              ELSE [ghost EXCEPT !.gone = {r \in @ : r.j # j}])
    /\ UNCHANGED <<node, cli, left>>

ClientSuspend(j, on, s) ==  \* an operator stops or continues a job
    /\ CanStep /\ left.suspend > 0 /\ j \in ghost.ackedSub
    /\ st.job[j].s = IF on THEN "running" ELSE "suspended"
    /\ Commit(Starts(SetSuspended(Ctx, j, on), s), net, ghost)
    /\ left' = [left EXCEPT !.suspend = @ - 1]
    /\ UNCHANGED <<node, cli>>

CtlEvict(j, s) ==           \* the scheduler wants what a guest holds
    /\ CanStep /\ left.evict > 0 /\ j \in Guests
    /\ st.job[j].active # {} /\ st.job[j].ending = "none"
    /\ Commit(Starts(Evict(Ctx, j), s), net, ghost)
    /\ left' = [left EXCEPT !.evict = @ - 1]
    /\ UNCHANGED <<node, cli>>

\* An operator who takes a node down that does not answer says it is dead.
Answers(n) == vol.link[n] # NoConn /\ ~Broken(n, vol.link[n])

OpDown(n, s) ==
    /\ CanStep /\ left.admin > 0 /\ st.node[n].admin # "down"
    /\ AllowFalseDown \/ Answers(n) \/ Dead(n)
    /\ Commit(Starts(AdminDown(Ctx, n), s), net, ghost)
    /\ left' = [left EXCEPT !.admin = @ - 1]
    /\ UNCHANGED <<node, cli>>

OpDrain(n, s) ==
    /\ CanStep /\ left.admin > 0 /\ st.node[n].admin = "up"
    /\ Commit(Starts(AdminDrain(Ctx, n), s), net, ghost)
    /\ left' = [left EXCEPT !.admin = @ - 1]
    /\ UNCHANGED <<node, cli>>

OpResume(n, s) ==           \* sooner or later somebody puts the node back
    /\ CanStep /\ st.node[n].admin # "up"
    /\ Commit(Starts(AdminResume(Ctx, n), s), net, ghost)
    /\ UNCHANGED <<node, cli, left>>

-----------------------------------------------------------------------------
(* Node daemons and shepherds *)

SetNode(n, N) == node' = [node EXCEPT ![n] = N]

Recorded(N, r) == r \in N.open \/ \E d \in N.done : d.j = r.j /\ d.a = r.a

\* The node speaks for the job: the only node of it that counts when it says a
\* guest left because it was told to, where the script runs.
Speaks(n, r) ==
    r.j \in Interactive \/ n = Min({m \in Nodes : <<m, r.j, r.a>> \in ghost.dStarted})

Recv(n, q) ==               \* the daemon handles the next order, q = "down" or "old"
    /\ node[n].up /\ net[n].conn # NoConn /\ net[n][q] # <<>>
    /\ LET m == Head(net[n][q])
           N == node[n]
           pop == [net EXCEPT ![n][q] = Tail(@)]
       IN CASE m.m = "launch" ->
                 /\ SetNode(n, IF Recorded(N, m.r) THEN N
                               ELSE [N EXCEPT !.open = @ \cup {m.r}, !.todo = @ \cup {m.r}])
                 /\ net' = pop /\ UNCHANGED ghost
            [] m.m = "end" /\ m.r \in N.open /\ m.r \in N.shep ->
                 \* what is being ended already keeps the reason it was given first
                 /\ SetNode(n, [N EXCEPT !.killed = @ \cup {m.r},
                                        !.blamed = IF m.c = "clientgone" /\ m.r \notin N.killed
                                                   THEN @ \cup {m.r} ELSE @,
                                        !.leaving = IF /\ m.c = "yield" /\ m.r \notin N.killed
                                                       /\ Speaks(n, m.r)
                                                    THEN @ \cup {m.r} ELSE @])
                 /\ net' = pop /\ UNCHANGED ghost
            [] m.m = "end" /\ m.r \in N.open /\ m.r \notin N.shep ->    \* not started
                 /\ LET x == CASE m.c = "clientgone" -> "clientgone"
                               [] m.c = "yield" /\ Speaks(n, m.r) -> "yielded"
                               [] OTHER -> "ended"
                    IN /\ SetNode(n, [N EXCEPT !.open = @ \ {m.r}, !.todo = @ \ {m.r},
                                              !.done = @ \cup {Rep(m.r, x)}])
                       /\ ghost' = IF x = "ended" THEN ghost
                                   ELSE IF x = "yielded"
                                   THEN [ghost EXCEPT !.awayOn = @ \cup {<<n, m.r.j, m.r.a>>}]
                                   ELSE [ghost EXCEPT !.blamedOn = @ \cup {<<n, m.r.j, m.r.a>>}]
                 /\ net' = pop
            [] m.m = "end" /\ ~Recorded(N, m.r) ->    \* unknown: answered by a report
                 /\ net' = [pop EXCEPT ![n].up =
                              IF net[n].cut THEN @
                              ELSE Append(@, [c |-> net[n].conn,
                                              m |-> ReportMsg(Rep(m.r, "ended"))])]
                 /\ UNCHANGED <<node, ghost>>
            [] /\ Mut("node-blames-when-over") /\ m.m = "end" /\ m.c = "clientgone"
               /\ \E d \in N.done : d.j = m.r.j /\ d.a = m.r.a ->     \* over already
                 /\ SetNode(n, [N EXCEPT
                                  !.done = {d \in @ : ~(d.j = m.r.j /\ d.a = m.r.a)}
                                           \cup {Rep(m.r, "clientgone")},
                                  !.sent = @ \ {m.r}])
                 /\ net' = pop /\ UNCHANGED ghost
            [] m.m = "freeze" /\ m.r \in N.open ->
                 /\ SetNode(n, [N EXCEPT !.frozen = IF m.on THEN @ \cup {m.r} ELSE @ \ {m.r}])
                 /\ net' = pop /\ UNCHANGED ghost
            [] m.m = "confirm" /\ \E d \in N.done : d.j = m.r.j /\ d.a = m.r.a ->
                 /\ SetNode(n, [N EXCEPT !.done = {d \in @ : ~(d.j = m.r.j /\ d.a = m.r.a)},
                                        !.sent = @ \ {m.r}])
                 /\ ghost' = [ghost EXCEPT !.forgot = @ \cup {<<n, m.r>>}]
                 /\ net' = pop
            [] OTHER ->                               \* nothing to do
                 /\ net' = pop /\ UNCHANGED <<node, ghost>>
    /\ UNCHANGED <<st, vol, bad, disk, pend, rel, cli, left>>

NodeStart(n, r) ==          \* the shepherd of a recorded run is started
    /\ node[n].up /\ r \in node[n].todo
    /\ SetNode(n, [node[n] EXCEPT !.todo = @ \ {r}, !.shep = @ \cup {r}])
    /\ ghost' = [ghost EXCEPT !.twice = @ \/ <<n, r>> \in ghost.exec,
                              !.exec = @ \cup {<<n, r>>}]
    /\ UNCHANGED <<st, vol, bad, disk, pend, rel, net, cli, left>>

LaunchFails(n, r) ==        \* the node cannot start a run, and says so
    /\ left.badlaunch > 0 /\ node[n].up /\ r \in node[n].todo
    /\ SetNode(n, [node[n] EXCEPT !.todo = @ \ {r}, !.open = @ \ {r},
                                  !.done = @ \cup {Rep(r, "badnode")}])
    /\ left' = [left EXCEPT !.badlaunch = @ - 1]
    /\ UNCHANGED <<st, vol, bad, disk, pend, rel, net, cli, ghost>>

\* The processes end, by themselves (successfully or, with fails, not) or because
\* they were told to; the shepherd writes the exit record.
Exit(n, r, fails) ==
    /\ r \in node[n].shep
    /\ r \in node[n].killed \/ (r \notin node[n].frozen /\ r.j \notin Endless)
    /\ fails => r \notin node[n].killed /\ left.fail > 0
    /\ LET x == CASE r \in node[n].blamed -> "clientgone"
                  [] r \in node[n].leaving -> "yielded"
                  [] fails -> "failed"
                  [] OTHER -> "ended"
           t == <<n, r.j, r.a>>
       IN /\ SetNode(n, [node[n] EXCEPT !.shep = @ \ {r}, !.open = @ \ {r},
                                        !.done = @ \cup {Rep(r, x)},
                                        !.frozen = @ \ {r}, !.killed = @ \ {r},
                                        !.blamed = @ \ {r}, !.leaving = @ \ {r}])
          /\ ghost' = [ghost EXCEPT
                         !.selfDone = IF r \in node[n].killed THEN @ ELSE @ \cup {t},
                         !.selfFailed = IF fails THEN @ \cup {t} ELSE @,
                         !.blamedOn = IF x = "clientgone" THEN @ \cup {t} ELSE @,
                         !.awayOn = IF x = "yielded" THEN @ \cup {t} ELSE @]
    /\ left' = IF fails THEN [left EXCEPT !.fail = @ - 1] ELSE left
    /\ UNCHANGED <<st, vol, bad, disk, pend, rel, net, cli>>

ClientLost(n, r) ==         \* a shepherd gives up on its srun: it went, or never came
    /\ r \in node[n].shep /\ r.j \in Srun
    /\ ~Mut("no-client-watch")
    /\ SetNode(n, [node[n] EXCEPT !.shep = @ \ {r}, !.open = @ \ {r},
                                  !.done = @ \cup {Rep(r, "clientgone")},
                                  !.frozen = @ \ {r}, !.killed = @ \ {r},
                                  !.blamed = @ \ {r}, !.leaving = @ \ {r}])
    /\ ghost' = [ghost EXCEPT !.blamedOn = @ \cup {<<n, r.j, r.a>>}]
    /\ UNCHANGED <<st, vol, bad, disk, pend, rel, net, cli, left>>

SendAway(n, r) ==           \* a node sends a guest away by itself
    /\ left.evict > 0 /\ r \in node[n].shep /\ r.j \in Guests /\ r \notin node[n].killed
    /\ SetNode(n, [node[n] EXCEPT !.shep = @ \ {r}, !.open = @ \ {r},
                                  !.done = @ \cup {Rep(r, "yielded")},
                                  !.frozen = @ \ {r}])
    /\ left' = [left EXCEPT !.evict = @ - 1]
    /\ ghost' = [ghost EXCEPT !.awayOn = @ \cup {<<n, r.j, r.a>>}]
    /\ UNCHANGED <<st, vol, bad, disk, pend, rel, net, cli>>

Unsent(n) == {d \in node[n].done : R(d.j, d.a) \notin node[n].sent}

NodeSend(n) ==              \* the daemon reports an exit record
    /\ node[n].up /\ net[n].conn # NoConn /\ Unsent(n) # {}
    /\ LET d == First(Unsent(n))
           r == R(d.j, d.a)
       IN /\ net' = [net EXCEPT ![n].up =
                        IF net[n].cut THEN @
                        ELSE Append(@, [c |-> net[n].conn, m |-> ReportMsg(d)])]
          /\ IF Mut("node-forgets-on-send")
             THEN /\ SetNode(n, [node[n] EXCEPT !.done = @ \ {d}])
                  /\ ghost' = [ghost EXCEPT !.forgot = @ \cup {<<n, r>>}]
             ELSE /\ SetNode(n, [node[n] EXCEPT !.sent = @ \cup {r}])
                  /\ UNCHANGED ghost
    /\ UNCHANGED <<st, vol, bad, disk, pend, rel, cli, left>>

Connect(n) ==               \* a new connection, introduced with a hello
    /\ node[n].up /\ net[n].conn = NoConn
    /\ LET c == net[n].last + 1
           N == node[n]
           h == HelloMsg(N.epoch, N.boot,
                         IF Mut("hello-omits-unstarted") THEN N.shep ELSE N.open, N.done)
       IN /\ net' = [net EXCEPT ![n] =
                       [conn |-> c, last |-> c, cut |-> FALSE,
                        down |-> <<>>,
                        old |-> IF Mut("keep-old-connection") THEN @.old \o @.down ELSE <<>>,
                        up |-> Append(@.up, [c |-> c, m |-> h])]]
          /\ SetNode(n, [N EXCEPT !.sent = {R(d.j, d.a) : d \in N.done}])
    /\ UNCHANGED <<st, vol, bad, disk, pend, rel, cli, ghost, left>>

Notice(n) ==                \* the daemon sees that its connection is dead
    /\ node[n].up /\ net[n].conn # NoConn /\ net[n].cut
    /\ net' = [net EXCEPT ![n].conn = NoConn, ![n].cut = FALSE,
                          ![n].down = <<>>,
                          ![n].old = IF Mut("keep-old-connection") THEN @ \o net[n].down ELSE <<>>]
    /\ SetNode(n, [node[n] EXCEPT !.sent = {}])
    /\ UNCHANGED <<st, vol, bad, disk, pend, rel, cli, ghost, left>>

DaemonStart(n) ==
    /\ ~node[n].up
    /\ LET N == node[n]
           \* processes without a record: the spool was lost under them
           shep == IF Mut("spool-loss-keeps-processes") THEN N.shep ELSE N.shep \cap N.open
           \* records without a process and without an exit record
           dead == N.open \ N.shep
           M == [N EXCEPT !.up = TRUE, !.shep = shep,
                          !.frozen = @ \cap shep, !.killed = @ \cap shep,
                          !.blamed = @ \cap shep, !.leaving = @ \cap shep]
       IN SetNode(n, CASE Mut("restart-keeps-unstarted") -> M
                       [] Mut("restart-starts-unstarted") -> [M EXCEPT !.todo = dead]
                       [] OTHER -> [M EXCEPT !.open = @ \ dead,
                                             !.done = @ \cup
                                                 {Rep(r, IF Mut("restart-reports-ended")
                                                         THEN "ended" ELSE "lost") : r \in dead}])
    /\ UNCHANGED <<st, vol, bad, disk, pend, rel, net, cli, ghost, left>>

-----------------------------------------------------------------------------
(* Faults *)

OlderThan(q, c) == SelectSeq(q, LAMBDA x : x.c # c)

\* The connection breaks. What the controller has not read is lost; the node may
\* still read what was on its way to it until it notices.
Break(n) ==
    /\ left.break > 0 /\ net[n].conn # NoConn /\ ~net[n].cut
    /\ net' = [net EXCEPT ![n].cut = TRUE, ![n].up = OlderThan(@, net[n].conn)]
    /\ left' = [left EXCEPT !.break = @ - 1]
    /\ UNCHANGED <<st, vol, bad, disk, pend, rel, node, cli, ghost>>

\* The daemon's connection goes with it; what it had sent may still arrive.
DropDaemonSide(n) ==
    \E keep \in BOOLEAN :
       net' = [net EXCEPT ![n].conn = NoConn, ![n].cut = FALSE, ![n].down = <<>>, ![n].old = <<>>,
                          ![n].up = IF keep THEN @ ELSE OlderThan(@, net[n].conn)]

DaemonCrash(n) ==
    /\ left.dcrash > 0 /\ node[n].up
    /\ SetNode(n, [node[n] EXCEPT !.up = FALSE, !.todo = {}, !.sent = {}])
    /\ DropDaemonSide(n)
    /\ left' = [left EXCEPT !.dcrash = @ - 1]
    /\ UNCHANGED <<st, vol, bad, disk, pend, rel, cli, ghost>>

Held(N) == N.open \cup {R(d.j, d.a) : d \in N.done}
Exited(N) == {R(d.j, d.a) : d \in N.done}

\* The machine goes down. Of what the daemon had written shortly before, any part
\* may be missing afterwards: a run's record and all with it (gone), or only its
\* exit record, which leaves a record without a process (unwritten).
Reboot(n, gone, unwritten) ==
    /\ left.reboot > 0
    /\ gone \subseteq Held(node[n]) /\ unwritten \subseteq Exited(node[n]) \ gone
    /\ SetNode(n, [node[n] EXCEPT
                     !.up = FALSE, !.todo = {}, !.sent = {}, !.shep = {},
                     !.frozen = {}, !.killed = {}, !.blamed = {}, !.leaving = {},
                     !.open = (@ \ gone) \cup unwritten,
                     !.done = {d \in @ : R(d.j, d.a) \notin gone \cup unwritten},
                     !.boot = @ + 1])
    /\ DropDaemonSide(n)
    /\ left' = [left EXCEPT !.reboot = @ - 1]
    /\ UNCHANGED <<st, vol, bad, disk, pend, rel, cli, ghost>>

SpoolLoss(n) ==             \* the daemon finds an empty spool when it starts
    /\ left.spool > 0 /\ ~node[n].up
    /\ SetNode(n, [node[n] EXCEPT !.open = {}, !.done = {}, !.epoch = @ + 1])
    /\ left' = [left EXCEPT !.spool = @ - 1]
    /\ UNCHANGED <<st, vol, bad, disk, pend, rel, net, cli, ghost>>

-----------------------------------------------------------------------------

Next ==
    \/ Release
    \/ Crash
    \/ \E n \in Nodes :
          \/ Read(n, <<>>) \/ CtlLost(n, <<>>) \/ Silent(n, <<>>)
          \/ Recv(n, "down") \/ Recv(n, "old") \/ NodeSend(n) \/ Connect(n)
          \/ Notice(n) \/ DaemonStart(n)
          \/ Break(n) \/ DaemonCrash(n) \/ SpoolLoss(n)
          \/ \E gone \in SUBSET Held(node[n]) :
                \E unwritten \in SUBSET (Exited(node[n]) \ gone) : Reboot(n, gone, unwritten)
          \/ OpDown(n, <<>>) \/ OpDrain(n, <<>>) \/ OpResume(n, <<>>)
          \/ \E r \in node[n].todo : NodeStart(n, r) \/ LaunchFails(n, r)
          \/ \E r \in node[n].shep : ClientLost(n, r) \/ \E f \in BOOLEAN : Exit(n, r, f)
          \/ \E r \in node[n].shep : SendAway(n, r)
    \/ \E j \in Jobs :
          \/ ClientSubmit(j, <<>>) \/ Schedule(j) \/ Orphan(j, <<>>)
          \/ ClientCancel(j, <<>>) \/ ClientRequeue(j, <<>>) \/ ClientRelinquish(j, <<>>)
          \/ ClientDies(j) \/ CtlClosed(j, <<>>) \/ ClientReattach(j, <<>>)
          \/ CtlEvict(j, <<>>)
          \/ \E on \in BOOLEAN : ClientSuspend(j, on, <<>>)

Spec == Init /\ [][Next]_vars

\* Everything that is not a fault, a request or a new job happens eventually.
Fairness ==
    /\ WF_vars(Release)
    /\ \A n \in Nodes :
          /\ WF_vars(Read(n, <<>>)) /\ WF_vars(CtlLost(n, <<>>)) /\ WF_vars(Silent(n, <<>>))
          /\ WF_vars(Recv(n, "down")) /\ WF_vars(NodeSend(n)) /\ WF_vars(Connect(n))
          /\ WF_vars(Notice(n)) /\ WF_vars(DaemonStart(n)) /\ WF_vars(OpResume(n, <<>>))
          /\ WF_vars(\E r \in node[n].todo : NodeStart(n, r))
          /\ WF_vars(\E r \in node[n].shep : Exit(n, r, FALSE))
          /\ WF_vars(\E r \in node[n].shep : cli[r.j] = "gone" /\ ClientLost(n, r))
    /\ \A j \in Jobs :
          /\ WF_vars(ClientSubmit(j, <<>>)) /\ WF_vars(Schedule(j)) /\ WF_vars(Orphan(j, <<>>))
          /\ WF_vars(CtlClosed(j, <<>>)) /\ WF_vars(ClientReattach(j, <<>>))

FairSpec == Spec /\ Fairness

-----------------------------------------------------------------------------
(* Safety *)

\* Output::fatal is never set: no event the code emits contradicts the state.
NoFatal == ~bad

\* A node acts on a run only if the durable log holds its start.
RunsOnlyIfLogged ==
    \A n \in Nodes : \A r \in node[n].open \cup node[n].shep : <<n, r.j, r.a>> \in ghost.dStarted

\* A job id a client was told is in the durable log.
AckedSubmitDurable == \A j \in ghost.ackedSub : Durable(j)

\* An acknowledged end is durable and never changes, except by a requeue
\* somebody asked for.
AckedEndStable ==
    \A x \in ghost.acked :
        /\ x \in ghost.dFinished
        /\ \/ st.job[x.j].att = x.a /\ st.job[x.j].done /\ st.job[x.j].s = x.s
           \/ R(x.j, x.a) \in ghost.reqd

\* At most one attempt of a job executes at any time.
OneAttempt ==
    \A j \in Jobs :
        Cardinality({r.a : r \in {q \in UNION {node[n].shep : n \in Nodes} : q.j = j}}) <= 1

\* The controller never books a node twice, ...
NeverOverbooked == \A n \in Nodes : Cardinality(OnNode(st, n)) <= Cap
\* ... and a new run starts on a node only when the old one is gone from it.
NotOversubscribed == \A n \in Nodes : Cardinality(node[n].shep) <= Cap

\* No order to launch is carried out twice.
LaunchedOnce == ~ghost.twice

\* Every attempt that ended has exactly one record once its effects are out.
OneRecord ==
    /\ ~ghost.hdup
    /\ pend = <<>> => ghost.dConcluded \subseteq ghost.hist

\* A node forgets a run only when the end of its share is durable.
NoReportLost ==
    \A x \in ghost.forgot :
        <<x[1], x[2].j, x[2].a>> \in ghost.dDone \/ x[2] \in ghost.dConcluded

\* A job that is neither waiting nor over holds something.
NoZombie ==
    \A j \in Jobs :
        st.job[j].s # "absent" /\ ~st.job[j].done /\ st.job[j].active = {}
            => st.job[j].s = "pending"

\* A job whose cancellation was accepted is not run again.
NoRestartAfterCancel ==
    \A r \in ghost.cancelAcked : st.job[r.j].att = r.a \/ r \in ghost.reqd

\* A batch script that finished by itself is not run again because of what
\* happened to a node afterwards: not when the controller heard of its end
\* before anything had failed the run, nor when it ran to its end on its node
\* and no node was lost or failed to launch (noted by Persist as the events
\* reach the disk).
ScriptNotRerun == ~ghost.rerun

\* Nothing is recorded as COMPLETED that the nodes do not bear out.
CompletedIsReal == ~ghost.falsely

\* The jobs of clients. What speaks for a job: the script of a batch job, else
\* every node of it.
Speakers(x) == IF Batch(x.r.j) THEN {Min(x.alloc)} ELSE x.alloc

\* A tied job whose clients have gone, during a run that was still going, is not
\* queued again. A controller that dies forgets that it saw them go, unless the
\* run was being ended for it, and ends the job when the grace for its clients is
\* over instead (ClientGoneEnds).
NoRestartAfterClientGone ==
    \A r \in ghost.abandoned \cup ghost.gone : st.job[r.j].att = r.a \/ r \in ghost.reqd

\* The jobs of clients. A job whose processes have all ended by themselves, on
\* nodes that could still say so, is never recorded as cancelled because of its
\* client (unless a node failed the run and nobody waited for another attempt), ...
NotBlamedWhenOver ==
    \A x \in ghost.byClient :
        \/ \E n \in Speakers(x) : \/ <<n, x.r.j, x.r.a>> \notin ghost.selfDone
                                  \/ <<n, x.r.j, x.r.a>> \in ghost.lostOn
        \/ x.left /\ x.failed
\* ... it is recorded so only if some node ended it for that reason or to make
\* room, was lost, or
\* never had it, or if it was to be queued again and its client had gone,
BlameFounded ==
    \A x \in ghost.byClient :
        \/ \E n \in x.alloc : \/ <<n, x.r.j, x.r.a>> \in ghost.blamedOn \cup ghost.lostOn
                              \/ <<n, x.r.j, x.r.a>> \in ghost.awayOn
                              \/ <<n, x.r>> \notin ghost.exec
        \/ x.left /\ x.again
\* what did not run on all of its nodes has no result of its own to keep, ...
UnrunHasNoResult == \A x \in ghost.kept : \A n \in x.alloc : <<n, x.r>> \in ghost.exec
\* ... and a result that is kept is the job's own.
OwnResultKept ==
    \A x \in ghost.kept :
        x.s = IF \E n \in Speakers(x) : <<n, x.r.j, x.r.a>> \in ghost.selfFailed
              THEN "failed" ELSE "completed"

-----------------------------------------------------------------------------
(* Liveness, under Fairness and finitely many faults *)

\* Every job a client was told about ends, or is cancelled.
EveryJobEnds == \A j \in Jobs \ Endless : [](j \in ghost.ackedSub => <>[]st.job[j].done)

\* A cancelled job ends, and its run disappears from its nodes.
CancelledEnds ==
    \A j \in Jobs : \A a \in Attempts :
        [](R(j, a) \in ghost.cancelAcked => <>[]st.job[j].done)
CancelledGone ==
    \A j \in Jobs : \A a \in Attempts :
        [](R(j, a) \in ghost.cancelAcked
             => <>[](\A n \in Nodes : R(j, a) \notin node[n].shep \cup node[n].open))

\* A job whose client is gone ends, if it depends on the client.
ClientGoneEnds ==
    \A j \in Watched :
        [](cli[j] = "gone" /\ Durable(j) => <>[](st.job[j].done \/ st.job[j].untied))

\* In the end the nodes run what the controller thinks they run, stopped or not.
Agree ==
    \A n \in Nodes :
        /\ node[n].shep = {RunOf(st, j) : j \in OnNode(st, n)}
        /\ \A r \in node[n].shep : (r \in node[n].frozen) <=> st.job[r.j].susp
Agreement == <>[]Agree
=============================================================================
