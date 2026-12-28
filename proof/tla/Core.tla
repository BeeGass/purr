------------------------------- MODULE Core -------------------------------
(*
The controller of purr: an abstraction of crates/core/src/state.rs and
crates/core/src/machine.rs and crates/core/src/machine/{nodes,runs,requests,submit}.rs.

The controller is a function. Every operator takes a context

    [st, vol, ev, eff, bad]

and returns the next one. st is what the events add up to (jobs and nodes).
vol is what a restart forgets (links to nodes, clients of interactive jobs,
armed timers). ev and eff collect the events and effects of the batch in the
order the code produces them. bad records that an event contradicted the state
(Output::fatal). Operators carry the names of the Rust functions.

Guests are abstract: the scheduler may tell one to leave at any time, and a node
may send one away by itself. Left out because they do not touch the protocol:
priorities, dependencies, holds, arrays, partitions, time, size and idle limits
(a run that hits one ends like any other), job scopes (their end is a cancel),
purging finished jobs, log messages, and watchers other than the client of an
interactive or tied job.
*)
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS
    Jobs,           \* job ids 1..n, handed out in this order
    Nodes,          \* node indices 1..m; the lower index has the lower rank in a job
    Interactive,    \* jobs that belong to a client; the others are batch jobs
    Srun,           \* interactive jobs of srun, whose nodes watch the client
                    \* themselves (JobKind::Run); the others are salloc's (Alloc)
    Tied,           \* batch jobs that end when their last client goes (--tied)
    Guests,         \* jobs that may be sent away to make room for others
    Wide,           \* jobs that need two nodes
    NoRequeue,      \* batch jobs submitted with --no-requeue
    RTS,            \* ReturnToService: 0, 1 or 2
    Cap,            \* runs a node can hold at once
    Mutations       \* deliberate faults by name; empty where everything must hold

Mut(m) == m \in Mutations

Width(j) == IF j \in Wide THEN 2 ELSE 1
Batch(j) == j \notin Interactive
Watched == Interactive \cup Tied      \* jobs that have a client who may go
\* The job ends with its client. A tied job that is queued again after it had
\* ended is tied to nobody: whoever waited for it has had an answer.
Depends(st, j) == j \in Interactive \/ (j \in Tied /\ ~st.job[j].untied)
Final(s) == s \notin {"absent", "pending", "running", "suspended"}

Min(S) == CHOOSE x \in S : \A y \in S : x <= y

\* The first of a set of runs or reports, by job and then attempt. The code walks
\* them in this order.
First(S) == CHOOSE x \in S : \A y \in S : x.j < y.j \/ (x.j = y.j /\ x.a <= y.a)

-----------------------------------------------------------------------------
(* Values *)

R(j, a) == [j |-> j, a |-> a]                   \* a run: job and attempt
\* A report: the run and how it ended on a node. "ended" and "failed" mean that
\* the processes ran to their end, successfully or not.
Rep(r, x) == [j |-> r.j, a |-> r.a, x |-> x]
Over(x) == x \in {"ended", "failed"}

\* core::event::Event, reduced to what the protocol needs
Submitted(j) == [e |-> "submitted", j |-> j]
Started(r, S) == [e |-> "started", j |-> r.j, a |-> r.a, n |-> S]
Ending(r, c) == [e |-> "ending", j |-> r.j, a |-> r.a, c |-> c]
NodeDone(r, n, x) == [e |-> "nodedone", j |-> r.j, a |-> r.a, n |-> n, x |-> x]
Finished(r, s) == [e |-> "finished", j |-> r.j, a |-> r.a, s |-> s]
Requeued(r) == [e |-> "requeued", j |-> r.j, a |-> r.a]
NodeSet(n, admin, silent) == [e |-> "nodeset", n |-> n, admin |-> admin, silent |-> silent]
NodeSeen(n, epoch, boot) == [e |-> "nodeseen", n |-> n, epoch |-> epoch, boot |-> boot]
Suspended(j) == [e |-> "suspended", j |-> j]
Resumed(j) == [e |-> "resumed", j |-> j]

