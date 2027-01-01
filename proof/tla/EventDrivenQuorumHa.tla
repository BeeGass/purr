------------------------ MODULE EventDrivenQuorumHa ------------------------
(*
Models event-driven HA replication and fencing across primary loss:
- Primary runs in epoch 1 with RWF_DSYNC WAL commits (tickets 1..2) and
  signals replicatorWake atomically on each primary WAL sync.
- SyncMode is chosen nondeterministically at Init from {"AsyncPush", "Quorum"}.
  In Quorum mode, tickets are acknowledged only after standby WAL persistence.
- Upon primary crash (with optional primaryDiskLost), standby detects
  ECONNREFUSED, disables acceptSync BEFORE promoting to epoch 2, fences any
  late in-flight epoch-1 PHSF frame, and commits ticket 3 in epoch 2.
*)
EXTENDS Naturals, FiniteSets

CONSTANTS Mutations

Tickets == 1..3
Epochs == {1, 2}
SyncModes == {"AsyncPush", "Quorum"}
Nodes == {"primary", "standby"}

VARIABLES
    syncMode,          \* "AsyncPush" | "Quorum" chosen at Init
    primaryAlive,      \* TRUE while epoch-1 primary is running
    primaryEpoch,      \* 1 for the initial primary
    primaryDiskLost,   \* TRUE if primary crash also lost primary WAL disk
    primaryWal,        \* Highest epoch-1 ticket synced on primary (0..2)
    primaryTickets,    \* Surviving epoch-1 tickets on primary disk
    standbyRole,       \* "Standby" | "DetectingRefused" | "FencingSync" | "Primary"
    standbyEpoch,      \* 0 while standby, 2 after promotion
    acceptSync,        \* TRUE while standby accepts epoch-1 PHSF sync frames
    standbyWal,        \* Set of tickets persisted in standby WAL
    standbyMaxEp1,     \* Highest epoch-1 PHSF sequence accepted before promotion
    promotedBaseWal,   \* Snapshot of standbyWal at the instant of epoch-2 promotion
    standbyWalEp2,     \* Epoch-2 tickets written after promotion
    leaderHist,        \* Set of <<epoch, node>> leadership grants
    replicatorWake,    \* Atomic wakeup flag signaled on primary RWF_DSYNC commit
    standbySent,       \* Highest epoch-1 ticket already placed into inFlightFrames
    inFlightFrames,    \* Subset of {1, 2} representing epoch-1 PHSF prefix frames
    ackedTickets,      \* Set of tickets acknowledged to clients
    lateFrameArrived,  \* TRUE once a late epoch-1 PHSF frame reached promoted primary
    lateSyncClobbered, \* TRUE if a late epoch-1 frame mutated the promoted store
    ep1TicketAcked,    \* Witness: at least one epoch-1 ticket acknowledged
    ep2Committed,      \* Witness: post-promotion epoch-2 commit persisted
    sawWakeAndSync     \* Witness: primary commit woke replicator and sent a frame

vars == <<
    syncMode, primaryAlive, primaryEpoch, primaryDiskLost, primaryWal,
    primaryTickets, standbyRole, standbyEpoch, acceptSync, standbyWal,
    standbyMaxEp1, promotedBaseWal, standbyWalEp2, leaderHist, replicatorWake,
    standbySent, inFlightFrames, ackedTickets, lateFrameArrived,
    lateSyncClobbered, ep1TicketAcked, ep2Committed, sawWakeAndSync
>>

Init ==
    /\ syncMode \in SyncModes
    /\ primaryAlive = TRUE
    /\ primaryEpoch = 1
    /\ primaryDiskLost = FALSE
    /\ primaryWal = 0
    /\ primaryTickets = {}
    /\ standbyRole = "Standby"
    /\ standbyEpoch = 0
    /\ acceptSync = TRUE
    /\ standbyWal = {}
    /\ standbyMaxEp1 = 0
    /\ promotedBaseWal = {}
    /\ standbyWalEp2 = {}
    /\ leaderHist = {<<1, "primary">>}
    /\ replicatorWake = FALSE
    /\ standbySent = 0
    /\ inFlightFrames = {}
    /\ ackedTickets = {}
    /\ lateFrameArrived = FALSE
    /\ lateSyncClobbered = FALSE
    /\ ep1TicketAcked = FALSE
    /\ ep2Committed = FALSE
    /\ sawWakeAndSync = FALSE

