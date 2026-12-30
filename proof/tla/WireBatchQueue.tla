------------------------- MODULE WireBatchQueue -------------------------
(*
Models Format-7 store/reader/remover optimizations:
- crates/store/src/lib.rs & writer.rs: bounded commit QUEUE with normal vs
  urgent commits; Writer absorbs queued normal commits up to GroupCap and
  stops absorbing on urgent or Snapshot boundaries; durable advances
  monotonically.
- crates/ctld/src/reader.rs: lazy Readers worker pool spawned on first ask,
  WakeGate Dekker notified flag with clear+recheck, and answers held until
  durable >= ticket.
- crates/node/src/daemon.rs: lazy Remover cleanup thread spawned on first
  finished run directory.
*)
EXTENDS Naturals, Sequences

CONSTANTS Mutations

QueueCap == 3
GroupCap == 2
MaxTickets == 3
MaxDirs == 1

VARIABLES
    submitted,          \* Highest commit ticket enqueued so far (0..MaxTickets)
    queue,              \* Sequence of [kind |-> "commit"|"snap", ticket |-> Nat, urgent |-> BOOLEAN]
    snapSubmitted,      \* TRUE once a Snapshot boundary message has been submitted
    snapPending,        \* TRUE while a Snapshot message has not yet finished
    writerState,        \* "Idle" | "Batching"
    batchSize,          \* Commits absorbed in current batch (0..GroupCap)
    batchLast,          \* Highest ticket covered by current batch
    batchUrgent,        \* TRUE once current batch contains an urgent commit
    durable,            \* Highest durably flushed ticket
    prevDurable,        \* Previous durable value for monotonicity invariant
    absorbedPastUrgent, \* TRUE if Writer absorbed a normal commit after batchUrgent
    workersSpawned,     \* Lazy Readers worker pool spawned
    readerState,        \* "Idle" | "Queued" | "Outbox" | "Held" | "Delivered"
    readerTicket,       \* Durable ticket required before delivering reader answer
    wakePending,        \* TRUE after WorkerCompute and before WakeGate.wake()
    notified,           \* WakeGate Dekker notified flag
    controllerAwake,    \* Controller poll loop awake flag
    earlyAnswer,        \* TRUE if reader answer was released while durable < readerTicket
    removerSpawned,     \* Lazy Remover thread spawned
    dirsFinished,       \* Finished run directories observed so far (0..MaxDirs)
    dirsPending,        \* Finished run directories waiting for cleanup
    sawNormalGroup,     \* Reachability witness: Writer absorbed >= 2 normal commits
    sawUrgentStop,      \* Reachability witness: urgent commit flushed without absorbing queued item
    sawSnapBoundary     \* Reachability witness: Writer stopped on or executed Snapshot boundary

vars == <<
    submitted, queue, snapSubmitted, snapPending,
    writerState, batchSize, batchLast, batchUrgent,
    durable, prevDurable, absorbedPastUrgent,
    workersSpawned, readerState, readerTicket,
    wakePending, notified, controllerAwake, earlyAnswer,
    removerSpawned, dirsFinished, dirsPending,
    sawNormalGroup, sawUrgentStop, sawSnapBoundary
>>

Init ==
    /\ submitted = 0
    /\ queue = <<>>
    /\ snapSubmitted = FALSE
    /\ snapPending = FALSE
    /\ writerState = "Idle"
    /\ batchSize = 0
    /\ batchLast = 0
    /\ batchUrgent = FALSE
    /\ durable = 0
    /\ prevDurable = 0
    /\ absorbedPastUrgent = FALSE
    /\ workersSpawned = FALSE
    /\ readerState = "Idle"
    /\ readerTicket = 0
    /\ wakePending = FALSE
    /\ notified = FALSE
    /\ controllerAwake = FALSE
    /\ earlyAnswer = FALSE
    /\ removerSpawned = FALSE
    /\ dirsFinished = 0
    /\ dirsPending = 0
    /\ sawNormalGroup = FALSE
    /\ sawUrgentStop = FALSE
    /\ sawSnapBoundary = FALSE