\* core::msg::CtlMsg (Welcome is not modelled)
Launch(r) == [m |-> "launch", r |-> r]
EndMsg(r, c) == [m |-> "end", r |-> r, c |-> c]     \* the node acts on the cause
Freeze(r, on) == [m |-> "freeze", r |-> r, on |-> on]
Limit(r) == [m |-> "limit", r |-> r]
Confirm(r) == [m |-> "confirm", r |-> r]

\* core::msg::NodeHello and NodeMsg
HelloMsg(epoch, boot, running, finished) ==
    [m |-> "hello", epoch |-> epoch, boot |-> boot, running |-> running, finished |-> finished]
ReportMsg(rep) == [m |-> "report", rep |-> rep]

\* core::machine::Effect
Accept(n, c) == [f |-> "accept", n |-> n, c |-> c]
\* Effect::History; last says it is the job's end, not an attempt before a requeue
Record(r, s, last) == [f |-> "record", j |-> r.j, a |-> r.a, s |-> s, last |-> last]
News(r, s) == [f |-> "finished", j |-> r.j, a |-> r.a, s |-> s]       \* JobEvent::Finished
SubmitReply(j) == [f |-> "submitted", j |-> j]

-----------------------------------------------------------------------------
(* State, state.rs *)

Absent == [s |-> "absent", att |-> 0, ending |-> "none", alloc |-> {},
           active |-> {}, nend |-> "ended", done |-> FALSE, susp |-> FALSE,
           exit |-> FALSE,              \* some process that counts failed by itself
           untied |-> FALSE]
BlankNode == [admin |-> "up", silent |-> FALSE, seen |-> FALSE, epoch |-> 0, boot |-> 0]
EmptyState == [job |-> [j \in Jobs |-> Absent], node |-> [n \in Nodes |-> BlankNode]]

NoConn == 0
NoVol == [link |-> [n \in Nodes |-> NoConn], strays |-> [n \in Nodes |-> {}],
          armed |-> [n \in Nodes |-> FALSE],          \* a silent timer is running
          owner |-> {}, orphan |-> {},
          abandoned |-> {}]     \* jobs their client left while they were ending

\* What State::apply accepts; everything else is Inconsistent.
CanApply(st, e) ==
    CASE e.e = "submitted" -> st.job[e.j].s = "absent"
      [] e.e = "started" ->
            st.job[e.j].s = "pending" /\ st.job[e.j].att = e.a /\ st.job[e.j].active = {}
      [] e.e = "ending" ->
            /\ st.job[e.j].att = e.a /\ st.job[e.j].active # {}
            \* only a cancellation (or the end of a scope, the same to the model) may
            \* follow another cause, so that a run on its way back to the queue does
            \* not come back. A node obeys the first order to end a run, so no other
            \* cause can replace it: its report answers the first one.
            /\ \/ st.job[e.j].ending = "none" \/ e.c = "cancel"
               \/ Mut("client-cause-replaces") /\ e.c = "clientgone"
      [] e.e = "nodedone" -> st.job[e.j].att = e.a /\ e.n \in st.job[e.j].active
      [] e.e = "finished" ->
            /\ st.job[e.j].s # "absent" /\ st.job[e.j].att = e.a
            /\ st.job[e.j].active = {} /\ ~st.job[e.j].done
      [] e.e = "requeued" ->
            st.job[e.j].s # "absent" /\ st.job[e.j].att = e.a /\ st.job[e.j].active = {}
      [] e.e \in {"nodeset", "nodeseen"} -> TRUE
      [] OTHER -> st.job[e.j].s # "absent"

