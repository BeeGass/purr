----------------------- MODULE SharedGpuEnergyMeter -----------------------
(*
Models proportional shared-GPU energy attribution over a cumulative NVML
counter (0..6), two managed shard jobs, an unmanaged stranger process,
mid-interval job join/leave, counter reset faults, and warm-meter reuse:
- Managed jobs are billed strictly on presentAtStart membership, excluding
  mid-interval arrivals and dividing delta by (managedStart + strangerWeight).
- A counter reset regression yields delta = 0 (fail-safe non-negative charge).
- Back-to-back GPU intervals inside MaxIdleTicks == 2 reuse the warm meter
  without respawning; reaching idleTicks == 2 stops the meter to "Off".
*)
EXTENDS Naturals, FiniteSets

CONSTANTS Mutations

Jobs == {1, 2}
MaxCounter == 6
MaxIdleTicks == 2
MaxIntervals == 2

VARIABLES
    nvmlCounter,          \* Cumulative hardware energy counter (0..MaxCounter)
    baselineCounter,      \* Counter baseline captured when opening active interval
    intervalOpen,         \* TRUE while a measurement interval is active
    intervalsClosed,      \* Number of intervals closed (0..MaxIntervals)
    runsStarted,          \* Number of intervals started (0..MaxIntervals)
    advancedInInterval,   \* TRUE once counter advanced inside the open interval
    presentAtStart,       \* [Jobs -> BOOLEAN] jobs present when interval opened
    presentAtEnd,         \* [Jobs -> BOOLEAN] jobs present when interval closes
    strangerWeight,       \* Unmanaged process share weight in current interval ({0, 1})
    resetOccurred,        \* TRUE if a counter reset fault happened in current interval
    lastDeviceDelta,      \* Device energy delta recorded at most recent interval close
    lastTotalWeight,      \* Snapshot of managedStart + strangerWeight at close (0..3)
    lastStrangerWeight,   \* Snapshot of strangerWeight at close ({0, 1})
    lastCharged,          \* [Jobs -> 0..MaxCounter] energy billed at last close
    meterState,           \* "Off" | "Active" | "WarmIdle"
    idleTicks,            \* Idle ticks elapsed since last close (0..MaxIdleTicks)
    spawnCount,           \* Total meter process spawns (0..MaxIntervals)
    warmReused,           \* Witness: back-to-back interval reused warm meter
    stoppedOnExpiry,      \* Witness: warm meter transitioned WarmIdle -> Off at expiry
    sawStrangerExcluded,  \* Witness: closed positive-delta interval with stranger > 0
    sawMidJoin,           \* Witness: closed interval with mid-interval job arrival
    sawCounterReset       \* Witness: closed interval after a counter reset fault

vars == <<
    nvmlCounter, baselineCounter, intervalOpen, intervalsClosed, runsStarted,
    advancedInInterval, presentAtStart, presentAtEnd, strangerWeight,
    resetOccurred, lastDeviceDelta, lastTotalWeight, lastStrangerWeight,
    lastCharged, meterState, idleTicks, spawnCount, warmReused,
    stoppedOnExpiry, sawStrangerExcluded, sawMidJoin, sawCounterReset
>>

Init ==
    /\ nvmlCounter = 0
    /\ baselineCounter = 0
    /\ intervalOpen = FALSE
    /\ intervalsClosed = 0
    /\ runsStarted = 0
    /\ advancedInInterval = FALSE
    /\ presentAtStart = [j \in Jobs |-> FALSE]
    /\ presentAtEnd = [j \in Jobs |-> FALSE]
    /\ strangerWeight = 0
    /\ resetOccurred = FALSE
    /\ lastDeviceDelta = 0
    /\ lastTotalWeight = 0
    /\ lastStrangerWeight = 0
    /\ lastCharged = [j \in Jobs |-> 0]
    /\ meterState = "Off"
    /\ idleTicks = 0
    /\ spawnCount = 0
    /\ warmReused = FALSE
    /\ stoppedOnExpiry = FALSE
    /\ sawStrangerExcluded = FALSE
    /\ sawMidJoin = FALSE
    /\ sawCounterReset = FALSE

