-------------------------- MODULE PreemptSuspend --------------------------
(*
CPU-only preemption suspension, sticky admin pin (`AdminWhileReleased`),
legacy cause decoding, GPU exclusion, and oldest-waiting gang barrier across
two nodes.

Nodes:
  1: CpuCap=2, MemCap=2, GpuCap=1
  2: CpuCap=1, MemCap=2, GpuCap=0

Jobs:
  A: spans {1, 2}, CPU=1, MEM=1, GPU=0 (starts Preempt-suspended, oldest barrier target)
  B: node {1},     CPU=1, MEM=1, GPU=0 (starts running)
  C: node {2},     CPU=1, MEM=1, GPU=0 (starts running)
  D: node {1},     CPU=1, MEM=1, GPU=0 (starts pending, younger peer)
  E: node {2},     CPU=1, MEM=1, GPU=0 (starts pending, younger peer)
  G: node {1},     CPU=1, MEM=0, GPU=1 (starts running, GPU-non-suspendable)
*)
EXTENDS Naturals, FiniteSets
CONSTANT Mutations
VARIABLES state, cause, freeCpu, freeMem, freeGpu, releasedOwners, adminPinned, legacyState
vars == <<state, cause, freeCpu, freeMem, freeGpu, releasedOwners, adminPinned, legacyState>>

Nodes == {1, 2}
Jobs == {"A", "B", "C", "D", "E", "G"}
PeerJobs == {"B", "C", "D", "E"}

CpuCap == [n \in Nodes |-> IF n = 1 THEN 2 ELSE 1]
MemCap == [n \in Nodes |-> 2]
GpuCap == [n \in Nodes |-> IF n = 1 THEN 1 ELSE 0]

NodesOf(j) ==
  IF j = "A" THEN {1, 2}
  ELSE IF j \in {"B", "D", "G"} THEN {1}
  ELSE {2}

CpuReq == [j \in Jobs |-> 1]
MemReq == [j \in Jobs |-> IF j = "G" THEN 0 ELSE 1]
GpuReq == [j \in Jobs |-> IF j = "G" THEN 1 ELSE 0]

EffectiveCause(susp, raw) ==
  IF ~susp THEN "none"
  ELSE IF raw = "none" THEN (IF "LostCause" \in Mutations THEN "preempt" ELSE "admin")
  ELSE raw

ActiveCpu(j, n) ==
  IF n \in NodesOf(j) /\ (state[j] = "run" \/ (state[j] = "susp" /\ cause[j] = "admin"))
  THEN CpuReq[j] ELSE 0

ActiveMem(j, n) ==
  IF n \in NodesOf(j) /\ state[j] \in {"run", "susp"}
  THEN MemReq[j] ELSE 0

ActiveGpu(j, n) ==
  IF n \in NodesOf(j) /\ state[j] \in {"run", "susp"}
  THEN GpuReq[j] ELSE 0

ReleasedOf(j, n) ==
  IF n \in NodesOf(j) /\ state[j] = "susp" /\ cause[j] \in {"preempt", "adminWhileReleased"}
  THEN 1 ELSE 0

CpuHeld(n) ==
  ActiveCpu("A", n) + ActiveCpu("B", n) + ActiveCpu("C", n) +
  ActiveCpu("D", n) + ActiveCpu("E", n) + ActiveCpu("G", n)

MemHeld(n) ==
  ActiveMem("A", n) + ActiveMem("B", n) + ActiveMem("C", n) +
  ActiveMem("D", n) + ActiveMem("E", n) + ActiveMem("G", n)

GpuHeld(n) ==
  ActiveGpu("A", n) + ActiveGpu("B", n) + ActiveGpu("C", n) +
  ActiveGpu("D", n) + ActiveGpu("E", n) + ActiveGpu("G", n)

ReleasedHeld(n) ==
  ReleasedOf("A", n) + ReleasedOf("B", n) + ReleasedOf("C", n) +
  ReleasedOf("D", n) + ReleasedOf("E", n) + ReleasedOf("G", n)

BarrierBlocks(j) ==
  /\ state["A"] = "susp"
  /\ cause["A"] = "preempt"
  /\ (NodesOf(j) \cap NodesOf("A")) # {}