Apply(st, e) ==
    CASE e.e = "submitted" -> [st EXCEPT !.job[e.j] = [Absent EXCEPT !.s = "pending"]]
      [] e.e = "started" ->
            [st EXCEPT !.job[e.j] = [@ EXCEPT !.s = "running", !.alloc = e.n, !.active = e.n,
                                             !.done = FALSE, !.nend = "ended", !.susp = FALSE,
                                             !.exit = FALSE]]
      [] e.e = "ending" ->
            [st EXCEPT !.job[e.j].ending = e.c,
                       !.job[e.j].s = CASE e.c \in {"cancel", "clientgone"} -> "cancelled"
                                        [] e.c = "nodefail" -> "nodefail"
                                        [] e.c = "yield" -> "preempted"
                                        [] OTHER -> @,
                       \* the command of an salloc speaks for it; here it succeeded
                       !.job[e.j].exit = IF e.c = "released" THEN FALSE ELSE @]
      [] e.e = "nodedone" ->
            LET J == st.job[e.j]
                \* while a run ends because its client went, a lost node (or a failed
                \* launch) cannot say whether it was over before, nor was it over by
                \* itself if the node sent it away; a guest whose client went on its
                \* way out has left all the same
                x == CASE J.ending = "clientgone" /\ e.x \in {"lost", "badnode", "yielded"} ->
                             "clientgone"
                       [] J.ending = "yield" /\ e.x = "clientgone" -> "yielded"
                       [] OTHER -> e.x
                \* a run that is being ended for another reason does not change it for
                \* a node lost, a launch failing, a client going or a guest leaving;
                \* for a guest told to leave, or a run ending for its client, nothing
                \* is too late
                late == CASE J.ending \in {"none", "clientgone"} -> FALSE
                          [] J.ending = "yield" ->
                               Mut("yield-lost-too-late") /\ e.x \in {"lost", "badnode"}
                          [] OTHER -> \/ e.x \in {"lost", "badnode"}
                                      \/ x \in {"clientgone", "yielded"}
                \* what processes did on their own counts, not what ending them did
                byItself == \/ J.ending = "none"
                            \/ J.ending = "yield" /\ Over(e.x)
                            \/ /\ J.ending = "clientgone" /\ Over(e.x)
                               /\ ~Mut("client-end-drops-exit")
                \* for a batch job the first node speaks, where the script runs
                counts == e.j \in Interactive \/ e.n = Min(J.alloc)
                leaderLost == /\ Batch(e.j) /\ e.n = Min(J.alloc)
                              /\ J.nend = "badnode" /\ x = "lost"
                nend == IF leaderLost \/ (J.nend = "ended" /\ (Mut("late-loss-counts") \/ ~late))
                        THEN (IF x = "failed" THEN "ended" ELSE x) ELSE J.nend
                \* a script that ended by itself leaves nothing to take up again,
                \* whatever another node has answered or still will
                over == /\ byItself /\ J.ending # "none"
                        /\ e.j \notin Interactive /\ e.n = Min(J.alloc)
            IN [st EXCEPT !.job[e.j].active = @ \ {e.n},
                          !.job[e.j].ending = IF over THEN "done" ELSE @,
                          !.job[e.j].nend =
                              IF over /\ (\/ nend = "yielded"
                                          \/ nend = "clientgone" /\ ~Mut("sibling-blames-script"))
                              THEN "ended" ELSE nend,
                          !.job[e.j].exit = @ \/ (counts /\ byItself /\ e.x = "failed")]
      [] e.e = "finished" ->
            [st EXCEPT !.job[e.j] = [@ EXCEPT !.s = e.s, !.ending = "none", !.done = TRUE,
                                             !.susp = FALSE]]
      [] e.e = "requeued" ->
            [st EXCEPT !.job[e.j] = [@ EXCEPT !.s = "pending", !.att = @ + 1, !.ending = "none",
                                             !.alloc = {}, !.done = FALSE, !.susp = FALSE,
                                             !.untied = @ \/ st.job[e.j].done]]
      [] e.e = "nodeset" ->
            [st EXCEPT !.node[e.n].admin = e.admin, !.node[e.n].silent = e.silent]
      [] e.e = "nodeseen" ->
            [st EXCEPT !.node[e.n].seen = TRUE, !.node[e.n].epoch = e.epoch,
                       !.node[e.n].boot = e.boot]
      [] e.e = "suspended" -> [st EXCEPT !.job[e.j].s = "suspended", !.job[e.j].susp = TRUE]
      [] e.e = "resumed" -> [st EXCEPT !.job[e.j].s = "running", !.job[e.j].susp = FALSE]