TypeOK ==
    /\ syncMode \in SyncModes
    /\ primaryAlive \in BOOLEAN
    /\ primaryEpoch \in Epochs
    /\ primaryDiskLost \in BOOLEAN
    /\ primaryWal \in 0..2
    /\ primaryTickets \in SUBSET {1, 2}
    /\ standbyRole \in {"Standby", "DetectingRefused", "FencingSync", "Primary"}
    /\ standbyEpoch \in {0, 2}
    /\ acceptSync \in BOOLEAN
    /\ standbyWal \in SUBSET Tickets
    /\ standbyMaxEp1 \in 0..2
    /\ promotedBaseWal \in SUBSET Tickets
    /\ standbyWalEp2 \in SUBSET {3}
    /\ leaderHist \in SUBSET (Epochs \X Nodes)
    /\ replicatorWake \in BOOLEAN
    /\ standbySent \in 0..2
    /\ inFlightFrames \in SUBSET {1, 2}
    /\ ackedTickets \in SUBSET Tickets
    /\ lateFrameArrived \in BOOLEAN
    /\ lateSyncClobbered \in BOOLEAN
    /\ ep1TicketAcked \in BOOLEAN
    /\ ep2Committed \in BOOLEAN
    /\ sawWakeAndSync \in BOOLEAN

\* Primary appends and RWF_DSYNC-flushes the next epoch-1 ticket, atomically waking replicator.
PrimaryWalCommit ==
    /\ primaryAlive
    /\ primaryWal < 2
    /\ LET nextTicket == primaryWal + 1
       IN  /\ primaryWal' = nextTicket
           /\ primaryTickets' = primaryTickets \cup {nextTicket}
           /\ replicatorWake' = TRUE
           /\ IF syncMode = "AsyncPush" THEN
                  /\ ackedTickets' = ackedTickets \cup {nextTicket}
                  /\ ep1TicketAcked' = TRUE
              ELSE
                  /\ UNCHANGED <<ackedTickets, ep1TicketAcked>>
    /\ UNCHANGED <<
        syncMode, primaryAlive, primaryEpoch, primaryDiskLost,
        standbyRole, standbyEpoch, acceptSync, standbyWal, standbyMaxEp1,
        promotedBaseWal, standbyWalEp2, leaderHist, standbySent,
        inFlightFrames, lateFrameArrived, lateSyncClobbered,
        ep2Committed, sawWakeAndSync
       >>

\* Mutant MissedWake: commits to primary WAL without signaling replicatorWake.
MutantPrimaryCommitMissedWake ==
    /\ "MissedWake" \in Mutations
    /\ primaryAlive
    /\ primaryWal < 2
    /\ LET nextTicket == primaryWal + 1
       IN  /\ primaryWal' = nextTicket
           /\ primaryTickets' = primaryTickets \cup {nextTicket}
           /\ IF syncMode = "AsyncPush" THEN
                  /\ ackedTickets' = ackedTickets \cup {nextTicket}
                  /\ ep1TicketAcked' = TRUE
              ELSE
                  /\ UNCHANGED <<ackedTickets, ep1TicketAcked>>
    /\ UNCHANGED <<
        syncMode, primaryAlive, primaryEpoch, primaryDiskLost,
        standbyRole, standbyEpoch, acceptSync, standbyWal, standbyMaxEp1,
        promotedBaseWal, standbyWalEp2, leaderHist, replicatorWake,
        standbySent, inFlightFrames, lateFrameArrived, lateSyncClobbered,
        ep2Committed, sawWakeAndSync
       >>

