-------------------------- MODULE TlsSpankX11 --------------------------
(*
Models three concurrent security and isolation boundaries:
- TLS 1.3 handshake enforcing version/keyshare negotiation, ServerFlight
  transcript, and client Finished MAC verification before AEAD app data.
- Five-hook out-of-process SPANK plugin execution (Init, UserInit,
  TaskInitPriv, TaskInit, TaskExit) with timeout SIGKILL and crash abort
  that never blocks the daemon or launches a failed required job.
- Per-job 0700 X11 proxy-cookie relay enforcing SO_PEERCRED owner UID and
  proxy cookie match, keeping the real host cookie off node disk, and
  cleaning up the relay socket before job completion.
*)
EXTENDS Naturals

CONSTANTS Mutations

Uids == {"owner", "other"}
Cookies == {"proxy", "real", "wrong"}

VARIABLES
    tlsState,            \* "Idle" | "ClientHello" | "ServerFlight" | "Established" | "Rejected"
    tlsVerOk,            \* Negotiated protocol version is TLS 1.3
    tlsKeyShareOk,       \* Client keyshare matches supported group
    tlsServerFlightSent, \* ServerFlight transcript emitted
    tlsFinVerified,      \* Client Finished MAC verified
    appDataSent,         \* AEAD application data transmitted
    unverifiedAppData,   \* TRUE if app data was ever sent without verified Finished
    spankStage,          \* "Idle"|"Init"|"UserInit"|"TaskInitPriv"|"TaskInit"|"TaskRunning"|"TaskExit"|"Aborted"|"Done"
    spankFault,          \* "None" | "TimedOut" | "Crashed"
    daemonBlocked,       \* TRUE if a hung/crashed plugin ever blocked the daemon
    userTaskLaunched,    \* TRUE once user task execution started
    userTaskRunning,     \* TRUE while user task is executing
    xSocketExists,       \* TRUE while per-job 0700 relay socket exists on disk
    xRelayOpen,          \* TRUE while proxy relay accepts client connections
    xDiskCookie,         \* "none" | "proxy" | "real"
    xRelayAccepted,      \* TRUE once an authorized owner+proxy connection was relayed
    xRelayBadPeer,       \* TRUE if relay ever accepted wrong UID or wrong cookie
    xRelayCleaned        \* TRUE once teardown removed the per-job relay socket

vars == <<
    tlsState, tlsVerOk, tlsKeyShareOk, tlsServerFlightSent, tlsFinVerified,
    appDataSent, unverifiedAppData,
    spankStage, spankFault, daemonBlocked, userTaskLaunched, userTaskRunning,
    xSocketExists, xRelayOpen, xDiskCookie, xRelayAccepted, xRelayBadPeer, xRelayCleaned
>>

Init ==
    /\ tlsState = "Idle"
    /\ tlsVerOk = FALSE
    /\ tlsKeyShareOk = FALSE
    /\ tlsServerFlightSent = FALSE
    /\ tlsFinVerified = FALSE
    /\ appDataSent = FALSE
    /\ unverifiedAppData = FALSE
    /\ spankStage = "Idle"
    /\ spankFault = "None"
    /\ daemonBlocked = FALSE
    /\ userTaskLaunched = FALSE
    /\ userTaskRunning = FALSE
    /\ xSocketExists = FALSE
    /\ xRelayOpen = FALSE
    /\ xDiskCookie = "none"
    /\ xRelayAccepted = FALSE
    /\ xRelayBadPeer = FALSE
    /\ xRelayCleaned = FALSE

TypeOK ==
    /\ tlsState \in {"Idle", "ClientHello", "ServerFlight", "Established", "Rejected"}
    /\ tlsVerOk \in BOOLEAN
    /\ tlsKeyShareOk \in BOOLEAN
    /\ tlsServerFlightSent \in BOOLEAN
    /\ tlsFinVerified \in BOOLEAN
    /\ appDataSent \in BOOLEAN
    /\ unverifiedAppData \in BOOLEAN
    /\ spankStage \in {"Idle", "Init", "UserInit", "TaskInitPriv", "TaskInit",
                       "TaskRunning", "TaskExit", "Aborted", "Done"}
    /\ spankFault \in {"None", "TimedOut", "Crashed"}
    /\ daemonBlocked \in BOOLEAN
    /\ userTaskLaunched \in BOOLEAN
    /\ userTaskRunning \in BOOLEAN
    /\ xSocketExists \in BOOLEAN
    /\ xRelayOpen \in BOOLEAN
    /\ xDiskCookie \in {"none", "proxy", "real"}
    /\ xRelayAccepted \in BOOLEAN
    /\ xRelayBadPeer \in BOOLEAN
    /\ xRelayCleaned \in BOOLEAN