\* Store enqueues a normal or urgent commit into the bounded queue.
SubmitCommit(urg) ==
    /\ submitted < MaxTickets
    /\ Len(queue) < QueueCap
    /\ LET t == submitted + 1
       IN  /\ submitted' = t
           /\ queue' = Append(queue, [kind |-> "commit", ticket |-> t, urgent |-> urg])
    /\ UNCHANGED <<
        snapSubmitted, snapPending,
        writerState, batchSize, batchLast, batchUrgent,
        durable, prevDurable, absorbedPastUrgent,
        workersSpawned, readerState, readerTicket,
        wakePending, notified, controllerAwake, earlyAnswer,
        removerSpawned, dirsFinished, dirsPending,
        sawNormalGroup, sawUrgentStop, sawSnapBoundary
       >>

\* Store enqueues a Snapshot boundary message.
SubmitSnapshot ==
    /\ ~snapSubmitted
    /\ submitted > 0
    /\ Len(queue) < QueueCap
    /\ snapSubmitted' = TRUE
    /\ snapPending' = TRUE
    /\ queue' = Append(queue, [kind |-> "snap", ticket |-> 0, urgent |-> FALSE])
    /\ UNCHANGED <<
        submitted,
        writerState, batchSize, batchLast, batchUrgent,
        durable, prevDurable, absorbedPastUrgent,
        workersSpawned, readerState, readerTicket,
        wakePending, notified, controllerAwake, earlyAnswer,
        removerSpawned, dirsFinished, dirsPending,
        sawNormalGroup, sawUrgentStop, sawSnapBoundary
       >>

\* Writer pops head of queue when idle.
WriterDequeue ==
    /\ writerState = "Idle"
    /\ Len(queue) > 0
    /\ LET head == Head(queue)
       IN  IF head.kind = "commit" THEN
               /\ queue' = Tail(queue)
               /\ writerState' = "Batching"
               /\ batchSize' = 1
               /\ batchLast' = head.ticket
               /\ batchUrgent' = head.urgent
               /\ UNCHANGED <<snapPending, sawSnapBoundary>>
           ELSE
               /\ queue' = Tail(queue)
               /\ snapPending' = FALSE
               /\ sawSnapBoundary' = TRUE
               /\ UNCHANGED <<writerState, batchSize, batchLast, batchUrgent>>
    /\ UNCHANGED <<
        submitted, snapSubmitted,
        durable, prevDurable, absorbedPastUrgent,
        workersSpawned, readerState, readerTicket,
        wakePending, notified, controllerAwake, earlyAnswer,
        removerSpawned, dirsFinished, dirsPending,
        sawNormalGroup, sawUrgentStop
       >>

\* Writer absorbs the next queued commit when below GroupCap and not stopped by urgent or Snapshot.
WriterAbsorb ==
    /\ writerState = "Batching"
    /\ batchSize < GroupCap
    /\ Len(queue) > 0
    /\ Head(queue).kind = "commit"
    /\ (~batchUrgent \/ "AbsorbPastUrgent" \in Mutations)
    /\ LET head == Head(queue)
       IN  /\ queue' = Tail(queue)
           /\ batchSize' = batchSize + 1
           /\ batchLast' = head.ticket
           /\ absorbedPastUrgent' = (absorbedPastUrgent \/ (batchUrgent /\ ~head.urgent))
           /\ batchUrgent' = (batchUrgent \/ head.urgent)
           /\ sawNormalGroup' = (sawNormalGroup \/ (~batchUrgent /\ ~head.urgent))
    /\ UNCHANGED <<
        submitted, snapSubmitted, snapPending,
        writerState,
        durable, prevDurable,
        workersSpawned, readerState, readerTicket,
        wakePending, notified, controllerAwake, earlyAnswer,
        removerSpawned, dirsFinished, dirsPending,
        sawUrgentStop, sawSnapBoundary
       >>

CanAbsorb ==
    /\ batchSize < GroupCap
    /\ Len(queue) > 0
    /\ Head(queue).kind = "commit"
    /\ ~batchUrgent

\* Writer flushes current batch once it stops absorbing and notifies the controller.
WriterFlush ==
    /\ writerState = "Batching"
    /\ ~CanAbsorb
    /\ prevDurable' = durable
    /\ durable' = batchLast
    /\ writerState' = "Idle"
    /\ batchSize' = 0
    /\ batchLast' = 0
    /\ batchUrgent' = FALSE
    /\ controllerAwake' = TRUE
    /\ sawUrgentStop' = (sawUrgentStop \/ (batchUrgent /\ Len(queue) > 0))
    /\ UNCHANGED <<
        submitted, queue, snapSubmitted, snapPending,
        absorbedPastUrgent,
        workersSpawned, readerState, readerTicket,
        wakePending, notified, earlyAnswer,
        removerSpawned, dirsFinished, dirsPending,
        sawNormalGroup, sawSnapBoundary
       >>