TypeOK ==
    /\ nvmlCounter \in 0..MaxCounter
    /\ baselineCounter \in 0..MaxCounter
    /\ intervalOpen \in BOOLEAN
    /\ intervalsClosed \in 0..MaxIntervals
    /\ runsStarted \in 0..MaxIntervals
    /\ advancedInInterval \in BOOLEAN
    /\ presentAtStart \in [Jobs -> BOOLEAN]
    /\ presentAtEnd \in [Jobs -> BOOLEAN]
    /\ strangerWeight \in {0, 1}
    /\ resetOccurred \in BOOLEAN
    /\ lastDeviceDelta \in 0..MaxCounter
    /\ lastTotalWeight \in 0..3
    /\ lastStrangerWeight \in {0, 1}
    /\ lastCharged \in [Jobs -> 0..MaxCounter]
    /\ meterState \in {"Off", "Active", "WarmIdle"}
    /\ idleTicks \in 0..MaxIdleTicks
    /\ spawnCount \in 0..MaxIntervals
    /\ warmReused \in BOOLEAN
    /\ stoppedOnExpiry \in BOOLEAN
    /\ sawStrangerExcluded \in BOOLEAN
    /\ sawMidJoin \in BOOLEAN
    /\ sawCounterReset \in BOOLEAN

\* Starts a GPU interval, reusing a WarmIdle meter without spawning when idleTicks < MaxIdleTicks.
OpenInterval(startJobs, sWeight) ==
    /\ ~intervalOpen
    /\ intervalsClosed < MaxIntervals
    /\ startJobs \in ((SUBSET Jobs) \ {{}})
    /\ sWeight \in {0, 1}
    /\ intervalOpen' = TRUE
    /\ baselineCounter' = nvmlCounter
    /\ runsStarted' = runsStarted + 1
    /\ advancedInInterval' = FALSE
    /\ presentAtStart' = [j \in Jobs |-> j \in startJobs]
    /\ presentAtEnd' = [j \in Jobs |-> j \in startJobs]
    /\ strangerWeight' = sWeight
    /\ resetOccurred' = FALSE
    /\ lastDeviceDelta' = 0
    /\ lastTotalWeight' = 0
    /\ lastStrangerWeight' = 0
    /\ lastCharged' = [j \in Jobs |-> 0]
    /\ meterState' = "Active"
    /\ idleTicks' = 0
    /\ IF meterState = "Off" THEN
           /\ spawnCount' = spawnCount + 1
           /\ UNCHANGED warmReused
       ELSE
           /\ UNCHANGED spawnCount
           /\ warmReused' = TRUE
    /\ UNCHANGED <<
        nvmlCounter, intervalsClosed, stoppedOnExpiry,
        sawStrangerExcluded, sawMidJoin, sawCounterReset
       >>

\* Advances the cumulative NVML energy counter once inside an open interval.
AdvanceCounter(delta) ==
    /\ intervalOpen
    /\ ~advancedInInterval
    /\ ~resetOccurred
    /\ delta \in 1..3
    /\ nvmlCounter + delta <= MaxCounter
    /\ nvmlCounter' = nvmlCounter + delta
    /\ advancedInInterval' = TRUE
    /\ UNCHANGED <<
        baselineCounter, intervalOpen, intervalsClosed, runsStarted,
        presentAtStart, presentAtEnd, strangerWeight, resetOccurred,
        lastDeviceDelta, lastTotalWeight, lastStrangerWeight, lastCharged,
        meterState, idleTicks, spawnCount, warmReused, stoppedOnExpiry,
        sawStrangerExcluded, sawMidJoin, sawCounterReset
       >>

\* Injects an NVML counter reset fault (hardware regression to 0).
CounterResetFault ==
    /\ intervalOpen
    /\ ~resetOccurred
    /\ nvmlCounter > 0
    /\ nvmlCounter' = 0
    /\ resetOccurred' = TRUE
    /\ UNCHANGED <<
        baselineCounter, intervalOpen, intervalsClosed, runsStarted,
        advancedInInterval, presentAtStart, presentAtEnd, strangerWeight,
        lastDeviceDelta, lastTotalWeight, lastStrangerWeight, lastCharged,
        meterState, idleTicks, spawnCount, warmReused, stoppedOnExpiry,
        sawStrangerExcluded, sawMidJoin, sawCounterReset
       >>

\* Records a managed shard job joining mid-interval (must not be billed for this interval).
MidIntervalJoin(j) ==
    /\ intervalOpen
    /\ ~presentAtEnd[j]
    /\ presentAtEnd' = [presentAtEnd EXCEPT ![j] = TRUE]
    /\ UNCHANGED <<
        nvmlCounter, baselineCounter, intervalOpen, intervalsClosed,
        runsStarted, advancedInInterval, presentAtStart, strangerWeight,
        resetOccurred, lastDeviceDelta, lastTotalWeight, lastStrangerWeight,
        lastCharged, meterState, idleTicks, spawnCount, warmReused,
        stoppedOnExpiry, sawStrangerExcluded, sawMidJoin, sawCounterReset
       >>

