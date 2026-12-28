----------------------------- MODULE Trigger -----------------------------
(*
One durable event trigger covering registration authorization, strict
edge-triggered arming, --time rescheduling, clear fencing, write-ahead
durability before hook spawn, non-root owner execution, and crash replay.
*)
EXTENDS Naturals, FiniteSets

CONSTANT Mutations

VARIABLES
    reg,         \* "none" | "active" | "cleared" | "removed"
    nodeDown,    \* FALSE (Up) -> TRUE (Down)
    eventCount,  \* 0..1 distinct edge events observed
    clock,       \* 0..2 logical time
    due,         \* 0 (unarmed) | 1 (initial) | 2 (rescheduled)
    rescheduled, \* TRUE once suspend/resume or limit change moved due 1 -> 2
    fireState,   \* "idle" | "written" | "durable" | "spawned"
    spawns,      \* 0..2 trigger hook spawns executed
    crashed,     \* at most one controller restart
    replayed,    \* TRUE if mutant re-emits Effect::Trigger on replay
    authBad,     \* TRUE if mutant allows unauthorized registration
    early,       \* TRUE if mutant spawns before TriggerEvent::Fired is durable
    ghost,       \* TRUE if mutant fires cleared, stale-due, or nonexistent trigger
    execRoot,    \* TRUE if mutant executes non-root owner's trigger as uid 0
    levelFired   \* TRUE once mutant fires on duplicate Down->Down level event

vars == <<reg, nodeDown, eventCount, clock, due, rescheduled, fireState,
          spawns, crashed, replayed, authBad, early, ghost, execRoot, levelFired>>

Init ==
    /\ reg = "none"
    /\ nodeDown = FALSE
    /\ eventCount = 0
    /\ clock = 0
    /\ due = 0
    /\ rescheduled = FALSE
    /\ fireState = "idle"
    /\ spawns = 0
    /\ crashed = FALSE
    /\ replayed = FALSE
    /\ authBad = FALSE
    /\ early = FALSE
    /\ ghost = FALSE
    /\ execRoot = FALSE
    /\ levelFired = FALSE

Register ==
    /\ reg = "none"
    /\ reg' = "active"
    /\ UNCHANGED <<nodeDown, eventCount, clock, due, rescheduled, fireState,
                   spawns, crashed, replayed, authBad, early, ghost, execRoot, levelFired>>

BadRegister ==
    /\ "BypassAuth" \in Mutations
    /\ reg = "none"
    /\ reg' = "active"
    /\ authBad' = TRUE
    /\ UNCHANGED <<nodeDown, eventCount, clock, due, rescheduled, fireState,
                   spawns, crashed, replayed, early, ghost, execRoot, levelFired>>

ArmEvent ==
    /\ reg = "active"
    /\ ~nodeDown
    /\ eventCount = 0
    /\ fireState = "idle"
    /\ due = 0
    /\ nodeDown' = TRUE
    /\ eventCount' = 1
    /\ due' = 1
    /\ UNCHANGED <<reg, clock, rescheduled, fireState,
                   spawns, crashed, replayed, authBad, early, ghost, execRoot, levelFired>>

Reschedule ==
    /\ reg = "active"
    /\ eventCount = 1
    /\ ~rescheduled
    /\ due = 1
    /\ clock = 0
    /\ fireState = "idle"
    /\ rescheduled' = TRUE
    /\ due' = IF "StaleDue" \in Mutations THEN 1 ELSE 2
    /\ UNCHANGED <<reg, nodeDown, eventCount, clock, fireState,
                   spawns, crashed, replayed, authBad, early, ghost, execRoot, levelFired>>

Tick ==
    /\ reg = "active"
    /\ due > clock
    /\ clock < 2
    /\ clock' = clock + 1
    /\ UNCHANGED <<reg, nodeDown, eventCount, due, rescheduled, fireState,
                   spawns, crashed, replayed, authBad, early, ghost, execRoot, levelFired>>

Clear ==
    /\ reg = "active"
    /\ fireState \in {"idle", "written"}
    /\ reg' = "cleared"
    /\ IF "BypassClear" \in Mutations
       THEN UNCHANGED <<due, fireState>>
       ELSE /\ due' = 0
            /\ fireState' = "idle"
    /\ UNCHANGED <<nodeDown, eventCount, clock, rescheduled,
                   spawns, crashed, replayed, authBad, early, ghost, execRoot, levelFired>>

