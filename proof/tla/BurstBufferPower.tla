------------------------ MODULE BurstBufferPower ------------------------
(*
Models burst-buffer reservation/staging/stage-out fencing coupled with node
PowerSaveTracker and RemoteLicenseCache:
- crates/core/src/machine/burst_buffer.rs: pool conservation and unforced
  teardown fence on StageOutFailed until operator force override.
- crates/core/src/machine/power_save.rs: Ready -> Suspending -> Suspended ->
  Booting -> Ready / Down; refuses to suspend an occupied node.
- crates/core/src/sched/remote_license.rs: Fresh -> StaleGrace -> Expired
  cache with cached floor; new grants fail closed on Expired while existing
  leases stay accounted.
*)
EXTENDS Naturals

CONSTANTS Mutations

Jobs == {"j1", "j2"}
PoolCap == 2
LicCap == 2
LicFloor == 1

LicNeed(j) == IF j = "j1" THEN 1 ELSE 2

VARIABLES
    bbPhase,           \* [Jobs -> {"None","Reserved","StagingIn","Ready","StagingOut","StageOutFailed","Released"}]
    bbAlloc,           \* [Jobs -> 0..PoolCap]
    bbUsed,            \* Total pool units currently reserved
    jobPhase,          \* [Jobs -> {"Pending","Running","Finished"}]
    nodeState,         \* "Ready" | "Suspending" | "Suspended" | "Booting" | "Down"
    runningJob,        \* Jobs \cup {"none"}
    licState,          \* "Fresh" | "StaleGrace" | "Expired"
    licUsed,           \* Tokens held by the currently running job
    unforcedLoss,      \* TRUE if StageOutFailed was torn down without force=TRUE
    badLicenseGrant,   \* TRUE if a new grant succeeded while Expired (or over grace floor)
    sawStageOutFailed, \* Reachability witness: StageOutFailed fenced
    sawForcedTeardown, \* Reachability witness: operator force=TRUE released failed claim
    sawSuspended,      \* Node reached Suspended at least once
    sawSleepWake       \* Reachability witness: Suspended -> Booting -> Ready completed

vars == <<
    bbPhase, bbAlloc, bbUsed, jobPhase, nodeState, runningJob,
    licState, licUsed, unforcedLoss, badLicenseGrant,
    sawStageOutFailed, sawForcedTeardown, sawSuspended, sawSleepWake
>>

Init ==
    /\ bbPhase = [j \in Jobs |-> "None"]
    /\ bbAlloc = [j \in Jobs |-> 0]
    /\ bbUsed = 0
    /\ jobPhase = [j \in Jobs |-> "Pending"]
    /\ nodeState = "Ready"
    /\ runningJob = "none"
    /\ licState = "Fresh"
    /\ licUsed = 0
    /\ unforcedLoss = FALSE
    /\ badLicenseGrant = FALSE
    /\ sawStageOutFailed = FALSE
    /\ sawForcedTeardown = FALSE
    /\ sawSuspended = FALSE
    /\ sawSleepWake = FALSE

\* Burst buffer lifecycle.
Reserve(j, need) ==
    /\ bbPhase[j] = "None"
    /\ need \in {1, 2}
    /\ (bbUsed + need <= PoolCap \/ "OverallocateBurstPool" \in Mutations)
    /\ bbPhase' = [bbPhase EXCEPT ![j] = "Reserved"]
    /\ bbAlloc' = [bbAlloc EXCEPT ![j] = need]
    /\ bbUsed' = bbUsed + need
    /\ UNCHANGED <<
        jobPhase, nodeState, runningJob, licState, licUsed,
        unforcedLoss, badLicenseGrant,
        sawStageOutFailed, sawForcedTeardown, sawSuspended, sawSleepWake
       >>

BeginStageIn(j) ==
    /\ bbPhase[j] = "Reserved"
    /\ bbPhase' = [bbPhase EXCEPT ![j] = "StagingIn"]
    /\ UNCHANGED <<
        bbAlloc, bbUsed, jobPhase, nodeState, runningJob, licState, licUsed,
        unforcedLoss, badLicenseGrant,
        sawStageOutFailed, sawForcedTeardown, sawSuspended, sawSleepWake
       >>

FinishStageIn(j) ==
    /\ bbPhase[j] = "StagingIn"
    /\ bbPhase' = [bbPhase EXCEPT ![j] = "Ready"]
    /\ UNCHANGED <<
        bbAlloc, bbUsed, jobPhase, nodeState, runningJob, licState, licUsed,
        unforcedLoss, badLicenseGrant,
        sawStageOutFailed, sawForcedTeardown, sawSuspended, sawSleepWake
       >>