\* TLS 1.3 handshake actions.
TlsClientHello(verOk, ksOk) ==
    /\ tlsState = "Idle"
    /\ verOk \in BOOLEAN
    /\ ksOk \in BOOLEAN
    /\ tlsState' = "ClientHello"
    /\ tlsVerOk' = verOk
    /\ tlsKeyShareOk' = ksOk
    /\ UNCHANGED <<
        tlsServerFlightSent, tlsFinVerified, appDataSent, unverifiedAppData,
        spankStage, spankFault, daemonBlocked, userTaskLaunched, userTaskRunning,
        xSocketExists, xRelayOpen, xDiskCookie, xRelayAccepted, xRelayBadPeer, xRelayCleaned
       >>

TlsServerFlight ==
    /\ tlsState = "ClientHello"
    /\ IF tlsVerOk /\ tlsKeyShareOk THEN
           /\ tlsState' = "ServerFlight"
           /\ tlsServerFlightSent' = TRUE
           /\ UNCHANGED <<tlsVerOk, tlsKeyShareOk>>
       ELSE
           /\ tlsState' = "Rejected"
           /\ tlsVerOk' = FALSE
           /\ tlsKeyShareOk' = FALSE
           /\ tlsServerFlightSent' = FALSE
    /\ UNCHANGED <<
        tlsFinVerified, appDataSent, unverifiedAppData,
        spankStage, spankFault, daemonBlocked, userTaskLaunched, userTaskRunning,
        xSocketExists, xRelayOpen, xDiskCookie, xRelayAccepted, xRelayBadPeer, xRelayCleaned
       >>

\* Client Finished MAC check; mutant UnverifiedFin enters Established without MAC check.
TlsVerifyClientFin(macOk) ==
    /\ tlsState = "ServerFlight"
    /\ macOk \in BOOLEAN
    /\ IF macOk THEN
           /\ tlsState' = "Established"
           /\ tlsFinVerified' = TRUE
           /\ UNCHANGED <<tlsVerOk, tlsKeyShareOk, tlsServerFlightSent>>
       ELSE IF "UnverifiedFin" \in Mutations THEN
           /\ tlsState' = "Established"
           /\ tlsFinVerified' = FALSE
           /\ UNCHANGED <<tlsVerOk, tlsKeyShareOk, tlsServerFlightSent>>
       ELSE
           /\ tlsState' = "Rejected"
           /\ tlsVerOk' = FALSE
           /\ tlsKeyShareOk' = FALSE
           /\ tlsServerFlightSent' = FALSE
           /\ tlsFinVerified' = FALSE
    /\ UNCHANGED <<
        appDataSent, unverifiedAppData,
        spankStage, spankFault, daemonBlocked, userTaskLaunched, userTaskRunning,
        xSocketExists, xRelayOpen, xDiskCookie, xRelayAccepted, xRelayBadPeer, xRelayCleaned
       >>

TlsSendAppData ==
    /\ tlsState = "Established"
    /\ ~appDataSent
    /\ appDataSent' = TRUE
    /\ unverifiedAppData' = (unverifiedAppData \/ ~tlsFinVerified)
    /\ UNCHANGED <<
        tlsState, tlsVerOk, tlsKeyShareOk, tlsServerFlightSent, tlsFinVerified,
        spankStage, spankFault, daemonBlocked, userTaskLaunched, userTaskRunning,
        xSocketExists, xRelayOpen, xDiskCookie, xRelayAccepted, xRelayBadPeer, xRelayCleaned
       >>

\* Out-of-process SPANK five-hook lifecycle.
SpankStart ==
    /\ spankStage = "Idle"
    /\ spankStage' = "Init"
    /\ UNCHANGED <<
        tlsState, tlsVerOk, tlsKeyShareOk, tlsServerFlightSent, tlsFinVerified,
        appDataSent, unverifiedAppData,
        spankFault, daemonBlocked, userTaskLaunched, userTaskRunning,
        xSocketExists, xRelayOpen, xDiskCookie, xRelayAccepted, xRelayBadPeer, xRelayCleaned
       >>

