---------------------- MODULE StepX11AndSpankLive ----------------------
(*
Models live srun step execution combining:
- Out-of-process SPANK hook gate before step launch.
- Two multiplexed X11 channels (1, 2) with strict per-channel payload
  isolation and proxy-cookie-only node material (real cookie never on node).
- Step-exit teardown closing all multiplexed channels and removing the
  per-job X11 relay socket before reporting Exited.
*)
EXTENDS Naturals, FiniteSets

CONSTANTS Mutations

Chans == {1, 2}

VARIABLES
    spankState,           \* "Idle" | "HooksRunning" | "HooksOk" | "HooksFailed"
    stepPhase,            \* "Init" | "Running" | "Exiting" | "Exited"
    bypassedSpank,        \* TRUE if step launched without HooksOk
    sockState,            \* "Absent" | "Open" | "Closed"
    nodeCookie,           \* "none" | "proxy" | "real"
    chanOpen,             \* [Chans -> BOOLEAN]
    chanRecv,             \* [Chans -> SUBSET Chans] payload source ids delivered to each channel
    crossChanLeak,        \* TRUE if channel src payload was ever delivered to dst # src
    orphanSockViolation   \* TRUE if step reached Exited with relay socket still Open

vars == <<
    spankState, stepPhase, bypassedSpank, sockState, nodeCookie,
    chanOpen, chanRecv, crossChanLeak, orphanSockViolation
>>

Init ==
    /\ spankState = "Idle"
    /\ stepPhase = "Init"
    /\ bypassedSpank = FALSE
    /\ sockState = "Absent"
    /\ nodeCookie = "none"
    /\ chanOpen = [c \in Chans |-> FALSE]
    /\ chanRecv = [c \in Chans |-> {}]
    /\ crossChanLeak = FALSE
    /\ orphanSockViolation = FALSE

TypeOK ==
    /\ spankState \in {"Idle", "HooksRunning", "HooksOk", "HooksFailed"}
    /\ stepPhase \in {"Init", "Running", "Exiting", "Exited"}
    /\ bypassedSpank \in BOOLEAN
    /\ sockState \in {"Absent", "Open", "Closed"}
    /\ nodeCookie \in {"none", "proxy", "real"}
    /\ chanOpen \in [Chans -> BOOLEAN]
    /\ chanRecv \in [Chans -> SUBSET Chans]
    /\ crossChanLeak \in BOOLEAN
    /\ orphanSockViolation \in BOOLEAN

StartSpank ==
    /\ spankState = "Idle"
    /\ stepPhase = "Init"
    /\ spankState' = "HooksRunning"
    /\ UNCHANGED <<
        stepPhase, bypassedSpank, sockState, nodeCookie,
        chanOpen, chanRecv, crossChanLeak, orphanSockViolation
       >>

FinishSpankOk ==
    /\ spankState = "HooksRunning"
    /\ spankState' = "HooksOk"
    /\ UNCHANGED <<
        stepPhase, bypassedSpank, sockState, nodeCookie,
        chanOpen, chanRecv, crossChanLeak, orphanSockViolation
       >>

FinishSpankFail ==
    /\ spankState = "HooksRunning"
    /\ spankState' = "HooksFailed"
    /\ UNCHANGED <<
        stepPhase, bypassedSpank, sockState, nodeCookie,
        chanOpen, chanRecv, crossChanLeak, orphanSockViolation
       >>

\* Launch step and open per-job proxy X11 socket; mutant BypassSpank skips HooksOk gate.
LaunchStep ==
    /\ stepPhase = "Init"
    /\ (spankState = "HooksOk"
        \/ ("BypassSpank" \in Mutations /\ spankState \in {"HooksRunning", "HooksFailed"}))
    /\ stepPhase' = "Running"
    /\ sockState' = "Open"
    /\ nodeCookie' = "proxy"
    /\ bypassedSpank' = (bypassedSpank \/ spankState # "HooksOk")
    /\ UNCHANGED <<
        spankState, chanOpen, chanRecv, crossChanLeak, orphanSockViolation
       >>