\* First reader query spawns worker threads lazily (unless mutated by DropBeforeLazySpawn).
AskReader ==
    /\ readerState = "Idle"
    /\ submitted > 0
    /\ readerState' = "Queued"
    /\ readerTicket' = submitted
    /\ workersSpawned' = (workersSpawned \/ "DropBeforeLazySpawn" \notin Mutations)
    /\ UNCHANGED <<
        submitted, queue, snapSubmitted, snapPending,
        writerState, batchSize, batchLast, batchUrgent,
        durable, prevDurable, absorbedPastUrgent,
        wakePending, notified, controllerAwake, earlyAnswer,
        removerSpawned, dirsFinished, dirsPending,
        sawNormalGroup, sawUrgentStop, sawSnapBoundary
       >>

\* Lazy reader worker computes answer into outbox and prepares to ring WakeGate.
WorkerCompute ==
    /\ workersSpawned
    /\ readerState = "Queued"
    /\ readerState' = "Outbox"
    /\ wakePending' = TRUE
    /\ UNCHANGED <<
        submitted, queue, snapSubmitted, snapPending,
        writerState, batchSize, batchLast, batchUrgent,
        durable, prevDurable, absorbedPastUrgent,
        workersSpawned, readerTicket,
        notified, controllerAwake, earlyAnswer,
        removerSpawned, dirsFinished, dirsPending,
        sawNormalGroup, sawUrgentStop, sawSnapBoundary
       >>

\* WakeGate Dekker wake: coalesces when notified is already TRUE.
WorkerWake ==
    /\ wakePending
    /\ wakePending' = FALSE
    /\ IF ~notified THEN
           /\ notified' = TRUE
           /\ controllerAwake' = TRUE
       ELSE
           /\ UNCHANGED <<notified, controllerAwake>>
    /\ UNCHANGED <<
        submitted, queue, snapSubmitted, snapPending,
        writerState, batchSize, batchLast, batchUrgent,
        durable, prevDurable, absorbedPastUrgent,
        workersSpawned, readerState, readerTicket,
        earlyAnswer,
        removerSpawned, dirsFinished, dirsPending,
        sawNormalGroup, sawUrgentStop, sawSnapBoundary
       >>

\* Controller drains one completed answer from outbox into the durable hold buffer.
ControllerDrain ==
    /\ controllerAwake
    /\ readerState = "Outbox"
    /\ readerState' = "Held"
    /\ UNCHANGED <<
        submitted, queue, snapSubmitted, snapPending,
        writerState, batchSize, batchLast, batchUrgent,
        durable, prevDurable, absorbedPastUrgent,
        workersSpawned, readerTicket,
        wakePending, notified, controllerAwake, earlyAnswer,
        removerSpawned, dirsFinished, dirsPending,
        sawNormalGroup, sawUrgentStop, sawSnapBoundary
       >>

\* Controller clears WakeGate only after observing empty outbox and rechecks before sleeping.
ControllerClear ==
    /\ controllerAwake
    /\ readerState # "Outbox"
    /\ ~(readerState = "Held" /\ durable >= readerTicket)
    /\ notified' = (readerState = "Outbox")
    /\ controllerAwake' = (readerState = "Outbox")
    /\ UNCHANGED <<
        submitted, queue, snapSubmitted, snapPending,
        writerState, batchSize, batchLast, batchUrgent,
        durable, prevDurable, absorbedPastUrgent,
        workersSpawned, readerState, readerTicket,
        wakePending, earlyAnswer,
        removerSpawned, dirsFinished, dirsPending,
        sawNormalGroup, sawUrgentStop, sawSnapBoundary
       >>