SpankStepOk ==
    /\ spankStage \in {"Init", "UserInit", "TaskInitPriv"}
    /\ spankStage' = (
        CASE spankStage = "Init" -> "UserInit"
          [] spankStage = "UserInit" -> "TaskInitPriv"
          [] spankStage = "TaskInitPriv" -> "TaskInit"
       )
    /\ UNCHANGED <<
        tlsState, tlsVerOk, tlsKeyShareOk, tlsServerFlightSent, tlsFinVerified,
        appDataSent, unverifiedAppData,
        spankFault, daemonBlocked, userTaskLaunched, userTaskRunning,
        xSocketExists, xRelayOpen, xDiskCookie, xRelayAccepted, xRelayBadPeer, xRelayCleaned
       >>

SpankLaunchTask ==
    /\ spankStage = "TaskInit"
    /\ spankStage' = "TaskRunning"
    /\ userTaskLaunched' = TRUE
    /\ userTaskRunning' = TRUE
    /\ UNCHANGED <<
        tlsState, tlsVerOk, tlsKeyShareOk, tlsServerFlightSent, tlsFinVerified,
        appDataSent, unverifiedAppData,
        spankFault, daemonBlocked,
        xSocketExists, xRelayOpen, xDiskCookie, xRelayAccepted, xRelayBadPeer, xRelayCleaned
       >>

UserTaskExit ==
    /\ spankStage = "TaskRunning"
    /\ spankStage' = "TaskExit"
    /\ userTaskRunning' = FALSE
    /\ UNCHANGED <<
        tlsState, tlsVerOk, tlsKeyShareOk, tlsServerFlightSent, tlsFinVerified,
        appDataSent, unverifiedAppData,
        spankFault, daemonBlocked, userTaskLaunched,
        xSocketExists, xRelayOpen, xDiskCookie, xRelayAccepted, xRelayBadPeer, xRelayCleaned
       >>

SpankExitOk ==
    /\ spankStage = "TaskExit"
    /\ ~xSocketExists
    /\ spankStage' = "Done"
    /\ UNCHANGED <<
        tlsState, tlsVerOk, tlsKeyShareOk, tlsServerFlightSent, tlsFinVerified,
        appDataSent, unverifiedAppData,
        spankFault, daemonBlocked, userTaskLaunched, userTaskRunning,
        xSocketExists, xRelayOpen, xDiskCookie, xRelayAccepted, xRelayBadPeer, xRelayCleaned
       >>

\* Required SPANK plugin hangs and receives timeout SIGKILL; daemon stays unblocked.
SpankTimeoutKill ==
    /\ spankStage \in {"Init", "UserInit", "TaskInitPriv", "TaskInit"}
    /\ spankStage' = "Aborted"
    /\ spankFault' = "TimedOut"
    /\ UNCHANGED <<
        tlsState, tlsVerOk, tlsKeyShareOk, tlsServerFlightSent, tlsFinVerified,
        appDataSent, unverifiedAppData,
        daemonBlocked, userTaskLaunched, userTaskRunning,
        xSocketExists, xRelayOpen, xDiskCookie, xRelayAccepted, xRelayBadPeer, xRelayCleaned
       >>

\* Required SPANK plugin crashes; daemon stays unblocked and aborts the job.
SpankCrash ==
    /\ spankStage \in {"Init", "UserInit", "TaskInitPriv", "TaskInit"}
    /\ spankStage' = "Aborted"
    /\ spankFault' = "Crashed"
    /\ UNCHANGED <<
        tlsState, tlsVerOk, tlsKeyShareOk, tlsServerFlightSent, tlsFinVerified,
        appDataSent, unverifiedAppData,
        daemonBlocked, userTaskLaunched, userTaskRunning,
        xSocketExists, xRelayOpen, xDiskCookie, xRelayAccepted, xRelayBadPeer, xRelayCleaned
       >>

\* Mutant HungSpank: launches user task despite required SPANK plugin timing out.
SpankMutantLaunchAfterTimeout ==
    /\ "HungSpank" \in Mutations
    /\ spankStage = "Aborted"
    /\ spankFault = "TimedOut"
    /\ ~userTaskLaunched
    /\ spankStage' = "TaskRunning"
    /\ userTaskLaunched' = TRUE
    /\ userTaskRunning' = TRUE
    /\ UNCHANGED <<
        tlsState, tlsVerOk, tlsKeyShareOk, tlsServerFlightSent, tlsFinVerified,
        appDataSent, unverifiedAppData,
        spankFault, daemonBlocked,
        xSocketExists, xRelayOpen, xDiskCookie, xRelayAccepted, xRelayBadPeer, xRelayCleaned
       >>

