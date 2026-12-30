------------------------ MODULE NocowGroupCommit ------------------------
(*
Models pre-zeroed FS_NOCOW_FL WAL group-commit durability and prefix recovery:
- Pre-zeroed slots transition Zero -> UnfencedData(tickets, crcOk) on in-place
  write, and UnfencedData(_, TRUE) -> DurableFrame(tickets) on fdatasync.
- Group-commit writer coalesces queued commit tickets into a single batch
  before writing in place, acknowledging tickets only after fdatasync completes.
- Crash recovery scans slots strictly in prefix order from slot 1 and stops
  at the first Zero or failed CRC-32C frame.
*)
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS Mutations

NumSlots == 2
MaxTickets == 3
MaxCrashes == 1

Slots == 1..NumSlots
Tickets == 1..MaxTickets

MaxSet(S) == CHOOSE x \in S : \A y \in S : x >= y

VARIABLES
    slots,             \* [Slots -> [kind |-> "Zero"|"UnfencedData"|"DurableFrame", tickets |-> SUBSET Tickets, crcOk |-> BOOLEAN]]
    nextSlot,          \* Next pre-zeroed slot index to write (1..NumSlots+1)
    nextTicket,        \* Next commit ticket number to enqueue (1..MaxTickets+1)
    pendingQueue,      \* FIFO queue of pending commit tickets
    writerState,       \* "Idle" | "Batching" | "Written" | "Torn" | "Recovered"
    inflightBatch,     \* Subset of Tickets currently coalesced by the writer
    durableTicket,     \* Highest ticket durably flushed (or recovered)
    ackedTickets,      \* Set of tickets acknowledged to callers
    crashed,           \* TRUE once CrashAndRecover has executed
    crashesUsed,       \* Number of crashes executed (0..MaxCrashes)
    recovered,         \* TRUE once recovery scan completed
    acceptedSlots,     \* Slots accepted into the recovered prefix
    recoveredTickets,  \* Union of tickets in acceptedSlots
    acceptedBadSlot,   \* TRUE if recovery ever accepted a Zero or crcOk=FALSE slot
    sawCoalesced       \* Reachability witness: writer coalesced >= 2 tickets in one batch

vars == <<
    slots, nextSlot, nextTicket, pendingQueue, writerState, inflightBatch,
    durableTicket, ackedTickets, crashed, crashesUsed, recovered,
    acceptedSlots, recoveredTickets, acceptedBadSlot, sawCoalesced
>>

Init ==
    /\ slots = [s \in Slots |-> [kind |-> "Zero", tickets |-> {}, crcOk |-> FALSE]]
    /\ nextSlot = 1
    /\ nextTicket = 1
    /\ pendingQueue = <<>>
    /\ writerState = "Idle"
    /\ inflightBatch = {}
    /\ durableTicket = 0
    /\ ackedTickets = {}
    /\ crashed = FALSE
    /\ crashesUsed = 0
    /\ recovered = FALSE
    /\ acceptedSlots = {}
    /\ recoveredTickets = {}
    /\ acceptedBadSlot = FALSE
    /\ sawCoalesced = FALSE

TypeOK ==
    /\ slots \in [Slots -> [kind : {"Zero", "UnfencedData", "DurableFrame"},
                            tickets : SUBSET Tickets,
                            crcOk : BOOLEAN]]
    /\ nextSlot \in 1..(NumSlots + 1)
    /\ nextTicket \in 1..(MaxTickets + 1)
    /\ Len(pendingQueue) <= MaxTickets
    /\ \A i \in 1..Len(pendingQueue) : pendingQueue[i] \in Tickets
    /\ writerState \in {"Idle", "Batching", "Written", "Torn", "Recovered"}
    /\ inflightBatch \in SUBSET Tickets
    /\ durableTicket \in 0..MaxTickets
    /\ ackedTickets \in SUBSET Tickets
    /\ crashed \in BOOLEAN
    /\ crashesUsed \in 0..MaxCrashes
    /\ recovered \in BOOLEAN
    /\ acceptedSlots \in SUBSET Slots
    /\ recoveredTickets \in SUBSET Tickets
    /\ acceptedBadSlot \in BOOLEAN
    /\ sawCoalesced \in BOOLEAN

