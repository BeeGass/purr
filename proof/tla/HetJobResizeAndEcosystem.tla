---------------------- MODULE HetJobResizeAndEcosystem ----------------------
(*
Models three interacting scheduling and storage safety guarantees:
- Atomic all-or-nothing placement of a two-component HetJob across nodes
  n1 and n2 (either both components commit or zero nodes are held).
- Live running-job NumNodes shrink releasing n2 exactly once so a waiting
  job can reuse it without double-freeing capacity.
- Burst-buffer reservation and stage-out failure teardown fencing (unforced
  teardown cannot release StageOutFailed data).
*)
EXTENDS Naturals, FiniteSets

CONSTANTS Mutations

Nodes == {"n1", "n2"}

VARIABLES
    nodeHolder,       \* [Nodes -> {"free", "het1", "het2", "bg"}]
    hetState,         \* "Pending"|"Comp1Only"|"Running"|"Shrunk"|"RolledBack"|"Finished"
    hetNodesHeld,     \* SUBSET Nodes currently held by the HetJob
    bgRunning,        \* BOOLEAN: competing small job occupies n2
    freeCount,        \* Tracked free node count (0..5; mutant DoubleFree increments twice)
    partialHold,      \* TRUE if HetJob ever held only comp1 after comp2 failed
    doubleFreed,      \* TRUE if n2 was ever released twice by shrink
    bbState,          \* "None"|"Reserved"|"StagingOut"|"StageOutFailed"|"Released"
    bbUsed,           \* Burst-buffer GiB units in use (0..2)
    bbUnforcedLoss,   \* TRUE if StageOutFailed was released without force
    sawResize,        \* Reachability witness: live shrink succeeded
    sawBgAfterResize, \* Reachability witness: bg acquired n2 freed by shrink
    sawStageOutFail   \* Reachability witness: stage-out failed and was fenced

vars == <<
    nodeHolder, hetState, hetNodesHeld, bgRunning, freeCount,
    partialHold, doubleFreed, bbState, bbUsed, bbUnforcedLoss,
    sawResize, sawBgAfterResize, sawStageOutFail
>>

Init ==
    /\ nodeHolder = [n \in Nodes |-> "free"]
    /\ hetState = "Pending"
    /\ hetNodesHeld = {}
    /\ bgRunning = FALSE
    /\ freeCount = 2
    /\ partialHold = FALSE
    /\ doubleFreed = FALSE
    /\ bbState = "None"
    /\ bbUsed = 0
    /\ bbUnforcedLoss = FALSE
    /\ sawResize = FALSE
    /\ sawBgAfterResize = FALSE
    /\ sawStageOutFail = FALSE

TypeOK ==
    /\ nodeHolder \in [Nodes -> {"free", "het1", "het2", "bg"}]
    /\ hetState \in {"Pending", "Comp1Only", "Running", "Shrunk", "RolledBack", "Finished"}
    /\ hetNodesHeld \in SUBSET Nodes
    /\ bgRunning \in BOOLEAN
    /\ freeCount \in 0..5
    /\ partialHold \in BOOLEAN
    /\ doubleFreed \in BOOLEAN
    /\ bbState \in {"None", "Reserved", "StagingOut", "StageOutFailed", "Released"}
    /\ bbUsed \in 0..2
    /\ bbUnforcedLoss \in BOOLEAN
    /\ sawResize \in BOOLEAN
    /\ sawBgAfterResize \in BOOLEAN
    /\ sawStageOutFail \in BOOLEAN

\* Background job acquires free n2 before HetJob places (or after shrink frees n2).
BgStart ==
    /\ ~bgRunning
    /\ ~doubleFreed
    /\ nodeHolder["n2"] = "free"
    /\ hetState \in {"Pending", "Shrunk"}
    /\ nodeHolder' = [nodeHolder EXCEPT !["n2"] = "bg"]
    /\ bgRunning' = TRUE
    /\ freeCount' = freeCount - 1
    /\ sawBgAfterResize' = (sawBgAfterResize \/ hetState = "Shrunk")
    /\ UNCHANGED <<
        hetState, hetNodesHeld, partialHold, doubleFreed,
        bbState, bbUsed, bbUnforcedLoss, sawResize, sawStageOutFail
       >>