RECURSIVE Replay(_, _)
Replay(st, log) == IF log = <<>> THEN st ELSE Replay(Apply(st, Head(log)), Tail(log))

-----------------------------------------------------------------------------
(* Helpers, machine.rs *)

Emit(c, e) ==
    IF c.bad \/ ~CanApply(c.st, e)
    THEN [c EXCEPT !.bad = TRUE]
    ELSE [c EXCEPT !.st = Apply(c.st, e), !.ev = Append(@, e)]

Eff(c, f) == [c EXCEPT !.eff = Append(@, f)]
Send(c, n, m) == Eff(c, [f |-> "send", n |-> n, m |-> m])
Reply(c, op, j, a, ok) == Eff(c, [f |-> "reply", op |-> op, j |-> j, a |-> a, ok |-> ok])

RunOf(st, j) == R(j, st.job[j].att)
OnNode(st, n) == {j \in Jobs : n \in st.job[j].active}      \* jobs_on

RECURSIVE SendAll(_, _, _)
SendAll(c, S, m) ==
    IF S = {} THEN c ELSE SendAll(Send(c, Min(S), m), S \ {Min(S)}, m)

TellNodes(c, j, m) == SendAll(c, c.st.job[j].active, m)

\* is_usable: in service, connected, and free of runs that must still go (strays)
Usable(c, n) ==
    /\ c.vol.link[n] # NoConn
    /\ c.st.node[n].admin = "up"
    /\ Mut("no-hold") \/ c.vol.strays[n] = {}

-----------------------------------------------------------------------------
(* The life of a run, runs.rs *)

EndRun(c, j, cause) ==                                              \* end
    LET r == RunOf(c.st, j)
    IN TellNodes(Emit(c, Ending(r, cause)), j, EndMsg(r, cause))

TakeOut(c, n, admin, silent) == Emit(c, NodeSet(n, admin, silent))  \* take_out

Finish(c, j, s) ==                                                  \* finish
    LET r == RunOf(c.st, j)
        c2 == Eff(Emit(c, Finished(r, s)), Record(r, s, TRUE))
        c3 == IF j \in c2.vol.owner THEN Eff(c2, News(r, s)) ELSE c2
    IN [c3 EXCEPT !.vol.owner = @ \ {j}]

FinishPending(c, j) == Finish(c, j, "cancelled")                    \* finish_pending

BackToQueue(c, j) ==                                                \* back_to_queue
    LET J == c.st.job[j]
        r == RunOf(c.st, j)
        s == IF Final(J.s) THEN J.s
             ELSE IF J.nend \in {"lost", "badnode"} THEN "nodefail"
             ELSE IF J.nend = "yielded" THEN "preempted" ELSE "cancelled"
        \* a finished job that is requeued has its record already
        c1 == IF J.done /\ ~Mut("record-twice") THEN c ELSE Eff(c, Record(r, s, FALSE))
    IN Emit(c1, Requeued(r))

\* Core::requeues: the run now ending may leave its job to run again, so that a
\* cancellation may still follow and win, and clients who have gone count.
WouldRequeue(c, j) ==
    LET J == c.st.job[j]
        failed == J.ending \in {"nodefail", "yield"} \/ J.nend \in {"lost", "yielded"}
        \* a launch may still fail while a guest is on its way out
        mayNotStart == J.ending = "yield" /\ J.nend = "ended" /\ ~Mut("cancel-misses-launch")
    IN CASE J.ending \in {"none", "cancel", "clientgone"} -> FALSE
         [] J.ending = "requeue" -> TRUE
         [] OTHER -> Batch(j) /\ (\/ failed /\ j \notin NoRequeue
                                 \/ mayNotStart \/ J.nend = "badnode")