\* Controller releases held answer once durable >= readerTicket (or early under ReleaseBeforeDurable).
ControllerRelease ==
    /\ readerState = "Held"
    /\ (durable >= readerTicket \/ "ReleaseBeforeDurable" \in Mutations)
    /\ readerState' = "Delivered"
    /\ earlyAnswer' = (earlyAnswer \/ durable < readerTicket)
    /\ UNCHANGED <<
        submitted, queue, snapSubmitted, snapPending,
        writerState, batchSize, batchLast, batchUrgent,
        durable, prevDurable, absorbedPastUrgent,
        workersSpawned, readerTicket,
        wakePending, notified, controllerAwake,
        removerSpawned, dirsFinished, dirsPending,
        sawNormalGroup, sawUrgentStop, sawSnapBoundary
       >>

\* First finished run directory spawns the lazy Remover cleanup thread.
FinishRunDir ==
    /\ dirsFinished < MaxDirs
    /\ dirsFinished' = dirsFinished + 1
    /\ dirsPending' = dirsPending + 1
    /\ removerSpawned' = TRUE
    /\ UNCHANGED <<
        submitted, queue, snapSubmitted, snapPending,
        writerState, batchSize, batchLast, batchUrgent,
        durable, prevDurable, absorbedPastUrgent,
        workersSpawned, readerState, readerTicket,
        wakePending, notified, controllerAwake, earlyAnswer,
        sawNormalGroup, sawUrgentStop, sawSnapBoundary
       >>

RemoverClean ==
    /\ removerSpawned
    /\ dirsPending > 0
    /\ dirsPending' = dirsPending - 1
    /\ UNCHANGED <<
        submitted, queue, snapSubmitted, snapPending,
        writerState, batchSize, batchLast, batchUrgent,
        durable, prevDurable, absorbedPastUrgent,
        workersSpawned, readerState, readerTicket,
        wakePending, notified, controllerAwake, earlyAnswer,
        removerSpawned, dirsFinished,
        sawNormalGroup, sawUrgentStop, sawSnapBoundary
       >>

Done ==
    /\ Len(queue) = 0
    /\ writerState = "Idle"
    /\ ~snapPending
    /\ durable = submitted
    /\ readerState \in {"Idle", "Delivered"}
    /\ dirsPending = 0

\* Models a hung reader when DropBeforeLazySpawn strands the first query without workers.
DroppedStutter ==
    /\ readerState = "Queued"
    /\ ~workersSpawned
    /\ Len(queue) = 0
    /\ writerState = "Idle"
    /\ ~snapPending
    /\ dirsPending = 0
    /\ UNCHANGED vars

Next ==
    \/ SubmitCommit(FALSE)
    \/ SubmitCommit(TRUE)
    \/ SubmitSnapshot
    \/ WriterDequeue
    \/ WriterAbsorb
    \/ WriterFlush
    \/ AskReader
    \/ WorkerCompute
    \/ WorkerWake
    \/ ControllerDrain
    \/ ControllerClear
    \/ ControllerRelease
    \/ FinishRunDir
    \/ RemoverClean
    \/ (Done /\ UNCHANGED vars)
    \/ DroppedStutter

Spec ==
    /\ Init
    /\ [][Next]_vars
    /\ WF_vars(WriterDequeue)
    /\ WF_vars(WriterAbsorb)
    /\ WF_vars(WriterFlush)
    /\ WF_vars(WorkerCompute)
    /\ WF_vars(WorkerWake)
    /\ WF_vars(ControllerDrain)
    /\ WF_vars(ControllerRelease)
    /\ WF_vars(RemoverClean)

DurableMonotonic ==
    /\ durable >= prevDurable
    /\ durable <= submitted

UrgentNotDelayedByNormalAbsorb ==
    ~absorbedPastUrgent

NoAnswerBeforeDurable ==
    ~earlyAnswer

EventuallyDrained ==
    /\ [](readerState \in {"Queued", "Outbox", "Held"} => <>(readerState = "Delivered"))
    /\ [](dirsPending > 0 => <>(dirsPending = 0))
    /\ []((Len(queue) > 0 \/ writerState = "Batching" \/ snapPending)
          => <>(Len(queue) = 0 /\ writerState = "Idle" /\ ~snapPending /\ durable = submitted))

ReachWitnessNotFound ==
    ~(sawNormalGroup
      /\ sawUrgentStop
      /\ sawSnapBoundary
      /\ workersSpawned
      /\ readerState = "Delivered"
      /\ removerSpawned
      /\ dirsFinished > 0
      /\ dirsPending = 0)
=========================================================================