\* Records a managed shard job leaving mid-interval.
MidIntervalLeave(j) ==
    /\ intervalOpen
    /\ presentAtEnd[j]
    /\ presentAtEnd' = [presentAtEnd EXCEPT ![j] = FALSE]
    /\ UNCHANGED <<
        nvmlCounter, baselineCounter, intervalOpen, intervalsClosed,
        runsStarted, advancedInInterval, presentAtStart, strangerWeight,
        resetOccurred, lastDeviceDelta, lastTotalWeight, lastStrangerWeight,
        lastCharged, meterState, idleTicks, spawnCount, warmReused,
        stoppedOnExpiry, sawStrangerExcluded, sawMidJoin, sawCounterReset
       >>

\* Closes an interval and computes safe proportional energy charges.
CloseInterval ==
    /\ intervalOpen
    /\ LET isReset == (resetOccurred \/ nvmlCounter < baselineCounter)
           delta == IF isReset THEN 0 ELSE (nvmlCounter - baselineCounter)
           managedStart == {j \in Jobs : presentAtStart[j]}
           totalW == Cardinality(managedStart) + strangerWeight
           charged == [j \in Jobs |->
               IF j \in managedStart /\ totalW > 0
               THEN delta \div totalW
               ELSE 0]
       IN  /\ intervalOpen' = FALSE
           /\ intervalsClosed' = intervalsClosed + 1
           /\ lastDeviceDelta' = delta
           /\ lastTotalWeight' = totalW
           /\ lastStrangerWeight' = strangerWeight
           /\ lastCharged' = charged
           /\ meterState' = "WarmIdle"
           /\ idleTicks' = 0
           /\ sawStrangerExcluded' = (sawStrangerExcluded \/ (strangerWeight > 0 /\ delta > 0))
           /\ sawMidJoin' = (sawMidJoin \/ \E j \in Jobs : (~presentAtStart[j] /\ presentAtEnd[j]))
           /\ sawCounterReset' = (sawCounterReset \/ isReset)
    /\ UNCHANGED <<
        nvmlCounter, baselineCounter, runsStarted, advancedInInterval,
        presentAtStart, presentAtEnd, strangerWeight, resetOccurred,
        spawnCount, warmReused, stoppedOnExpiry
       >>

\* Mutant Overbill: charges each present job the full device delta when no stranger runs.
MutantCloseOverbill ==
    /\ "Overbill" \in Mutations
    /\ intervalOpen
    /\ ~resetOccurred
    /\ nvmlCounter > baselineCounter
    /\ strangerWeight = 0
    /\ \A j \in Jobs : presentAtStart[j]
    /\ LET delta == nvmlCounter - baselineCounter
           managedStart == {j \in Jobs : presentAtStart[j]}
           totalW == Cardinality(managedStart)
           charged == [j \in Jobs |-> delta]
       IN  /\ intervalOpen' = FALSE
           /\ intervalsClosed' = intervalsClosed + 1
           /\ lastDeviceDelta' = delta
           /\ lastTotalWeight' = totalW
           /\ lastStrangerWeight' = 0
           /\ lastCharged' = charged
           /\ meterState' = "WarmIdle"
           /\ idleTicks' = 0
           /\ sawMidJoin' = (sawMidJoin \/ \E j \in Jobs : (~presentAtStart[j] /\ presentAtEnd[j]))
    /\ UNCHANGED <<
        nvmlCounter, baselineCounter, runsStarted, advancedInInterval,
        presentAtStart, presentAtEnd, strangerWeight, resetOccurred,
        spawnCount, warmReused, stoppedOnExpiry,
        sawStrangerExcluded, sawCounterReset
       >>

\* Mutant BillStranger: omits strangerWeight from the denominator while floor-dividing.
MutantCloseBillStranger ==
    /\ "BillStranger" \in Mutations
    /\ intervalOpen
    /\ ~resetOccurred
    /\ nvmlCounter >= baselineCounter + 2
    /\ strangerWeight = 1
    /\ LET delta == nvmlCounter - baselineCounter
           managedStart == {j \in Jobs : presentAtStart[j]}
           managedW == Cardinality(managedStart)
           totalW == managedW + strangerWeight
           charged == [j \in Jobs |->
               IF j \in managedStart /\ managedW > 0
               THEN delta \div managedW
               ELSE 0]
       IN  /\ intervalOpen' = FALSE
           /\ intervalsClosed' = intervalsClosed + 1
           /\ lastDeviceDelta' = delta
           /\ lastTotalWeight' = totalW
           /\ lastStrangerWeight' = strangerWeight
           /\ lastCharged' = charged
           /\ meterState' = "WarmIdle"
           /\ idleTicks' = 0
           /\ sawStrangerExcluded' = (sawStrangerExcluded \/ delta > 0)
           /\ sawMidJoin' = (sawMidJoin \/ \E j \in Jobs : (~presentAtStart[j] /\ presentAtEnd[j]))
    /\ UNCHANGED <<
        nvmlCounter, baselineCounter, runsStarted, advancedInInterval,
        presentAtStart, presentAtEnd, strangerWeight, resetOccurred,
        spawnCount, warmReused, stoppedOnExpiry, sawCounterReset
       >>