BgFinish ==
    /\ bgRunning
    /\ ~doubleFreed
    /\ nodeHolder["n2"] = "bg"
    /\ nodeHolder' = [nodeHolder EXCEPT !["n2"] = "free"]
    /\ bgRunning' = FALSE
    /\ freeCount' = freeCount + 1
    /\ UNCHANGED <<
        hetState, hetNodesHeld, partialHold, doubleFreed,
        bbState, bbUsed, bbUnforcedLoss, sawResize, sawBgAfterResize, sawStageOutFail
       >>

\* Atomic all-or-nothing placement of both HetJob components.
HetTryPlaceAll ==
    /\ hetState = "Pending"
    /\ nodeHolder["n1"] = "free"
    /\ nodeHolder["n2"] = "free"
    /\ nodeHolder' = [n \in Nodes |-> IF n = "n1" THEN "het1" ELSE "het2"]
    /\ hetNodesHeld' = {"n1", "n2"}
    /\ freeCount' = freeCount - 2
    /\ hetState' = "Running"
    /\ UNCHANGED <<
        bgRunning, partialHold, doubleFreed,
        bbState, bbUsed, bbUnforcedLoss, sawResize, sawBgAfterResize, sawStageOutFail
       >>

\* Atomic rollback when n2 is unavailable: leaves nodeHolder and freeCount unchanged.
HetFailRollback ==
    /\ hetState = "Pending"
    /\ nodeHolder["n1"] = "free"
    /\ nodeHolder["n2"] # "free"
    /\ hetState' = "RolledBack"
    /\ UNCHANGED <<
        nodeHolder, hetNodesHeld, bgRunning, freeCount, partialHold, doubleFreed,
        bbState, bbUsed, bbUnforcedLoss, sawResize, sawBgAfterResize, sawStageOutFail
       >>

\* Mutant PartialHetJob: commits comp1 on n1 even though comp2 on n2 cannot fit.
MutantPartialHetJob ==
    /\ "PartialHetJob" \in Mutations
    /\ hetState = "Pending"
    /\ nodeHolder["n1"] = "free"
    /\ nodeHolder["n2"] # "free"
    /\ nodeHolder' = [nodeHolder EXCEPT !["n1"] = "het1"]
    /\ hetNodesHeld' = {"n1"}
    /\ freeCount' = freeCount - 1
    /\ hetState' = "Comp1Only"
    /\ partialHold' = TRUE
    /\ UNCHANGED <<
        bgRunning, doubleFreed,
        bbState, bbUsed, bbUnforcedLoss, sawResize, sawBgAfterResize, sawStageOutFail
       >>

\* Live running-job NumNodes shrink releasing n2 once.
HetShrink ==
    /\ hetState = "Running"
    /\ hetNodesHeld = {"n1", "n2"}
    /\ nodeHolder' = [nodeHolder EXCEPT !["n2"] = "free"]
    /\ hetNodesHeld' = {"n1"}
    /\ freeCount' = freeCount + 1
    /\ hetState' = "Shrunk"
    /\ sawResize' = TRUE
    /\ UNCHANGED <<
        bgRunning, partialHold, doubleFreed,
        bbState, bbUsed, bbUnforcedLoss, sawBgAfterResize, sawStageOutFail
       >>

\* Mutant ResizeDoubleFree: credits n2 back to freeCount a second time after shrink.
MutantDoubleFree ==
    /\ "ResizeDoubleFree" \in Mutations
    /\ hetState = "Shrunk"
    /\ ~doubleFreed
    /\ freeCount < 4
    /\ freeCount' = freeCount + 1
    /\ doubleFreed' = TRUE
    /\ UNCHANGED <<
        nodeHolder, hetState, hetNodesHeld, bgRunning, partialHold,
        bbState, bbUsed, bbUnforcedLoss, sawResize, sawBgAfterResize, sawStageOutFail
       >>

\* HetJob finishes and releases all remaining held nodes.
HetFinish ==
    /\ hetState \in {"Running", "Shrunk"}
    /\ ~doubleFreed
    /\ nodeHolder' = [n \in Nodes |-> IF n \in hetNodesHeld THEN "free" ELSE nodeHolder[n]]
    /\ freeCount' = freeCount + Cardinality(hetNodesHeld)
    /\ hetNodesHeld' = {}
    /\ hetState' = "Finished"
    /\ UNCHANGED <<
        bgRunning, partialHold, doubleFreed,
        bbState, bbUsed, bbUnforcedLoss, sawResize, sawBgAfterResize, sawStageOutFail
       >>