Conclude(c, j) ==                                                   \* conclude
    LET J == c.st.job[j]
        \* the client left while the run was ending for something else: nobody
        \* waits for another attempt
        given_up == /\ j \in c.vol.abandoned /\ ~Mut("abandoned-requeued")
                    /\ WouldRequeue(c, j) \/ Mut("abandon-cancels-all")
        d == [c EXCEPT !.vol.abandoned = @ \ {j}]
        \* a cancelled job stays cancelled whatever its nodes went through
        cancelled == J.ending = "cancel"
        failed == ~cancelled /\ (J.ending = "nodefail" \/ J.nend = "lost")
        left == ~cancelled /\ J.nend = "yielded"
        requeue == j \notin NoRequeue
    IN IF given_up THEN Finish(d, j, "cancelled")
       ELSE IF J.ending = "requeue" THEN BackToQueue(d, j)
       ELSE IF Batch(j) /\ left /\ requeue THEN BackToQueue(d, j)
       ELSE IF Batch(j) /\ (\/ failed /\ requeue
                            \/ J.nend = "badnode" /\ ~cancelled)
            THEN BackToQueue(d, j)
       ELSE Finish(d, j,
              IF \/ cancelled \/ J.nend = "clientgone"
                 \/ J.ending = "clientgone" /\ Mut("client-cause-cancels") THEN "cancelled"
              ELSE IF failed THEN "nodefail"
              ELSE IF J.nend = "yielded" THEN "preempted"
              ELSE IF J.nend = "badnode" THEN "nodefail"
              ELSE IF J.exit THEN "failed"
              ELSE "completed")

\* node_done: one node says, or the controller concludes, that a run is over there.
NodeDoneOn(c, n, rep) ==
    LET j == rep.j
        J == c.st.job[j]
    IN IF J.s = "absent" \/ J.att # rep.a THEN c
       ELSE IF n \notin J.alloc \/ (n \notin J.active /\ ~Mut("no-active-check")) THEN c
       ELSE LET c0 == IF rep.x = "badnode" THEN TakeOut(c, n, "drain", FALSE) ELSE c
                c1 == Emit(c0, NodeDone(R(j, J.att), n, rep.x))
                K == c1.st.job[j]
                \* the other nodes go on only while the job can still do something:
                \* an srun job while its tasks succeed, an allocation not at all, a
                \* batch job while its script runs (tasks here always succeed)
                over == \/ ~Over(rep.x)
                        \/ j \notin Srun /\ (j \in Interactive \/ n = Min(K.alloc))
            IN IF c1.bad THEN c1
               ELSE IF K.active = {} THEN Conclude(c1, j)
               ELSE IF over /\ K.ending = "none"
                    \* a node that has sent a guest away makes the others do the
                    \* same, so that the script's node says whether it was over
                    THEN EndRun(c1, j, CASE rep.x = "lost" -> "nodefail"
                                         [] rep.x = "yielded" /\ ~Mut("sent-away-ends-done")
                                              -> "yield"
                                         [] OTHER -> "done")
                    ELSE c1

Lost(c, n, r) == NodeDoneOn(c, n, Rep(r, "lost"))                   \* lost

-----------------------------------------------------------------------------
(* Nodes that come, go and report, nodes.rs *)

Report(c, n, rep) ==                                                \* report
    LET r == R(rep.j, rep.a)
        c2 == Send(NodeDoneOn(c, n, rep), n, Confirm(r))
    IN [c2 EXCEPT !.vol.strays[n] = @ \ {r}]

RECURSIVE ReportEach(_, _, _)
ReportEach(c, n, S) ==
    IF S = {} THEN c ELSE ReportEach(Report(c, n, First(S)), n, S \ {First(S)})

