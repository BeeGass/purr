------------------------------ MODULE Scron ------------------------------
(*
Controller-durable UTC cron engine (`scrontab`): single global timer,
non-retroactive installation watermark, atomic submission + watermark commit,
O(1) forward-jump clamping (no catch-up storm), rollback monotonicity,
generation fencing on edit/remove, and admission-failure watermark advance.
*)
EXTENDS Naturals
CONSTANT Mutations

MaxT == 3
MaxGen == 2
MaxRollbacks == 1
MaxCrashes == 1

VARIABLES
    t,
    installed,
    gen,
    lastSlot,
    installSlot,
    highWater,
    armed,
    armedGen,
    armedSlot,
    splitPending,
    fires,
    fireCount,
    firedAfterRecover,
    rollbacks,
    crashes,
    spinPhase,
    badDup,
    badFence,
    badRetro,
    badRollback

vars == <<
    t,
    installed,
    gen,
    lastSlot,
    installSlot,
    highWater,
    armed,
    armedGen,
    armedSlot,
    splitPending,
    fires,
    fireCount,
    firedAfterRecover,
    rollbacks,
    crashes,
    spinPhase,
    badDup,
    badFence,
    badRetro,
    badRollback
>>

EntryDue == (installed /\ t > lastSlot)
Done == (t = MaxT /\ ~armed /\ ~splitPending /\ ~EntryDue)

Init ==
    /\ t = 1
    /\ installed = FALSE
    /\ gen = 0
    /\ lastSlot = 0
    /\ installSlot = 0
    /\ highWater = 0
    /\ armed = FALSE
    /\ armedGen = 0
    /\ armedSlot = 0
    /\ splitPending = FALSE
    /\ fires = {}
    /\ fireCount = 0
    /\ firedAfterRecover = FALSE
    /\ rollbacks = 0
    /\ crashes = 0
    /\ spinPhase = FALSE
    /\ badDup = FALSE
    /\ badFence = FALSE
    /\ badRetro = FALSE
    /\ badRollback = FALSE

InstallOrEdit ==
    /\ gen < MaxGen
    /\ ~splitPending
    /\ installed' = TRUE
    /\ gen' = gen + 1
    /\ lastSlot' = t
    /\ installSlot' = t
    /\ highWater' = t
    /\ fireCount' = 0
    /\ armed' = (IF "NoFence" \in Mutations THEN armed ELSE FALSE)
    /\ armedGen' = (IF "NoFence" \in Mutations THEN armedGen ELSE 0)
    /\ armedSlot' = (IF "NoFence" \in Mutations THEN armedSlot ELSE 0)
    /\ UNCHANGED <<
        t,
        splitPending,
        fires,
        firedAfterRecover,
        rollbacks,
        crashes,
        spinPhase,
        badDup,
        badFence,
        badRetro,
        badRollback
        >>

Remove ==
    /\ installed
    /\ gen < MaxGen
    /\ ~splitPending
    /\ installed' = FALSE
    /\ gen' = gen + 1
    /\ lastSlot' = 0
    /\ installSlot' = 0
    /\ highWater' = 0
    /\ fireCount' = 0
    /\ armed' = (IF "NoFence" \in Mutations THEN armed ELSE FALSE)
    /\ armedGen' = (IF "NoFence" \in Mutations THEN armedGen ELSE 0)
    /\ armedSlot' = (IF "NoFence" \in Mutations THEN armedSlot ELSE 0)
    /\ UNCHANGED <<
        t,
        splitPending,
        fires,
        firedAfterRecover,
        rollbacks,
        crashes,
        spinPhase,
        badDup,
        badFence,
        badRetro,
        badRollback
        >>

Tick ==
    /\ ~armed
    /\ ~splitPending
    /\ t < MaxT
    /\ t' = t + 1
    /\ fireCount' = 0
    /\ UNCHANGED <<
        installed,
        gen,
        lastSlot,
        installSlot,
        highWater,
        armed,
        armedGen,
        armedSlot,
        splitPending,
        fires,
        firedAfterRecover,
        rollbacks,
        crashes,
        spinPhase,
        badDup,
        badFence,
        badRetro,
        badRollback
        >>

Jump ==
    /\ ~armed
    /\ ~splitPending
    /\ t + 2 <= MaxT
    /\ t' = t + 2
    /\ fireCount' = 0
    /\ UNCHANGED <<
        installed,
        gen,
        lastSlot,
        installSlot,
        highWater,
        armed,
        armedGen,
        armedSlot,
        splitPending,
        fires,
        firedAfterRecover,
        rollbacks,
        crashes,
        spinPhase,
        badDup,
        badFence,
        badRetro,
        badRollback
        >>

Rollback ==
    /\ ~armed
    /\ ~splitPending
    /\ t >= 2
    /\ rollbacks < MaxRollbacks
    /\ t' = t - 1
    /\ rollbacks' = rollbacks + 1
    /\ fireCount' = 0
    /\ lastSlot' = (IF "Rollback" \in Mutations /\ t - 1 <= lastSlot
                    THEN t - 2
                    ELSE lastSlot)
    /\ UNCHANGED <<
        installed,
        gen,
        installSlot,
        highWater,
        armed,
        armedGen,
        armedSlot,
        splitPending,
        fires,
        firedAfterRecover,
        crashes,
        spinPhase,
        badDup,
        badFence,
        badRetro,
        badRollback
        >>