\* Replicator wakes and pushes the next epoch-1 PHSF prefix frame.
ReplicatorSendFrame ==
    /\ primaryAlive
    /\ replicatorWake
    /\ standbySent < primaryWal
    /\ LET nextSeq == standbySent + 1
       IN  /\ standbySent' = nextSeq
           /\ inFlightFrames' = inFlightFrames \cup {nextSeq}
           /\ replicatorWake' = (nextSeq < primaryWal)
           /\ sawWakeAndSync' = TRUE
    /\ UNCHANGED <<
        syncMode, primaryAlive, primaryEpoch, primaryDiskLost, primaryWal,
        primaryTickets, standbyRole, standbyEpoch, acceptSync, standbyWal,
        standbyMaxEp1, promotedBaseWal, standbyWalEp2, leaderHist,
        ackedTickets, lateFrameArrived, lateSyncClobbered,
        ep1TicketAcked, ep2Committed
       >>

\* Pre-promotion standby applies monotonic epoch-1 PHSF sync frames while acceptSync is open.
StandbyReceiveSyncFrame(k) ==
    /\ k \in inFlightFrames
    /\ standbyRole # "Primary"
    /\ acceptSync
    /\ inFlightFrames' = inFlightFrames \ {k}
    /\ IF k > standbyMaxEp1 THEN
           /\ standbyMaxEp1' = k
           /\ standbyWal' = standbyWal \cup (1..k)
       ELSE
           /\ UNCHANGED <<standbyMaxEp1, standbyWal>>
    /\ UNCHANGED <<
        syncMode, primaryAlive, primaryEpoch, primaryDiskLost, primaryWal,
        primaryTickets, standbyRole, standbyEpoch, acceptSync,
        promotedBaseWal, standbyWalEp2, leaderHist, replicatorWake,
        standbySent, ackedTickets, lateFrameArrived, lateSyncClobbered,
        ep1TicketAcked, ep2Committed, sawWakeAndSync
       >>

\* Quorum mode acknowledges an epoch-1 ticket only after standby persistence.
QuorumAckTicket(t) ==
    /\ syncMode = "Quorum"
    /\ primaryAlive
    /\ t \in {1, 2}
    /\ t \in primaryTickets
    /\ t \in standbyWal
    /\ t \notin ackedTickets
    /\ ackedTickets' = ackedTickets \cup {t}
    /\ ep1TicketAcked' = TRUE
    /\ UNCHANGED <<
        syncMode, primaryAlive, primaryEpoch, primaryDiskLost, primaryWal,
        primaryTickets, standbyRole, standbyEpoch, acceptSync, standbyWal,
        standbyMaxEp1, promotedBaseWal, standbyWalEp2, leaderHist,
        replicatorWake, standbySent, inFlightFrames, lateFrameArrived,
        lateSyncClobbered, ep2Committed, sawWakeAndSync
       >>

\* Mutant EarlyAck: acknowledges a Quorum-mode ticket before standby persists it.
MutantEarlyQuorumAck(t) ==
    /\ "EarlyAck" \in Mutations
    /\ syncMode = "Quorum"
    /\ primaryAlive
    /\ t \in {1, 2}
    /\ t \in primaryTickets
    /\ t \notin standbyWal
    /\ t \notin ackedTickets
    /\ ackedTickets' = ackedTickets \cup {t}
    /\ ep1TicketAcked' = TRUE
    /\ UNCHANGED <<
        syncMode, primaryAlive, primaryEpoch, primaryDiskLost, primaryWal,
        primaryTickets, standbyRole, standbyEpoch, acceptSync, standbyWal,
        standbyMaxEp1, promotedBaseWal, standbyWalEp2, leaderHist,
        replicatorWake, standbySent, inFlightFrames, lateFrameArrived,
        lateSyncClobbered, ep2Committed, sawWakeAndSync
       >>