Init ==
  /\ state = [j \in Jobs |->
       IF j \in {"B", "C", "G"} THEN "run"
       ELSE IF j = "A" THEN "susp"
       ELSE "pend"]
  /\ cause = [j \in Jobs |-> IF j = "A" THEN "preempt" ELSE "none"]
  /\ freeCpu = [n \in Nodes |-> 0]
  /\ freeMem = [n \in Nodes |-> 0]
  /\ freeGpu = [n \in Nodes |-> 0]
  /\ releasedOwners = [n \in Nodes |-> 1]
  /\ adminPinned = {}
  /\ legacyState = "susp"

YieldPeer(j) ==
  /\ j \in PeerJobs
  /\ state[j] = "run"
  /\ state' = [state EXCEPT ![j] = "pend"]
  /\ cause' = [cause EXCEPT ![j] = "none"]
  /\ freeCpu' = [n \in Nodes |-> IF n \in NodesOf(j) THEN freeCpu[n] + CpuReq[j] ELSE freeCpu[n]]
  /\ freeMem' = [n \in Nodes |-> IF n \in NodesOf(j) THEN freeMem[n] + MemReq[j] ELSE freeMem[n]]
  /\ freeGpu' = [n \in Nodes |-> IF n \in NodesOf(j) THEN freeGpu[n] + GpuReq[j] ELSE freeGpu[n]]
  /\ UNCHANGED <<releasedOwners, adminPinned, legacyState>>

StartPeer(j) ==
  /\ j \in PeerJobs
  /\ state[j] = "pend"
  /\ ~BarrierBlocks(j) \/ "Starve" \in Mutations
  /\ \A n \in NodesOf(j) :
       freeCpu[n] >= CpuReq[j] /\ freeMem[n] >= MemReq[j] /\ freeGpu[n] >= GpuReq[j]
  /\ state' = [state EXCEPT ![j] = "run"]
  /\ cause' = [cause EXCEPT ![j] = "none"]
  /\ freeCpu' = [n \in Nodes |-> IF n \in NodesOf(j) THEN freeCpu[n] - CpuReq[j] ELSE freeCpu[n]]
  /\ freeMem' = [n \in Nodes |-> IF n \in NodesOf(j) THEN freeMem[n] - MemReq[j] ELSE freeMem[n]]
  /\ freeGpu' = [n \in Nodes |-> IF n \in NodesOf(j) THEN freeGpu[n] - GpuReq[j] ELSE freeGpu[n]]
  /\ UNCHANGED <<releasedOwners, adminPinned, legacyState>>

SuspendJob(j) ==
  /\ j \in {"B", "C", "G"}
  /\ state[j] = "run"
  /\ GpuReq[j] = 0 \/ "Gpu" \in Mutations
  /\ state' = [state EXCEPT ![j] = "susp"]
  /\ cause' = [cause EXCEPT ![j] = "preempt"]
  /\ freeCpu' = [n \in Nodes |-> IF n \in NodesOf(j) THEN freeCpu[n] + CpuReq[j] ELSE freeCpu[n]]
  /\ freeMem' = [n \in Nodes |->
       IF n \in NodesOf(j) /\ "RamFree" \in Mutations
       THEN freeMem[n] + MemReq[j]
       ELSE freeMem[n]]
  /\ releasedOwners' = [n \in Nodes |->
       IF n \in NodesOf(j) THEN releasedOwners[n] + 1 ELSE releasedOwners[n]]
  /\ UNCHANGED <<freeGpu, adminPinned, legacyState>>

AdminPinA ==
  /\ state["A"] = "susp"
  /\ cause["A"] = "preempt"
  /\ cause' = [cause EXCEPT !["A"] = "adminWhileReleased"]
  /\ adminPinned' = adminPinned \cup {"A"}
  /\ UNCHANGED <<state, freeCpu, freeMem, freeGpu, releasedOwners, legacyState>>

ReclaimAdminA ==
  /\ state["A"] = "susp"
  /\ cause["A"] = "adminWhileReleased"
  /\ \A n \in NodesOf("A") : freeCpu[n] >= CpuReq["A"]
  /\ cause' = [cause EXCEPT !["A"] = "admin"]
  /\ freeCpu' = [n \in Nodes |-> IF n \in NodesOf("A") THEN freeCpu[n] - CpuReq["A"] ELSE freeCpu[n]]
  /\ releasedOwners' = [n \in Nodes |->
       IF n \in NodesOf("A") THEN releasedOwners[n] - 1 ELSE releasedOwners[n]]
  /\ UNCHANGED <<state, freeMem, freeGpu, adminPinned, legacyState>>