BeginStageOut(j) ==
    /\ bbPhase[j] = "Ready"
    /\ jobPhase[j] = "Finished"
    /\ bbPhase' = [bbPhase EXCEPT ![j] = "StagingOut"]
    /\ UNCHANGED <<
        bbAlloc, bbUsed, jobPhase, nodeState, runningJob, licState, licUsed,
        unforcedLoss, badLicenseGrant,
        sawStageOutFailed, sawForcedTeardown, sawSuspended, sawSleepWake
       >>

FinishStageOutOk(j) ==
    /\ bbPhase[j] = "StagingOut"
    /\ bbPhase' = [bbPhase EXCEPT ![j] = "Released"]
    /\ bbUsed' = bbUsed - bbAlloc[j]
    /\ bbAlloc' = [bbAlloc EXCEPT ![j] = 0]
    /\ UNCHANGED <<
        jobPhase, nodeState, runningJob, licState, licUsed,
        unforcedLoss, badLicenseGrant,
        sawStageOutFailed, sawForcedTeardown, sawSuspended, sawSleepWake
       >>

FinishStageOutFail(j) ==
    /\ bbPhase[j] = "StagingOut"
    /\ bbPhase' = [bbPhase EXCEPT ![j] = "StageOutFailed"]
    /\ sawStageOutFailed' = TRUE
    /\ UNCHANGED <<
        bbAlloc, bbUsed, jobPhase, nodeState, runningJob, licState, licUsed,
        unforcedLoss, badLicenseGrant,
        sawForcedTeardown, sawSuspended, sawSleepWake
       >>

TeardownFailed(j, force) ==
    /\ bbPhase[j] = "StageOutFailed"
    /\ (force \/ "AutoTeardownFailedStageOut" \in Mutations)
    /\ bbPhase' = [bbPhase EXCEPT ![j] = "Released"]
    /\ bbUsed' = bbUsed - bbAlloc[j]
    /\ bbAlloc' = [bbAlloc EXCEPT ![j] = 0]
    /\ unforcedLoss' = (unforcedLoss \/ ~force)
    /\ sawForcedTeardown' = (sawForcedTeardown \/ force)
    /\ UNCHANGED <<
        jobPhase, nodeState, runningJob, licState, licUsed,
        badLicenseGrant,
        sawStageOutFailed, sawSuspended, sawSleepWake
       >>

\* Job execution guarded by Ready burst buffer, Ready node, and RemoteLicenseCache.
LaunchJob(j) ==
    /\ jobPhase[j] = "Pending"
    /\ bbPhase[j] = "Ready"
    /\ runningJob = "none"
    /\ (nodeState = "Ready" \/ (nodeState = "Suspended" /\ "LaunchOnSuspendedNode" \in Mutations))
    /\ LET need == LicNeed(j)
           allowed ==
               \/ (licState = "Fresh" /\ licUsed + need <= LicCap)
               \/ (licState = "StaleGrace" /\ licUsed + need <= LicFloor)
               \/ (licState = "Expired" /\ "IgnoreExpiredLicense" \in Mutations)
       IN  /\ allowed
           /\ jobPhase' = [jobPhase EXCEPT ![j] = "Running"]
           /\ runningJob' = j
           /\ licUsed' = licUsed + need
           /\ badLicenseGrant' = (
                badLicenseGrant
                \/ licState = "Expired"
                \/ (licState = "StaleGrace" /\ licUsed + need > LicFloor)
              )
    /\ UNCHANGED <<
        bbPhase, bbAlloc, bbUsed, nodeState, licState,
        unforcedLoss,
        sawStageOutFailed, sawForcedTeardown, sawSuspended, sawSleepWake
       >>

FinishJob(j) ==
    /\ jobPhase[j] = "Running"
    /\ runningJob = j
    /\ jobPhase' = [jobPhase EXCEPT ![j] = "Finished"]
    /\ runningJob' = "none"
    /\ licUsed' = licUsed - LicNeed(j)
    /\ UNCHANGED <<
        bbPhase, bbAlloc, bbUsed, nodeState, licState,
        unforcedLoss, badLicenseGrant,
        sawStageOutFailed, sawForcedTeardown, sawSuspended, sawSleepWake
       >>

\* PowerSaveTracker transitions.
BeginSuspend ==
    /\ nodeState = "Ready"
    /\ runningJob = "none"
    /\ nodeState' = "Suspending"
    /\ UNCHANGED <<
        bbPhase, bbAlloc, bbUsed, jobPhase, runningJob, licState, licUsed,
        unforcedLoss, badLicenseGrant,
        sawStageOutFailed, sawForcedTeardown, sawSuspended, sawSleepWake
       >>

FinishSuspendOk ==
    /\ nodeState = "Suspending"
    /\ nodeState' = "Suspended"
    /\ sawSuspended' = TRUE
    /\ UNCHANGED <<
        bbPhase, bbAlloc, bbUsed, jobPhase, runningJob, licState, licUsed,
        unforcedLoss, badLicenseGrant,
        sawStageOutFailed, sawForcedTeardown, sawSleepWake
       >>