\* Per-job 0700 X11 proxy-cookie relay actions.
XRelaySetup ==
    /\ ~xSocketExists
    /\ ~xRelayCleaned
    /\ spankStage \in {"TaskInitPriv", "TaskInit", "TaskRunning"}
    /\ xSocketExists' = TRUE
    /\ xRelayOpen' = TRUE
    /\ xDiskCookie' = "proxy"
    /\ UNCHANGED <<
        tlsState, tlsVerOk, tlsKeyShareOk, tlsServerFlightSent, tlsFinVerified,
        appDataSent, unverifiedAppData,
        spankStage, spankFault, daemonBlocked, userTaskLaunched, userTaskRunning,
        xRelayAccepted, xRelayBadPeer, xRelayCleaned
       >>

\* Checks proxy cookie and SO_PEERCRED owner UID; mutant X11CrossUid omits peerUid check.
XRelayConnect(peerUid, cookie) ==
    /\ xRelayOpen
    /\ peerUid \in Uids
    /\ cookie \in Cookies
    /\ cookie = "proxy"
    /\ (peerUid = "owner" \/ "X11CrossUid" \in Mutations)
    /\ ~(peerUid = "owner" /\ cookie = "proxy" /\ xRelayAccepted)
    /\ ~xRelayBadPeer
    /\ xRelayAccepted' = (xRelayAccepted \/ (peerUid = "owner" /\ cookie = "proxy"))
    /\ xRelayBadPeer' = (xRelayBadPeer \/ (peerUid # "owner" \/ cookie # "proxy"))
    /\ UNCHANGED <<
        tlsState, tlsVerOk, tlsKeyShareOk, tlsServerFlightSent, tlsFinVerified,
        appDataSent, unverifiedAppData,
        spankStage, spankFault, daemonBlocked, userTaskLaunched, userTaskRunning,
        xSocketExists, xRelayOpen, xDiskCookie, xRelayCleaned
       >>

XRelayTeardown ==
    /\ xSocketExists
    /\ spankStage \in {"TaskExit", "Aborted"}
    /\ xSocketExists' = FALSE
    /\ xRelayOpen' = FALSE
    /\ xDiskCookie' = "none"
    /\ xRelayCleaned' = TRUE
    /\ UNCHANGED <<
        tlsState, tlsVerOk, tlsKeyShareOk, tlsServerFlightSent, tlsFinVerified,
        appDataSent, unverifiedAppData,
        spankStage, spankFault, daemonBlocked, userTaskLaunched, userTaskRunning,
        xRelayAccepted, xRelayBadPeer
       >>

Done ==
    /\ (tlsState = "Rejected" \/ (tlsState = "Established" /\ appDataSent))
    /\ spankStage \in {"Done", "Aborted"}
    /\ ~xSocketExists

Next ==
    \/ \E v, k \in BOOLEAN : TlsClientHello(v, k)
    \/ TlsServerFlight
    \/ \E m \in BOOLEAN : TlsVerifyClientFin(m)
    \/ TlsSendAppData
    \/ SpankStart
    \/ SpankStepOk
    \/ SpankLaunchTask
    \/ UserTaskExit
    \/ SpankExitOk
    \/ SpankTimeoutKill
    \/ SpankCrash
    \/ SpankMutantLaunchAfterTimeout
    \/ XRelaySetup
    \/ \E u \in Uids, c \in Cookies : XRelayConnect(u, c)
    \/ XRelayTeardown
    \/ (Done /\ UNCHANGED vars)

Spec == Init /\ [][Next]_vars

AppDataRequiresVerifiedTlsFin ==
    /\ (tlsState = "Established" => (tlsVerOk /\ tlsKeyShareOk /\ tlsServerFlightSent /\ tlsFinVerified))
    /\ ~unverifiedAppData

RealDisplayCookieNeverOnNodeDisk ==
    xDiskCookie # "real"

DisplayRelayStrictUidAndCookie ==
    ~xRelayBadPeer

SpankFaultNeverRunsRequiredJob ==
    /\ (spankFault \in {"TimedOut", "Crashed"} => ~userTaskLaunched)
    /\ ~daemonBlocked

CompletedJobLeavesNoDisplaySockets ==
    spankStage = "Done" => ~xSocketExists

ReachWitnessNotFound ==
    ~(tlsState = "Established"
      /\ tlsFinVerified
      /\ appDataSent
      /\ spankStage = "Done"
      /\ spankFault = "None"
      /\ userTaskLaunched
      /\ xRelayAccepted
      /\ xRelayCleaned
      /\ ~xSocketExists)
=========================================================================