AutoResumeA ==
  /\ state["A"] = "susp"
  /\ (cause["A"] = "preempt" \/
       ("AdminResume" \in Mutations /\ cause["A"] \in {"admin", "adminWhileReleased"}))
  /\ (cause["A"] = "admin" \/ (\A n \in NodesOf("A") : freeCpu[n] >= CpuReq["A"]))
  /\ state' = [state EXCEPT !["A"] = "run"]
  /\ cause' = [cause EXCEPT !["A"] = "none"]
  /\ freeCpu' = [n \in Nodes |->
       IF n \in NodesOf("A") /\ cause["A"] # "admin"
       THEN freeCpu[n] - CpuReq["A"]
       ELSE freeCpu[n]]
  /\ releasedOwners' = [n \in Nodes |->
       IF n \in NodesOf("A") /\ cause["A"] \in {"preempt", "adminWhileReleased"}
       THEN releasedOwners[n] - 1
       ELSE releasedOwners[n]]
  /\ UNCHANGED <<freeMem, freeGpu, adminPinned, legacyState>>

ExitSuspended(j) ==
  /\ j \in {"A", "B", "C"}
  /\ state[j] = "susp"
  /\ state' = [state EXCEPT ![j] = "done"]
  /\ cause' = [cause EXCEPT ![j] = "none"]
  /\ freeCpu' = [n \in Nodes |->
       IF n \in NodesOf(j) /\
          (cause[j] = "admin" \/ ("DoubleFree" \in Mutations /\ cause[j] \in {"preempt", "adminWhileReleased"}))
       THEN freeCpu[n] + CpuReq[j]
       ELSE freeCpu[n]]
  /\ freeMem' = [n \in Nodes |-> IF n \in NodesOf(j) THEN freeMem[n] + MemReq[j] ELSE freeMem[n]]
  /\ freeGpu' = [n \in Nodes |-> IF n \in NodesOf(j) THEN freeGpu[n] + GpuReq[j] ELSE freeGpu[n]]
  /\ releasedOwners' = [n \in Nodes |->
       IF n \in NodesOf(j) /\ cause[j] \in {"preempt", "adminWhileReleased"}
       THEN releasedOwners[n] - 1
       ELSE releasedOwners[n]]
  /\ UNCHANGED <<adminPinned, legacyState>>

LegacyAutoResume ==
  /\ legacyState = "susp"
  /\ EffectiveCause(TRUE, "none") = "preempt"
  /\ legacyState' = "run"
  /\ UNCHANGED <<state, cause, freeCpu, freeMem, freeGpu, releasedOwners, adminPinned>>

Next ==
  \/ \E j \in PeerJobs : YieldPeer(j) \/ StartPeer(j)
  \/ \E j \in {"B", "C", "G"} : SuspendJob(j)
  \/ \E j \in {"A", "B", "C"} : ExitSuspended(j)
  \/ AdminPinA
  \/ ReclaimAdminA
  \/ AutoResumeA
  \/ LegacyAutoResume
  \/ UNCHANGED vars

Spec ==
  /\ Init
  /\ [][Next]_vars
  /\ \A j \in PeerJobs : WF_vars(YieldPeer(j))
  /\ WF_vars(AutoResumeA)
  /\ WF_vars(ReclaimAdminA)

TypeOK ==
  /\ state \in [Jobs -> {"pend", "run", "susp", "done"}]
  /\ cause \in [Jobs -> {"none", "admin", "preempt", "adminWhileReleased"}]
  /\ adminPinned \subseteq Jobs
  /\ legacyState \in {"susp", "run"}

NoDoubleFree ==
  \A n \in Nodes :
    /\ freeCpu[n] <= CpuCap[n]
    /\ freeCpu[n] + CpuHeld(n) = CpuCap[n]
    /\ releasedOwners[n] = ReleasedHeld(n)

MemHeldWhileSuspended ==
  \A n \in Nodes :
    /\ freeMem[n] + MemHeld(n) = MemCap[n]
    /\ freeGpu[n] + GpuHeld(n) = GpuCap[n]

GpuNeverSuspended ==
  cause["G"] \notin {"preempt", "adminWhileReleased"}

AdminNeverAutoResumes ==
  \A j \in adminPinned : state[j] # "run"

LegacyIsAdmin ==
  /\ EffectiveCause(TRUE, "none") = "admin"
  /\ legacyState = "susp"

NoStarve ==
  [](cause["A"] = "preempt" => <>(cause["A"] # "preempt"))
=============================================================================