FinishSuspendFail ==
    /\ nodeState = "Suspending"
    /\ nodeState' = "Ready"
    /\ UNCHANGED <<
        bbPhase, bbAlloc, bbUsed, jobPhase, runningJob, licState, licUsed,
        unforcedLoss, badLicenseGrant,
        sawStageOutFailed, sawForcedTeardown, sawSuspended, sawSleepWake
       >>

BeginBoot ==
    /\ nodeState = "Suspended"
    /\ nodeState' = "Booting"
    /\ UNCHANGED <<
        bbPhase, bbAlloc, bbUsed, jobPhase, runningJob, licState, licUsed,
        unforcedLoss, badLicenseGrant,
        sawStageOutFailed, sawForcedTeardown, sawSuspended, sawSleepWake
       >>

FinishBootOk ==
    /\ nodeState = "Booting"
    /\ nodeState' = "Ready"
    /\ sawSleepWake' = (sawSleepWake \/ sawSuspended)
    /\ UNCHANGED <<
        bbPhase, bbAlloc, bbUsed, jobPhase, runningJob, licState, licUsed,
        unforcedLoss, badLicenseGrant,
        sawStageOutFailed, sawForcedTeardown, sawSuspended
       >>

FinishBootDown ==
    /\ nodeState = "Booting"
    /\ nodeState' = "Down"
    /\ UNCHANGED <<
        bbPhase, bbAlloc, bbUsed, jobPhase, runningJob, licState, licUsed,
        unforcedLoss, badLicenseGrant,
        sawStageOutFailed, sawForcedTeardown, sawSuspended, sawSleepWake
       >>

RecoverNode ==
    /\ nodeState = "Down"
    /\ nodeState' = "Ready"
    /\ UNCHANGED <<
        bbPhase, bbAlloc, bbUsed, jobPhase, runningJob, licState, licUsed,
        unforcedLoss, badLicenseGrant,
        sawStageOutFailed, sawForcedTeardown, sawSuspended, sawSleepWake
       >>

\* RemoteLicenseCache transitions.
LicenseAge ==
    /\ \/ (licState = "Fresh" /\ licState' = "StaleGrace")
       \/ (licState = "StaleGrace" /\ licState' = "Expired")
    /\ UNCHANGED <<
        bbPhase, bbAlloc, bbUsed, jobPhase, nodeState, runningJob, licUsed,
        unforcedLoss, badLicenseGrant,
        sawStageOutFailed, sawForcedTeardown, sawSuspended, sawSleepWake
       >>

LicenseRefresh ==
    /\ licState \in {"StaleGrace", "Expired"}
    /\ licState' = "Fresh"
    /\ UNCHANGED <<
        bbPhase, bbAlloc, bbUsed, jobPhase, nodeState, runningJob, licUsed,
        unforcedLoss, badLicenseGrant,
        sawStageOutFailed, sawForcedTeardown, sawSuspended, sawSleepWake
       >>

Done ==
    /\ \A j \in Jobs : bbPhase[j] = "Released" /\ jobPhase[j] = "Finished"
    /\ runningJob = "none"

Next ==
    \/ \E j \in Jobs, need \in {1, 2} : Reserve(j, need)
    \/ \E j \in Jobs :
           BeginStageIn(j) \/ FinishStageIn(j)
           \/ LaunchJob(j) \/ FinishJob(j)
           \/ BeginStageOut(j) \/ FinishStageOutOk(j) \/ FinishStageOutFail(j)
           \/ TeardownFailed(j, FALSE) \/ TeardownFailed(j, TRUE)
    \/ BeginSuspend \/ FinishSuspendOk \/ FinishSuspendFail
    \/ BeginBoot \/ FinishBootOk \/ FinishBootDown \/ RecoverNode
    \/ LicenseAge \/ LicenseRefresh
    \/ (Done /\ UNCHANGED vars)

Spec == Init /\ [][Next]_vars

NoUnforcedStageOutDataLoss ==
    ~unforcedLoss

BurstPoolConserved ==
    /\ bbUsed = bbAlloc["j1"] + bbAlloc["j2"]
    /\ bbUsed <= PoolCap

OnlyReadyNodeRunsJob ==
    runningJob # "none" => nodeState = "Ready"

LicenseFloorRespected ==
    /\ ~badLicenseGrant
    /\ licUsed <= LicCap

ReachWitnessNotFound ==
    ~(sawStageOutFailed
      /\ sawForcedTeardown
      /\ sawSleepWake
      /\ (\E j \in Jobs : jobPhase[j] = "Finished" /\ bbPhase[j] = "Released"))
=========================================================================