\* Abrupt primary crash with optional total loss of primary WAL disk.
PrimaryCrash(diskLost) ==
    /\ primaryAlive
    /\ diskLost \in BOOLEAN
    /\ primaryAlive' = FALSE
    /\ primaryDiskLost' = diskLost
    /\ primaryTickets' = (IF diskLost THEN {} ELSE primaryTickets)
    /\ replicatorWake' = FALSE
    /\ UNCHANGED <<
        syncMode, primaryEpoch, primaryWal, standbyRole, standbyEpoch,
        acceptSync, standbyWal, standbyMaxEp1, promotedBaseWal, standbyWalEp2,
        leaderHist, standbySent, inFlightFrames, ackedTickets,
        lateFrameArrived, lateSyncClobbered, ep1TicketAcked,
        ep2Committed, sawWakeAndSync
       >>

\* Standby probes primary socket and detects ECONNREFUSED after crash.
StandbyDetectRefused ==
    /\ ~primaryAlive
    /\ standbyRole = "Standby"
    /\ standbyRole' = "DetectingRefused"
    /\ UNCHANGED <<
        syncMode, primaryAlive, primaryEpoch, primaryDiskLost, primaryWal,
        primaryTickets, standbyEpoch, acceptSync, standbyWal, standbyMaxEp1,
        promotedBaseWal, standbyWalEp2, leaderHist, replicatorWake,
        standbySent, inFlightFrames, ackedTickets, lateFrameArrived,
        lateSyncClobbered, ep1TicketAcked, ep2Committed, sawWakeAndSync
       >>

\* Standby disables acceptSync BEFORE opening or mutating promoted epoch-2 store.
StandbyDisableAcceptSync ==
    /\ standbyRole = "DetectingRefused"
    /\ acceptSync' = FALSE
    /\ standbyRole' = "FencingSync"
    /\ UNCHANGED <<
        syncMode, primaryAlive, primaryEpoch, primaryDiskLost, primaryWal,
        primaryTickets, standbyEpoch, standbyWal, standbyMaxEp1,
        promotedBaseWal, standbyWalEp2, leaderHist, replicatorWake,
        standbySent, inFlightFrames, ackedTickets, lateFrameArrived,
        lateSyncClobbered, ep1TicketAcked, ep2Committed, sawWakeAndSync
       >>

\* Standby promotes to epoch 2 once sync ingress is fenced off.
StandbyPromoteEpoch2 ==
    /\ standbyRole = "FencingSync"
    /\ ~acceptSync
    /\ standbyRole' = "Primary"
    /\ standbyEpoch' = 2
    /\ promotedBaseWal' = standbyWal
    /\ leaderHist' = leaderHist \cup {<<2, "standby">>}
    /\ UNCHANGED <<
        syncMode, primaryAlive, primaryEpoch, primaryDiskLost, primaryWal,
        primaryTickets, acceptSync, standbyWal, standbyMaxEp1, standbyWalEp2,
        replicatorWake, standbySent, inFlightFrames, ackedTickets,
        lateFrameArrived, lateSyncClobbered, ep1TicketAcked,
        ep2Committed, sawWakeAndSync
       >>

\* Mutant LateSyncSink: promotes to epoch 2 while leaving acceptSync open.
MutantPromoteKeepSyncOpen ==
    /\ "LateSyncSink" \in Mutations
    /\ standbyRole = "DetectingRefused"
    /\ standbyRole' = "Primary"
    /\ standbyEpoch' = 2
    /\ promotedBaseWal' = standbyWal
    /\ leaderHist' = leaderHist \cup {<<2, "standby">>}
    /\ UNCHANGED <<
        syncMode, primaryAlive, primaryEpoch, primaryDiskLost, primaryWal,
        primaryTickets, acceptSync, standbyWal, standbyMaxEp1, standbyWalEp2,
        replicatorWake, standbySent, inFlightFrames, ackedTickets,
        lateFrameArrived, lateSyncClobbered, ep1TicketAcked,
        ep2Committed, sawWakeAndSync
       >>