WriteFire ==
    /\ fireState = "idle"
    /\ due > 0
    /\ clock >= due
    /\ (reg = "active" \/ (reg = "cleared" /\ "BypassClear" \in Mutations))
    /\ fireState' = "written"
    /\ UNCHANGED <<reg, nodeDown, eventCount, clock, due, rescheduled,
                   spawns, crashed, replayed, authBad, early, ghost, execRoot, levelFired>>

CommitFire ==
    /\ fireState = "written"
    /\ (reg = "active" \/ (reg = "cleared" /\ "BypassClear" \in Mutations))
    /\ fireState' = "durable"
    /\ reg' = IF reg = "active" THEN "removed" ELSE reg
    /\ UNCHANGED <<nodeDown, eventCount, clock, due, rescheduled,
                   spawns, crashed, replayed, authBad, early, ghost, execRoot, levelFired>>

Spawn ==
    /\ (fireState = "durable" \/ (fireState = "written" /\ "Early" \in Mutations))
    /\ spawns < 2
    /\ fireState' = "spawned"
    /\ spawns' = spawns + 1
    /\ early' = (early \/ fireState # "durable")
    /\ ghost' = (ghost \/ reg = "cleared" \/ eventCount = 0 \/ (rescheduled /\ due = 1))
    /\ execRoot' = (execRoot \/ ("RunAsRoot" \in Mutations))
    /\ UNCHANGED <<reg, nodeDown, eventCount, clock, due, rescheduled,
                   crashed, replayed, authBad, levelFired>>

GhostSpawn ==
    /\ "GhostFire" \in Mutations
    /\ reg = "none"
    /\ eventCount = 0
    /\ spawns = 0
    /\ fireState' = "spawned"
    /\ spawns' = 1
    /\ ghost' = TRUE
    /\ UNCHANGED <<reg, nodeDown, eventCount, clock, due, rescheduled,
                   crashed, replayed, authBad, early, execRoot, levelFired>>

LevelEvent ==
    /\ "Level" \in Mutations
    /\ nodeDown
    /\ eventCount = 1
    /\ ~levelFired
    /\ fireState = "spawned"
    /\ spawns = 1
    /\ levelFired' = TRUE
    /\ reg' = "active"
    /\ fireState' = "idle"
    /\ due' = clock
    /\ UNCHANGED <<nodeDown, eventCount, clock, rescheduled,
                   spawns, crashed, replayed, authBad, early, ghost, execRoot>>

Crash ==
    /\ ~crashed
    /\ fireState \in {"written", "durable", "spawned"}
    /\ crashed' = TRUE
    /\ IF fireState = "written"
       THEN /\ fireState' = "idle"
            /\ UNCHANGED replayed
       ELSE IF fireState = "spawned" /\ "Replay" \in Mutations
            THEN /\ fireState' = "durable"
                 /\ replayed' = TRUE
            ELSE UNCHANGED <<fireState, replayed>>
    /\ UNCHANGED <<reg, nodeDown, eventCount, clock, due, rescheduled,
                   spawns, authBad, early, ghost, execRoot, levelFired>>

Done ==
    \/ reg = "cleared"
    \/ (reg = "removed" /\ fireState = "spawned")

Next ==
    \/ Register
    \/ BadRegister
    \/ ArmEvent
    \/ Reschedule
    \/ Tick
    \/ Clear
    \/ WriteFire
    \/ CommitFire
    \/ Spawn
    \/ GhostSpawn
    \/ LevelEvent
    \/ Crash
    \/ (Done /\ UNCHANGED vars)

Spec == Init /\ [][Next]_vars /\ WF_vars(Next)

DurableBeforeSpawn == ~early
AtMostOncePerEvent == spawns <= eventCount
AuthSound == ~authBad
NonRootExec == ~execRoot
NoGhostFire == ~ghost
Progress == <>Done
NoCrashNoDouble == ~(~crashed /\ fireState = "spawned" /\ spawns = 1)
==========================================================================