Recover ==
    /\ crashes < MaxCrashes
    /\ (~armed \/ splitPending)
    /\ crashes' = crashes + 1
    /\ armed' = FALSE
    /\ armedGen' = 0
    /\ armedSlot' = 0
    /\ splitPending' = FALSE
    /\ fireCount' = 0
    /\ lastSlot' = (IF "ForgetLast" \in Mutations THEN 0 ELSE lastSlot)
    /\ UNCHANGED <<
        t,
        installed,
        gen,
        installSlot,
        highWater,
        fires,
        firedAfterRecover,
        rollbacks,
        spinPhase,
        badDup,
        badFence,
        badRetro,
        badRollback
        >>

Arm ==
    /\ EntryDue
    /\ ~armed
    /\ ~splitPending
    /\ armed' = TRUE
    /\ armedGen' = gen
    /\ armedSlot' = (IF "CatchupAll" \in Mutations THEN lastSlot + 1 ELSE t)
    /\ UNCHANGED <<
        t,
        installed,
        gen,
        lastSlot,
        installSlot,
        highWater,
        splitPending,
        fires,
        fireCount,
        firedAfterRecover,
        rollbacks,
        crashes,
        spinPhase,
        badDup,
        badFence,
        badRetro,
        badRollback
        >>

CommitFireOk ==
    /\ armed
    /\ ~splitPending
    /\ badFence' = (badFence \/ ~installed \/ armedGen # gen)
    /\ badDup' = (badDup \/ (<<armedGen, armedSlot>> \in fires))
    /\ badRetro' = (badRetro \/ (installed /\ armedGen = gen /\ armedSlot <= installSlot))
    /\ badRollback' = (badRollback \/ (installed /\ armedGen = gen /\ armedSlot <= highWater))
    /\ fires' = fires \cup {<<armedGen, armedSlot>>}
    /\ lastSlot' = (IF installed /\ armedGen = gen THEN armedSlot ELSE lastSlot)
    /\ highWater' = (IF installed /\ armedGen = gen /\ armedSlot > highWater
                     THEN armedSlot
                     ELSE highWater)
    /\ fireCount' = fireCount + 1
    /\ firedAfterRecover' = (firedAfterRecover \/ crashes > 0)
    /\ armed' = FALSE
    /\ armedGen' = 0
    /\ armedSlot' = 0
    /\ UNCHANGED <<t, installed, gen, installSlot, splitPending, rollbacks, crashes, spinPhase>>

CommitFireFail ==
    /\ armed
    /\ ~splitPending
    /\ badFence' = (badFence \/ ~installed \/ armedGen # gen)
    /\ lastSlot' = (IF "Spin" \in Mutations
                    THEN lastSlot
                    ELSE (IF installed /\ armedGen = gen THEN armedSlot ELSE lastSlot))
    /\ highWater' = (IF "Spin" \notin Mutations /\ installed /\ armedGen = gen /\ armedSlot > highWater
                     THEN armedSlot
                     ELSE highWater)
    /\ spinPhase' = (IF "Spin" \in Mutations THEN ~spinPhase ELSE spinPhase)
    /\ armed' = FALSE
    /\ armedGen' = 0
    /\ armedSlot' = 0
    /\ UNCHANGED <<
        t,
        installed,
        gen,
        installSlot,
        splitPending,
        fires,
        fireCount,
        firedAfterRecover,
        rollbacks,
        crashes,
        badDup,
        badRetro,
        badRollback
        >>

CommitSplit ==
    /\ "SplitCommit" \in Mutations
    /\ armed
    /\ ~splitPending
    /\ crashes < MaxCrashes
    /\ badFence' = (badFence \/ ~installed \/ armedGen # gen)
    /\ badDup' = (badDup \/ (<<armedGen, armedSlot>> \in fires))
    /\ fires' = fires \cup {<<armedGen, armedSlot>>}
    /\ fireCount' = fireCount + 1
    /\ splitPending' = TRUE
    /\ armed' = FALSE
    /\ armedGen' = 0
    /\ armedSlot' = 0
    /\ UNCHANGED <<
        t,
        installed,
        gen,
        lastSlot,
        installSlot,
        highWater,
        firedAfterRecover,
        rollbacks,
        crashes,
        spinPhase,
        badRetro,
        badRollback
        >>

Stutter == Done /\ UNCHANGED vars

Next ==
    \/ InstallOrEdit
    \/ Remove
    \/ Tick
    \/ Jump
    \/ Rollback
    \/ Recover
    \/ Arm
    \/ CommitFireOk
    \/ CommitFireFail
    \/ CommitSplit
    \/ Stutter

Spec == Init /\ [][Next]_vars /\ WF_vars(Next)

AtMostOncePerSlot == (~badDup /\ ~badFence)
NoRetroactiveFire == ~badRetro
NoCatchupStorm == fireCount <= 1
NoRollbackRefire == ~badRollback
Progress == <>Done
NoRecoverFire == ~(crashes > 0 /\ firedAfterRecover)
=======================================================================