\* Late epoch-1 PHSF frame arrives after promotion: fenced when ~acceptSync,
\* otherwise injects/clobbers the promoted store without dropping quorum-acked entries.
LateSyncArriveAfterPromotion(k) ==
    /\ k \in inFlightFrames
    /\ standbyRole = "Primary"
    /\ inFlightFrames' = inFlightFrames \ {k}
    /\ lateFrameArrived' = TRUE
    /\ IF acceptSync THEN
           /\ lateSyncClobbered' = TRUE
           /\ standbyWal' = (
                IF (standbyWalEp2 \ ackedTickets) # {}
                THEN promotedBaseWal \cup (1..k)
                ELSE standbyWal \cup (1..k)
              )
       ELSE
           /\ UNCHANGED <<lateSyncClobbered, standbyWal>>
    /\ UNCHANGED <<
        syncMode, primaryAlive, primaryEpoch, primaryDiskLost, primaryWal,
        primaryTickets, standbyRole, standbyEpoch, acceptSync, standbyMaxEp1,
        promotedBaseWal, standbyWalEp2, leaderHist, replicatorWake,
        standbySent, ackedTickets, ep1TicketAcked, ep2Committed, sawWakeAndSync
       >>

\* Promoted epoch-2 primary persists ticket 3 durably and acknowledges it.
StandbyEpoch2Commit ==
    /\ standbyRole = "Primary"
    /\ ~ep2Committed
    /\ standbyWalEp2' = {3}
    /\ standbyWal' = standbyWal \cup {3}
    /\ ackedTickets' = ackedTickets \cup {3}
    /\ ep2Committed' = TRUE
    /\ UNCHANGED <<
        syncMode, primaryAlive, primaryEpoch, primaryDiskLost, primaryWal,
        primaryTickets, standbyRole, standbyEpoch, acceptSync, standbyMaxEp1,
        promotedBaseWal, leaderHist, replicatorWake, standbySent,
        inFlightFrames, lateFrameArrived, lateSyncClobbered,
        ep1TicketAcked, sawWakeAndSync
       >>

Done ==
    /\ ~primaryAlive
    /\ standbyRole = "Primary"
    /\ ep2Committed
    /\ inFlightFrames = {}

Next ==
    \/ PrimaryWalCommit
    \/ MutantPrimaryCommitMissedWake
    \/ ReplicatorSendFrame
    \/ \E k \in inFlightFrames : StandbyReceiveSyncFrame(k)
    \/ \E t \in {1, 2} : QuorumAckTicket(t)
    \/ \E t \in {1, 2} : MutantEarlyQuorumAck(t)
    \/ \E d \in BOOLEAN : PrimaryCrash(d)
    \/ StandbyDetectRefused
    \/ StandbyDisableAcceptSync
    \/ StandbyPromoteEpoch2
    \/ MutantPromoteKeepSyncOpen
    \/ \E k \in inFlightFrames : LateSyncArriveAfterPromotion(k)
    \/ StandbyEpoch2Commit
    \/ (Done /\ UNCHANGED vars)

Spec == Init /\ [][Next]_vars

SinglePrimaryPerEpoch ==
    /\ \A e \in Epochs, n1, n2 \in Nodes :
           (<<e, n1>> \in leaderHist /\ <<e, n2>> \in leaderHist) => n1 = n2
    /\ ~(primaryAlive /\ standbyRole = "Primary" /\ primaryEpoch = standbyEpoch)

QuorumAckSurvivesPrimaryLoss ==
    syncMode = "Quorum" => (ackedTickets \subseteq standbyWal)

PromotedStoreFencedFromLateSync ==
    /\ ~lateSyncClobbered
    /\ (standbyRole = "Primary" => ~acceptSync)
    /\ (standbyRole = "Primary" => (promotedBaseWal \subseteq standbyWal /\ standbyWalEp2 \subseteq standbyWal))

DirtyWalAlwaysWakesReplicator ==
    (primaryAlive /\ standbySent < primaryWal) => (replicatorWake \/ inFlightFrames # {})

ReachWitnessNotFound ==
    ~(syncMode = "Quorum"
      /\ ep1TicketAcked
      /\ sawWakeAndSync
      /\ primaryDiskLost
      /\ standbyRole = "Primary"
      /\ standbyEpoch = 2
      /\ ~acceptSync
      /\ lateFrameArrived
      /\ ~lateSyncClobbered
      /\ ep2Committed
      /\ ackedTickets \subseteq standbyWal)
=============================================================================