\* Runs the node has and the controller does not expect there: stop them, and
\* give the node no new work until they are gone (Link::strays).
RECURSIVE StopEach(_, _, _)
StopEach(c, n, S) ==
    IF S = {} THEN c
    ELSE LET r == First(S)
             d == IF Mut("no-end-resend") THEN c
                  ELSE [Send(c, n, EndMsg(r, "cancel")) EXCEPT !.vol.strays[n] = @ \cup {r}]
         IN StopEach(d, n, S \ {r})

\* An order that changes a run may have been lost with the old connection (tell_again).
Resend(c, n, r) ==
    IF Mut("orders-not-resent") THEN c
    ELSE Send(Send(c, n, Limit(r)), n, Freeze(r, c.st.job[r.j].susp))

LaunchAgain(c, n, r) ==                                             \* launch_again
    LET c1 == Send(c, n, Launch(r))
    IN IF c.st.job[r.j].susp /\ ~Mut("orders-not-resent")
       THEN Send(c1, n, Freeze(r, TRUE)) ELSE c1

RECURSIVE ExpectEach(_, _, _, _, _)
ExpectEach(c, n, S, running, lostRecords) ==
    IF S = {} THEN c
    ELSE LET r == First(S)
             J == c.st.job[r.j]
             d == CASE J.s = "absent" -> c
                    [] J.s # "absent" /\ r \in running /\ J.ending = "none" -> Resend(c, n, r)
                    [] J.s # "absent" /\ r \in running /\ J.ending # "none" ->
                          \* the order to end it may have been lost
                          IF Mut("no-end-resend") THEN c ELSE Send(c, n, EndMsg(r, J.ending))
                    [] J.s # "absent" /\ r \notin running /\ lostRecords -> Lost(c, n, r)
                    [] J.s # "absent" /\ r \notin running /\ ~lostRecords /\ J.ending = "none"
                       /\ c.st.node[n].admin = "down" ->
                          Lost(c, n, r)     \* a node that is down takes no orders
                    [] J.s # "absent" /\ r \notin running /\ ~lostRecords /\ J.ending = "none"
                       /\ c.st.node[n].admin # "down" ->
                          \* the node never got the order
                          IF Mut("no-relaunch") THEN c ELSE LaunchAgain(c, n, r)
                    [] OTHER ->       \* Report::never_ran: what was to end and never
                          \* arrived; a job whose client has gone has no result then,
                          \* and a guest that was to leave has left
                          NodeDoneOn(c, n, Rep(r,
                              CASE J.ending = "clientgone" /\ ~Mut("unrun-completes") ->
                                       "clientgone"
                                [] J.ending = "yield" /\ ~Mut("unrun-guest-completes") ->
                                       "yielded"
                                [] OTHER -> "ended"))
         IN ExpectEach(d, n, S \ {r}, running, lostRecords)

\* hello, including reconcile
Hello(c, conn, n, h) ==
    LET rec == c.st.node[n]
        rebooted == rec.seen /\ rec.boot # h.boot
        \* another spool, or one that may miss what was written just before the
        \* machine went down: a node does not sync a record before it starts the run
        lostRecords == \/ rec.seen /\ rec.epoch # h.epoch /\ ~Mut("ignore-epoch")
                       \/ rebooted /\ ~Mut("ignore-reboot")
        c1 == Emit(c, NodeSeen(n, h.epoch, h.boot))
        c2 == Eff([c1 EXCEPT !.vol.link[n] = conn, !.vol.strays[n] = {}, !.vol.armed[n] = FALSE],
                  Accept(n, conn))
        status == c2.st.node[n]
        returns == CASE RTS = 0 -> FALSE [] RTS = 1 -> status.silent [] OTHER -> TRUE
        c3 == IF status.admin = "down" /\ returns THEN TakeOut(c2, n, "up", FALSE)
              ELSE IF rebooted /\ status.admin = "up" /\ RTS < 2
                   THEN TakeOut(c2, n, "down", FALSE)
                   ELSE c2
        c4 == ReportEach(c3, n, h.finished)
        expected == {RunOf(c4.st, j) : j \in OnNode(c4.st, n)}
        c5 == StopEach(c4, n, h.running \ expected)
    IN ExpectEach(c5, n, expected, h.running, lostRecords)