\* Caller submits the next sequential commit ticket into pendingQueue.
SubmitCommit ==
    /\ ~crashed
    /\ nextTicket <= MaxTickets
    /\ pendingQueue' = Append(pendingQueue, nextTicket)
    /\ nextTicket' = nextTicket + 1
    /\ UNCHANGED <<
        slots, nextSlot, writerState, inflightBatch, durableTicket,
        ackedTickets, crashed, crashesUsed, recovered, acceptedSlots,
        recoveredTickets, acceptedBadSlot, sawCoalesced
       >>

\* Idle writer dequeues the oldest pending ticket into a new batch.
StartBatch ==
    /\ ~crashed
    /\ writerState = "Idle"
    /\ Len(pendingQueue) > 0
    /\ nextSlot <= NumSlots
    /\ writerState' = "Batching"
    /\ inflightBatch' = {Head(pendingQueue)}
    /\ pendingQueue' = Tail(pendingQueue)
    /\ UNCHANGED <<
        slots, nextSlot, nextTicket, durableTicket, ackedTickets,
        crashed, crashesUsed, recovered, acceptedSlots,
        recoveredTickets, acceptedBadSlot, sawCoalesced
       >>

\* Group-commit writer absorbs the next contiguous pending ticket.
AbsorbCommit ==
    /\ ~crashed
    /\ writerState = "Batching"
    /\ Len(pendingQueue) > 0
    /\ LET head == Head(pendingQueue)
           nextBatch == inflightBatch \cup {head}
       IN  /\ inflightBatch' = nextBatch
           /\ pendingQueue' = Tail(pendingQueue)
           /\ sawCoalesced' = (sawCoalesced \/ Cardinality(nextBatch) >= 2)
    /\ UNCHANGED <<
        slots, nextSlot, nextTicket, writerState, durableTicket, ackedTickets,
        crashed, crashesUsed, recovered, acceptedSlots,
        recoveredTickets, acceptedBadSlot
       >>

\* Mutant TicketGap: drops the middle pending ticket while absorbing the following one.
AbsorbDropMiddle ==
    /\ "TicketGap" \in Mutations
    /\ ~crashed
    /\ writerState = "Batching"
    /\ Len(pendingQueue) >= 2
    /\ LET skippedTarget == Head(Tail(pendingQueue))
           nextBatch == inflightBatch \cup {skippedTarget}
       IN  /\ inflightBatch' = nextBatch
           /\ pendingQueue' = Tail(Tail(pendingQueue))
           /\ sawCoalesced' = (sawCoalesced \/ Cardinality(nextBatch) >= 2)
    /\ UNCHANGED <<
        slots, nextSlot, nextTicket, writerState, durableTicket, ackedTickets,
        crashed, crashesUsed, recovered, acceptedSlots,
        recoveredTickets, acceptedBadSlot
       >>

\* Writer overwrites the pre-zeroed FS_NOCOW_FL slot in place (possibly torn before fdatasync).
WriteInPlace(crcOk) ==
    /\ ~crashed
    /\ writerState = "Batching"
    /\ nextSlot <= NumSlots
    /\ crcOk \in BOOLEAN
    /\ slots' = [slots EXCEPT ![nextSlot] = [kind |-> "UnfencedData",
                                             tickets |-> inflightBatch,
                                             crcOk |-> crcOk]]
    /\ writerState' = (IF crcOk THEN "Written" ELSE "Torn")
    /\ UNCHANGED <<
        nextSlot, nextTicket, pendingQueue, inflightBatch, durableTicket,
        ackedTickets, crashed, crashesUsed, recovered, acceptedSlots,
        recoveredTickets, acceptedBadSlot, sawCoalesced
       >>

