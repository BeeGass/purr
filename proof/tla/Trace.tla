------------------------------- MODULE Trace -------------------------------
(*
Checks that runs of the real controller (crates/core) are behaviours of
Purr.tla. tools/ drives Core with a seeded random environment that follows
the rules of the specification's nodes, network, clients and faults, and writes
every step to TraceData.tla: which action happened and, for a controller step,
the events and effects the real core produced and the jobs its scheduler
started. Here each step must be a step of the specification that produces
exactly those events and effects. A step the specification cannot take is a
deadlock, and TLC shows the trace up to it. The invariants are checked along
the way, so they hold for what the real controller did.
*)
EXTENDS Purr, TraceData, TLC

VARIABLES tr, i        \* which trace, and the next step in it

Step == Traces[tr][i]

TraceInit == Init /\ tr \in 1..Len(Traces) /\ i = 1

\* Says what differs when a controller step does not match.
Same(what, real, spec) ==
    IF real = spec THEN TRUE
    ELSE Print(<<"trace", tr, "step", i, what, "core:", real, "specification:", spec>>, FALSE)

\* The batch a controller step makes: exactly what the real core produced.
Yields(s) ==
    /\ Same("fatal", FALSE, bad')
    /\ IF s.ev = <<>> /\ s.eff = <<>>
       THEN Same("batches", pend, pend')
       ELSE /\ Same("batch count", Len(pend) + 1, Len(pend'))
            /\ Same("events", s.ev, pend'[Len(pend')].ev)
            /\ Same("effects", s.eff, pend'[Len(pend')].eff)

\* A crash after which the first k batches that were waiting are on disk too.
CrashKeeping(k) ==
    /\ Crash
    /\ disk' = Persist([disk |-> disk, ghost |-> ghost], Events(SubSeq(pend, 1, k))).disk

\* Timers due at a tick, in the order the core fires them, and what the controller
\* learns of clients from those of their grace (noted in g, as Orphan does).
RECURSIVE Fire(_, _, _)
Fire(c, g, t) ==
    IF t = <<>> THEN <<c, g>>
    ELSE LET x == Head(t)
             d == IF x.t = "silent"
                  THEN IF c.vol.armed[x.n] /\ c.vol.link[x.n] = NoConn
                       THEN SilentTimer(c, x.n) ELSE [c EXCEPT !.bad = TRUE]
                  ELSE IF x.j \in c.vol.orphan
                       THEN OrphanTimer(c, x.j) ELSE [c EXCEPT !.bad = TRUE]
             h == IF x.t = "orphan" /\ x.j \notin c.vol.owner THEN GoneIn(c, x.j, g) ELSE g
         IN Fire(d, h, Tail(t))

Tick(s) ==
    /\ CanStep
    /\ LET f == Fire(Ctx, ghost, s.timers) IN Commit(Starts(f[1], s.start), net, f[2])
    /\ UNCHANGED <<node, cli, left>>

\* What the controller has not read of a dead daemon's connection may be lost.
Kept(s) == IF s.keep THEN net[s.n].up ELSE OlderThan(net[s.n].up, net[s.n].conn)

Follow(s) ==
    CASE s.act = "submit" -> ClientSubmit(s.j, s.start) /\ Yields(s)
      [] s.act = "cancel" -> ClientCancel(s.j, s.start) /\ Yields(s)
      [] s.act = "requeue" -> ClientRequeue(s.j, s.start) /\ Yields(s)
      [] s.act = "suspend" -> ClientSuspend(s.j, s.on, s.start) /\ Yields(s)
      [] s.act = "down" -> OpDown(s.n, s.start) /\ Yields(s)
      [] s.act = "drain" -> OpDrain(s.n, s.start) /\ Yields(s)
      [] s.act = "resume" -> OpResume(s.n, s.start) /\ Yields(s)
      [] s.act = "closed" -> CtlClosed(s.j, s.start) /\ Yields(s)
      [] s.act = "reattach" -> ClientReattach(s.j, s.start) /\ Yields(s)
      [] s.act = "relinquish" -> ClientRelinquish(s.j, s.start) /\ Yields(s)
      [] s.act = "clientlost" -> ClientLost(s.n, s.r)
      [] s.act = "sendaway" -> SendAway(s.n, s.r)
      [] s.act = "read" ->
            /\ net[s.n].up # <<>> /\ Same("message", s.m, Head(net[s.n].up).m)
            /\ Read(s.n, s.start) /\ Yields(s)
      [] s.act = "lost" -> CtlLost(s.n, s.start) /\ Yields(s)
      [] s.act = "tick" -> Tick(s) /\ Yields(s)
      [] s.act = "release" -> Release
      [] s.act = "crash" -> CrashKeeping(s.k)
      [] s.act = "die" -> ClientDies(s.j)
      [] s.act = "recv" -> Recv(s.n, "down")
      [] s.act = "start" -> NodeStart(s.n, s.r)
      [] s.act = "launchfail" -> LaunchFails(s.n, s.r)
      [] s.act = "exit" -> Exit(s.n, s.r, s.fails)
      [] s.act = "send" -> NodeSend(s.n)
      [] s.act = "connect" -> Connect(s.n)
      [] s.act = "notice" -> Notice(s.n)
      [] s.act = "dstart" -> DaemonStart(s.n)
      [] s.act = "break" -> Break(s.n)
      [] s.act = "dcrash" -> DaemonCrash(s.n) /\ net'[s.n].up = Kept(s)
      [] s.act = "reboot" -> Reboot(s.n, s.gone, s.unwritten) /\ net'[s.n].up = Kept(s)
      [] s.act = "spool" -> SpoolLoss(s.n)

TraceNext ==
    \/ /\ i <= Len(Traces[tr])
       /\ Follow(Step)
       /\ i' = i + 1 /\ tr' = tr
    \/ /\ i > Len(Traces[tr])            \* the whole trace was followed
       /\ UNCHANGED <<vars, tr, i>>

TraceSpec == TraceInit /\ [][TraceNext]_<<vars, tr, i>>

\* Traces that declare no live node down also keep to one attempt at a time.
StrictOneAttempt == Strict[tr] => OneAttempt
=============================================================================