\* Burst-buffer lifecycle with unforced StageOutFailed teardown fence.
BbReserve ==
    /\ bbState = "None"
    /\ bbState' = "Reserved"
    /\ bbUsed' = 1
    /\ UNCHANGED <<
        nodeHolder, hetState, hetNodesHeld, bgRunning, freeCount, partialHold, doubleFreed,
        bbUnforcedLoss, sawResize, sawBgAfterResize, sawStageOutFail
       >>

BbBeginStageOut ==
    /\ bbState = "Reserved"
    /\ bbState' = "StagingOut"
    /\ UNCHANGED <<
        nodeHolder, hetState, hetNodesHeld, bgRunning, freeCount, partialHold, doubleFreed,
        bbUsed, bbUnforcedLoss, sawResize, sawBgAfterResize, sawStageOutFail
       >>

BbStageOutOk ==
    /\ bbState = "StagingOut"
    /\ bbState' = "Released"
    /\ bbUsed' = 0
    /\ UNCHANGED <<
        nodeHolder, hetState, hetNodesHeld, bgRunning, freeCount, partialHold, doubleFreed,
        bbUnforcedLoss, sawResize, sawBgAfterResize, sawStageOutFail
       >>

BbStageOutFail ==
    /\ bbState = "StagingOut"
    /\ bbState' = "StageOutFailed"
    /\ sawStageOutFail' = TRUE
    /\ UNCHANGED <<
        nodeHolder, hetState, hetNodesHeld, bgRunning, freeCount, partialHold, doubleFreed,
        bbUsed, bbUnforcedLoss, sawResize, sawBgAfterResize
       >>

BbForceTeardown ==
    /\ bbState = "StageOutFailed"
    /\ bbState' = "Released"
    /\ bbUsed' = 0
    /\ UNCHANGED <<
        nodeHolder, hetState, hetNodesHeld, bgRunning, freeCount, partialHold, doubleFreed,
        bbUnforcedLoss, sawResize, sawBgAfterResize, sawStageOutFail
       >>

\* Mutant BbFenceLost: unforced teardown releases StageOutFailed data silently.
MutantBbUnforcedTeardown ==
    /\ "BbFenceLost" \in Mutations
    /\ bbState = "StageOutFailed"
    /\ bbState' = "Released"
    /\ bbUsed' = 0
    /\ bbUnforcedLoss' = TRUE
    /\ UNCHANGED <<
        nodeHolder, hetState, hetNodesHeld, bgRunning, freeCount, partialHold, doubleFreed,
        sawResize, sawBgAfterResize, sawStageOutFail
       >>

Done ==
    \/ (hetState \in {"RolledBack", "Finished"} /\ ~bgRunning /\ bbState = "Released")
    \/ (partialHold /\ ~bgRunning /\ bbState = "Released")
    \/ (doubleFreed /\ bbState = "Released")

Next ==
    \/ BgStart
    \/ BgFinish
    \/ HetTryPlaceAll
    \/ HetFailRollback
    \/ MutantPartialHetJob
    \/ HetShrink
    \/ MutantDoubleFree
    \/ HetFinish
    \/ BbReserve
    \/ BbBeginStageOut
    \/ BbStageOutOk
    \/ BbStageOutFail
    \/ BbForceTeardown
    \/ MutantBbUnforcedTeardown
    \/ (Done /\ UNCHANGED vars)

Spec == Init /\ [][Next]_vars

NoUnforcedBbDataLoss ==
    ~bbUnforcedLoss

HetJobAllOrNothing ==
    /\ ~partialHold
    /\ hetState # "Comp1Only"

NodeCapacityConserved ==
    /\ ~doubleFreed
    /\ freeCount = Cardinality({n \in Nodes : nodeHolder[n] = "free"})
    /\ freeCount + Cardinality(hetNodesHeld) + (IF bgRunning THEN 1 ELSE 0) = 2

BbPoolConserved ==
    /\ bbUsed <= 2
    /\ (bbState \in {"None", "Released"} => bbUsed = 0)
    /\ (bbState \in {"Reserved", "StagingOut", "StageOutFailed"} => bbUsed = 1)

ReachWitnessNotFound ==
    ~(hetState = "Finished"
      /\ sawResize
      /\ sawBgAfterResize
      /\ bbState = "Released"
      /\ sawStageOutFail
      /\ ~bgRunning
      /\ ~partialHold
      /\ ~doubleFreed
      /\ ~bbUnforcedLoss)
=============================================================================