\* Mutant ChargePreArrival: bills using presentAtEnd instead of presentAtStart.
MutantCloseChargePreArrival ==
    /\ "ChargePreArrival" \in Mutations
    /\ intervalOpen
    /\ ~resetOccurred
    /\ nvmlCounter >= baselineCounter + 2
    /\ strangerWeight = 0
    /\ \E j \in Jobs : (~presentAtStart[j] /\ presentAtEnd[j])
    /\ LET delta == nvmlCounter - baselineCounter
           managedStart == {j \in Jobs : presentAtStart[j]}
           managedEnd == {j \in Jobs : presentAtEnd[j]}
           startW == Cardinality(managedStart)
           endW == Cardinality(managedEnd)
           charged == [j \in Jobs |->
               IF j \in managedEnd /\ endW > 0
               THEN delta \div endW
               ELSE 0]
       IN  /\ intervalOpen' = FALSE
           /\ intervalsClosed' = intervalsClosed + 1
           /\ lastDeviceDelta' = delta
           /\ lastTotalWeight' = startW
           /\ lastStrangerWeight' = 0
           /\ lastCharged' = charged
           /\ meterState' = "WarmIdle"
           /\ idleTicks' = 0
           /\ sawMidJoin' = TRUE
    /\ UNCHANGED <<
        nvmlCounter, baselineCounter, runsStarted, advancedInInterval,
        presentAtStart, presentAtEnd, strangerWeight, resetOccurred,
        spawnCount, warmReused, stoppedOnExpiry,
        sawStrangerExcluded, sawCounterReset
       >>

\* Advances warm-meter keepalive idle timer and shuts down cleanly at MaxIdleTicks.
TickIdle ==
    /\ ~intervalOpen
    /\ meterState = "WarmIdle"
    /\ idleTicks < MaxIdleTicks
    /\ IF idleTicks + 1 = MaxIdleTicks THEN
           /\ idleTicks' = MaxIdleTicks
           /\ meterState' = "Off"
           /\ stoppedOnExpiry' = TRUE
       ELSE
           /\ idleTicks' = idleTicks + 1
           /\ UNCHANGED <<meterState, stoppedOnExpiry>>
    /\ UNCHANGED <<
        nvmlCounter, baselineCounter, intervalOpen, intervalsClosed,
        runsStarted, advancedInInterval, presentAtStart, presentAtEnd,
        strangerWeight, resetOccurred, lastDeviceDelta, lastTotalWeight,
        lastStrangerWeight, lastCharged, spawnCount, warmReused,
        sawStrangerExcluded, sawMidJoin, sawCounterReset
       >>

Done ==
    /\ ~intervalOpen
    /\ intervalsClosed = MaxIntervals
    /\ meterState = "Off"

Next ==
    \/ \E sj \in ((SUBSET Jobs) \ {{}}), sw \in {0, 1} : OpenInterval(sj, sw)
    \/ \E d \in 1..3 : AdvanceCounter(d)
    \/ CounterResetFault
    \/ \E j \in Jobs : MidIntervalJoin(j)
    \/ \E j \in Jobs : MidIntervalLeave(j)
    \/ CloseInterval
    \/ MutantCloseOverbill
    \/ MutantCloseBillStranger
    \/ MutantCloseChargePreArrival
    \/ TickIdle
    \/ (Done /\ UNCHANGED vars)

Spec == Init /\ [][Next]_vars

DeviceEnergyConserved ==
    lastCharged[1] + lastCharged[2] <= lastDeviceDelta

StrangerShareExcluded ==
    (lastStrangerWeight > 0 /\ lastTotalWeight > 0) =>
        (lastCharged[1] + lastCharged[2]
         <= (lastDeviceDelta * (lastTotalWeight - lastStrangerWeight)) \div lastTotalWeight)

NoMidIntervalArrivalCharge ==
    \A j \in Jobs : ~presentAtStart[j] => lastCharged[j] = 0

WarmMeterBoundsRespawns ==
    /\ spawnCount <= runsStarted
    /\ (warmReused => spawnCount < runsStarted)
    /\ (meterState = "WarmIdle" => idleTicks < MaxIdleTicks)
    /\ (meterState = "Off" => (idleTicks = 0 \/ idleTicks = MaxIdleTicks))

ReachWitnessNotFound ==
    ~(intervalsClosed = MaxIntervals
      /\ warmReused
      /\ spawnCount = 1
      /\ stoppedOnExpiry
      /\ meterState = "Off"
      /\ sawStrangerExcluded
      /\ sawMidJoin
      /\ sawCounterReset)
=============================================================================