OpenX11Chan(c) ==
    /\ stepPhase = "Running"
    /\ sockState = "Open"
    /\ ~chanOpen[c]
    /\ chanRecv[c] = {}
    /\ chanOpen' = [chanOpen EXCEPT ![c] = TRUE]
    /\ UNCHANGED <<
        spankState, stepPhase, bypassedSpank, sockState, nodeCookie,
        chanRecv, crossChanLeak, orphanSockViolation
       >>

\* Route a frame from src to dst; mutant CrossChan delivers src payload to dst # src.
RouteX11Data(src, dst) ==
    /\ stepPhase = "Running"
    /\ sockState = "Open"
    /\ chanOpen[src]
    /\ chanOpen[dst]
    /\ src \notin chanRecv[dst]
    /\ (src = dst \/ "CrossChan" \in Mutations)
    /\ chanRecv' = [chanRecv EXCEPT ![dst] = chanRecv[dst] \cup {src}]
    /\ crossChanLeak' = (crossChanLeak \/ src # dst)
    /\ UNCHANGED <<
        spankState, stepPhase, bypassedSpank, sockState, nodeCookie,
        chanOpen, orphanSockViolation
       >>

BeginExit ==
    /\ stepPhase = "Running"
    /\ stepPhase' = "Exiting"
    /\ UNCHANGED <<
        spankState, bypassedSpank, sockState, nodeCookie,
        chanOpen, chanRecv, crossChanLeak, orphanSockViolation
       >>

CloseAllX11AndSocket ==
    /\ stepPhase = "Exiting"
    /\ sockState = "Open"
    /\ sockState' = "Closed"
    /\ nodeCookie' = "none"
    /\ chanOpen' = [c \in Chans |-> FALSE]
    /\ UNCHANGED <<
        spankState, stepPhase, bypassedSpank,
        chanRecv, crossChanLeak, orphanSockViolation
       >>

\* Complete step exit; mutant OrphanSock exits while leaving relay socket Open.
FinishExit ==
    /\ stepPhase = "Exiting"
    /\ (sockState = "Closed"
        \/ ("OrphanSock" \in Mutations /\ sockState = "Open"))
    /\ stepPhase' = "Exited"
    /\ chanOpen' = [c \in Chans |-> FALSE]
    /\ orphanSockViolation' = (orphanSockViolation \/ sockState = "Open")
    /\ UNCHANGED <<
        spankState, bypassedSpank, sockState, nodeCookie,
        chanRecv, crossChanLeak
       >>

Done ==
    \/ (spankState = "HooksFailed" /\ stepPhase = "Init")
    \/ (stepPhase = "Exited")

Next ==
    \/ StartSpank
    \/ FinishSpankOk
    \/ FinishSpankFail
    \/ LaunchStep
    \/ \E c \in Chans : OpenX11Chan(c)
    \/ \E src, dst \in Chans : RouteX11Data(src, dst)
    \/ BeginExit
    \/ CloseAllX11AndSocket
    \/ FinishExit
    \/ (Done /\ UNCHANGED vars)

Spec == Init /\ [][Next]_vars

NoLaunchWithoutSpank ==
    /\ ~bypassedSpank
    /\ (stepPhase \in {"Running", "Exiting", "Exited"} => spankState = "HooksOk")

X11ChannelIsolation ==
    /\ ~crossChanLeak
    /\ \A c \in Chans : chanRecv[c] \subseteq {c}

StepExitClosesX11Socket ==
    /\ ~orphanSockViolation
    /\ (stepPhase = "Exited" => (sockState # "Open" /\ \A c \in Chans : ~chanOpen[c]))

RealCookieNeverOnNode ==
    nodeCookie # "real"

ReachWitnessNotFound ==
    ~(spankState = "HooksOk"
      /\ stepPhase = "Exited"
      /\ sockState = "Closed"
      /\ chanRecv[1] = {1}
      /\ chanRecv[2] = {2}
      /\ ~bypassedSpank
      /\ ~crossChanLeak
      /\ ~orphanSockViolation)
=========================================================================