\* Mutant EarlyAck: acknowledges inflight tickets before fdatasync finishes.
EarlyAckBatch ==
    /\ "EarlyAck" \in Mutations
    /\ ~crashed
    /\ writerState \in {"Batching", "Written"}
    /\ ackedTickets' = ackedTickets \cup inflightBatch
    /\ UNCHANGED <<
        slots, nextSlot, nextTicket, pendingQueue, writerState, inflightBatch,
        durableTicket, crashed, crashesUsed, recovered, acceptedSlots,
        recoveredTickets, acceptedBadSlot, sawCoalesced
       >>

\* Completes fdatasync on a non-torn in-place write, promotes slot to DurableFrame, and acks.
Fdatasync ==
    /\ ~crashed
    /\ writerState = "Written"
    /\ slots' = [slots EXCEPT ![nextSlot] = [kind |-> "DurableFrame",
                                             tickets |-> inflightBatch,
                                             crcOk |-> TRUE]]
    /\ nextSlot' = nextSlot + 1
    /\ durableTicket' = MaxSet(inflightBatch)
    /\ ackedTickets' = ackedTickets \cup inflightBatch
    /\ writerState' = "Idle"
    /\ inflightBatch' = {}
    /\ UNCHANGED <<
        nextTicket, pendingQueue, crashed, crashesUsed, recovered,
        acceptedSlots, recoveredTickets, acceptedBadSlot, sawCoalesced
       >>

SlotAccepted(s) ==
    IF "TornFrame" \in Mutations
    THEN slots[s].kind # "Zero"
    ELSE (slots[s].kind = "DurableFrame" /\ slots[s].crcOk)

\* Power-loss crash followed by strict prefix WAL scan across pre-zeroed slots.
CrashAndRecover ==
    /\ ~crashed
    /\ crashesUsed < MaxCrashes
    /\ LET rec1 == SlotAccepted(1)
           rec2 == rec1 /\ SlotAccepted(2)
           recSlots == (IF rec1 THEN {1} ELSE {}) \cup (IF rec2 THEN {2} ELSE {})
           recTickets == UNION {slots[s].tickets : s \in recSlots}
           newDurable == IF recTickets = {} THEN 0 ELSE MaxSet(recTickets)
           badSlot == \E s \in recSlots : (slots[s].kind = "Zero" \/ ~slots[s].crcOk)
       IN  /\ crashed' = TRUE
           /\ crashesUsed' = crashesUsed + 1
           /\ recovered' = TRUE
           /\ writerState' = "Recovered"
           /\ inflightBatch' = {}
           /\ pendingQueue' = <<>>
           /\ acceptedSlots' = recSlots
           /\ recoveredTickets' = recTickets
           /\ durableTicket' = newDurable
           /\ acceptedBadSlot' = (acceptedBadSlot \/ badSlot)
    /\ UNCHANGED <<slots, nextSlot, nextTicket, ackedTickets, sawCoalesced>>

Done ==
    /\ crashed
    /\ recovered

Next ==
    \/ SubmitCommit
    \/ StartBatch
    \/ AbsorbCommit
    \/ AbsorbDropMiddle
    \/ WriteInPlace(TRUE)
    \/ WriteInPlace(FALSE)
    \/ EarlyAckBatch
    \/ Fdatasync
    \/ CrashAndRecover
    \/ (Done /\ UNCHANGED vars)

Spec == Init /\ [][Next]_vars

AckedAlwaysDurable ==
    \A t \in ackedTickets : t <= durableTicket

RecoveredNeverTornOrZero ==
    /\ ~acceptedBadSlot
    /\ \A s \in acceptedSlots : (slots[s].kind = "DurableFrame" /\ slots[s].crcOk)

TicketContiguity ==
    recovered => (recoveredTickets = 1..durableTicket)

ReachWitnessNotFound ==
    ~(sawCoalesced
      /\ recovered
      /\ ~acceptedBadSlot
      /\ Cardinality(ackedTickets) >= 2
      /\ recoveredTickets = ackedTickets)
=========================================================================