RECURSIVE RequeueEach(_, _)
RequeueEach(c, S) ==
    IF S = {} THEN c ELSE RequeueEach(BackToQueue(c, Min(S)), S \ {Min(S)})

\* NodeLost: the link closed (fell_silent)
NodeLost(c, n) ==
    LET c1 == [c EXCEPT !.vol.link[n] = NoConn, !.vol.armed[n] = TRUE]
    IN IF Mut("requeue-finished")
       THEN RequeueEach(c1, {j \in Jobs : c1.st.job[j].done /\ Batch(j) /\ n \in c1.st.job[j].alloc})
       ELSE c1

RECURSIVE FailEach(_, _, _, _)
FailEach(c, n, runs, answers) ==
    IF runs = {} THEN c
    ELSE LET r == First(runs)
             J == c.st.job[r.j]
             d == IF answers /\ J.s # "absent"
                  THEN IF J.ending = "none" THEN EndRun(c, r.j, "nodefail") ELSE c
                  ELSE Lost(c, n, r)
         IN FailEach(d, n, runs \ {r}, answers)

FailNode(c, n) ==                                                   \* fail_node
    FailEach(c, n, {RunOf(c.st, j) : j \in OnNode(c.st, n)}, c.vol.link[n] # NoConn)

SilentTimer(c, n) ==                        \* silent, once per lost link
    LET d == [c EXCEPT !.vol.armed[n] = FALSE]
    IN FailNode(IF d.st.node[n].admin # "down" THEN TakeOut(d, n, "down", TRUE) ELSE d, n)

-----------------------------------------------------------------------------
(* What clients ask for, submit.rs and requests.rs *)

Submit(c, j) ==
    LET c1 == Eff(Emit(c, Submitted(j)), SubmitReply(j))
    IN IF j \in Watched THEN [c1 EXCEPT !.vol.owner = @ \cup {j}] ELSE c1

Cancel(c, j) ==
    LET J == c.st.job[j]
        ok == J.s # "absent" /\ ~J.done
        c1 == IF ~ok THEN c
              ELSE IF J.active = {} THEN FinishPending(c, j)
              \* a job on its way back to the queue can still be cancelled
              ELSE IF J.ending = "none" \/ (~Mut("cancel-lost") /\ WouldRequeue(c, j))
                   THEN EndRun(c, j, "cancel")
                   ELSE c
    IN Reply(c1, "cancel", j, J.att, ok)

RECURSIVE ForceDone(_, _, _)
ForceDone(c, j, S) ==                                        \* only for a mutation
    IF S = {} THEN c
    ELSE ForceDone(NodeDoneOn(c, Min(S), Rep(RunOf(c.st, j), "ended")), j, S \ {Min(S)})

UserRequeue(c, j) ==
    LET J == c.st.job[j]
        ok == /\ J.s # "absent" /\ Batch(j)
              /\ J.done \/ (J.active # {} /\ J.ending = "none" /\ j \notin NoRequeue)
        c1 == IF ~ok THEN c
              ELSE IF J.done THEN BackToQueue(c, j)
              ELSE IF Mut("requeue-at-once")
                   THEN ForceDone(EndRun(c, j, "requeue"), j, J.active)
                   ELSE EndRun(c, j, "requeue")
    IN Reply(c1, "requeue", j, J.att, ok)

SetSuspended(c, j, on) ==                                    \* suspend
    LET J == c.st.job[j]
        ok == /\ J.s # "absent" /\ J.ending = "none" /\ J.active # {}
              /\ J.s = IF on THEN "running" ELSE "suspended"
        c1 == IF ~ok THEN c
              ELSE TellNodes(Emit(c, IF on THEN Suspended(j) ELSE Resumed(j)), j,
                             Freeze(R(j, J.att), on))
    IN Reply(c1, "suspend", j, J.att, ok)

AdminDown(c, n) == Reply(FailNode(TakeOut(c, n, "down", FALSE), n), "node", n, 0, TRUE)
AdminDrain(c, n) == Reply(TakeOut(c, n, "drain", FALSE), "node", n, 0, TRUE)
AdminResume(c, n) ==
    LET ok == c.st.node[n].admin # "up"
    IN Reply(IF ok THEN TakeOut(c, n, "up", FALSE) ELSE c, "node", n, 0, ok)

-----------------------------------------------------------------------------
(* Clients that go away, machine.rs *)

Abandon(c, j) ==
    LET J == c.st.job[j]
    IN IF J.s = "absent" \/ J.done THEN c
       ELSE IF J.active = {} THEN FinishPending(c, j)
       ELSE IF J.ending = "none" \/ Mut("client-cause-replaces")
            THEN EndRun(c, j, "clientgone")
       \* it is on its way out already, and must not come back
       ELSE [c EXCEPT !.vol.abandoned = @ \cup {j}]

\* Input::Closed for the connection of j's client: the owner of an interactive
\* job, or the last watcher of a tied one
Closed(c, j) ==
    LET d == [c EXCEPT !.vol.owner = @ \ {j}]
    IN IF Depends(c.st, j) THEN Abandon(d, j) ELSE d

Reattach(c, j) ==                                          \* of an owner or a watcher
    LET J == c.st.job[j]
    IN IF J.s = "absent" THEN Reply(c, "reattach", j, 0, FALSE)
       ELSE IF J.done THEN Eff(c, News(R(j, J.att), J.s))
       ELSE [c EXCEPT !.vol.owner = @ \cup {j}, !.vol.abandoned = @ \ {j}]

\* Timer::Orphan, once: the grace for j's client is over
OrphanTimer(c, j) ==
    LET d == [c EXCEPT !.vol.orphan = @ \ {j}]
    IN IF j \in d.vol.owner \/ ~Depends(d.st, j) THEN d ELSE Abandon(d, j)

\* The scheduler tells a guest to make room (EndCause::Yield).
Evict(c, j) == EndRun(c, j, "yield")

\* Request::Relinquish: the command of an salloc is done with its allocation.
Relinquish(c, j) ==
    LET J == c.st.job[j]
        ok == J.s # "absent" /\ j \notin Srun /\ ~J.done
        c1 == IF ~ok THEN c
              ELSE IF J.active = {} THEN FinishPending(c, j)
              ELSE IF J.ending = "none" THEN EndRun(c, j, "released") ELSE c
    IN Reply(c1, "relinquish", j, J.att, ok)

-----------------------------------------------------------------------------
(* The scheduler, abstractly: any waiting job may start wherever it fits. *)

CanStart(c, j, S) ==
    /\ c.st.job[j].s = "pending"
    /\ Cardinality(S) = Width(j)
    /\ \A n \in S :
          /\ Usable(c, n)
          /\ Mut("no-capacity-check")
             \/ Cardinality({i \in OnNode(c.st, n) :
                   ~(Mut("free-on-ending") /\ c.st.job[i].ending # "none")}) < Cap

StartRun(c, j, S) ==                                                \* start
    LET r == RunOf(c.st, j)
    IN SendAll(Emit(c, Started(r, S)), S, Launch(r))

-----------------------------------------------------------------------------
(* Core::new on a recovered state (the durable events replayed): everything
   volatile is empty, with a silent timer for every node and an orphan timer for
   every job whose client has to come back: interactive ones and tied ones. The
   nodes of a running srun watch its client themselves. *)
Recover(s) ==
    [st |-> s,
     vol |-> [NoVol EXCEPT !.armed = [n \in Nodes |-> TRUE], !.orphan =
                 {j \in Jobs : /\ Depends(s, j) /\ s.job[j].s # "absent" /\ ~s.job[j].done
                               /\ j \notin Srun \/ s.job[j].active = {}}],
     ev |-> <<>>, eff |-> <<>>, bad |-> FALSE]
=============================================================================
