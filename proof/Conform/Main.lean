import PurrProofs.Sched
import PurrProofs.Lending
import PurrProofs.Checkpoint
import PurrProofs.Preemption
import PurrProofs.Journal
import PurrProofs.ReadBarrier
import PurrProofs.QuorumScan
import PurrProofs.Timeline
import PurrProofs.Budget
import PurrProofs.Credits
import PurrProofs.Pairing
import PurrProofs.UnifiedConfig
import PurrProofs.StructuredResult
import PurrProofs.Federation
import PurrProofs.SiteSummary
import PurrProofs.Provenance
import PurrProofs.UsageAccounting
import PurrProofs.Sizing
import PurrProofs.RankShell
import PurrProofs.BatchNodes
import PurrProofs.Accrual
import PurrProofs.AccountingBounds
import PurrProofs.DeviceAffinity
import PurrProofs.Selectors
import PurrProofs.Reorder
import PurrProofs.Flexible
import PurrProofs.Undo
import PurrProofs.Soak
import PurrProofs.Equipment
import PurrProofs.Reboot
import PurrProofs.Tenant
import PurrProofs.Phases
import PurrProofs.Policy
import PurrProofs.GpuMode
import PurrProofs.Sockets
import PurrProofs.Specialization
import PurrProofs.Uniform
import PurrProofs.Heterogeneous
import PurrProofs.Membership
import PurrProofs.Relocation
import PurrProofs.Fanout
import PurrProofs.CancelRelay
import PurrProofs.Pressure
import PurrProofs.Receipts
import PurrProofs.Domains
import PurrProofs.Balance
import PurrProofs.Stragglers
import PurrProofs.SweepLease
import PurrProofs.WarmPool
import PurrProofs.GpuScrub
import PurrProofs.Hospitality
import PurrProofs.Reservations
import PurrProofs.FrontFiles

/-!
# The model as a program

Reads one command per line from standard input and writes one line per command: what
the scheduler decided and what it then holds. The conformance test
(`crates/core/tests/lean_conformance.rs`) drives this program and the Rust scheduler
with the same commands and compares the lines.

Tokens are separated by spaces. A list is its length followed by its items; an absent
value is `-`.
-/

open Purr

abbrev Parse := StateT (List String) (Except String)

def tok : Parse String := do
  match ← get with
  | t :: rest => set rest; pure t
  | [] => throw "unexpected end of line"

def nat : Parse Nat := do
  let t ← tok
  match t.toNat? with
  | some n => pure n
  | none => throw s!"not a number: {t}"

def flag : Parse Bool := do pure ((← nat) != 0)

def signedMs : Parse Int := do
  let text ← tok
  match text.toInt? with
  | some value => pure value
  | none => throw "invalid millisecond interval"

def rankSlot : Parse RankShell.Slot := do
  pure ⟨← nat, ← nat, ← nat, ← nat, ← nat, ← nat, ← nat, ← nat⟩

def opt {α : Type} (p : Parse α) : Parse (Option α) := do
  match ← get with
  | "-" :: rest => set rest; pure none
  | _ => some <$> p

def many {α : Type} (p : Parse α) : Parse (List α) := do
  let n ← nat
  (List.range n).mapM fun _ => p

def vec : Parse Vec := many nat

def nodeConfig : Parse NodeConfig := do
  let cores ← nat
  let threads ← nat
  let mem ← nat
  let weight ← nat
  let counts ← many (do
    let name ← tok
    let model ← opt tok
    let count ← nat
    pure (name, model, count))
  let devices ← many (do
    let kind ← tok
    let model ← opt tok
    let units ← nat
    let shared ← opt tok
    pure (kind, model, units, shared))
  pure ⟨cores, threads, mem, counts, devices, weight⟩

def memReq : Parse MemReq := do
  match ← tok with
  | "node" => .perNode <$> nat
  | "cpu" => .perCpu <$> nat
  | "gpu" => .perGpu <$> nat
  | "whole" => pure .wholeNode
  | t => throw s!"not a memory request: {t}"

def reason : Parse Reason := do
  match ← tok with
  | "PartitionDown" => pure .partitionDown
  | "PartitionInactive" => pure .partitionInactive
  | t => throw s!"not a reason a partition can be down for: {t}"

def partition : Parse Partition := do
  let nodes ← many nat
  let starts ← flag
  let downReason ← reason
  let maxTime ← nat
  let minNodes ← nat
  let maxNodes ← opt nat
  let exclusive ← flag
  let defMem ← opt memReq
  let maxMem ← opt memReq
  let tier ← nat
  pure ⟨nodes, starts, downReason, maxTime, minNodes, maxNodes, exclusive, defMem, maxMem, tier⟩

def gresReq : Parse GresReq := do
  let kind ← tok
  let model ← opt tok
  let count ← nat
  let per ← do
    match ← tok with
    | "node" => pure ReqPer.node
    | "task" => pure ReqPer.task
    | "job" => pure ReqPer.job
    | t => throw s!"not a count basis: {t}"
  pure ⟨kind, model, count, per⟩

def request : Parse Request := do
  let minNodes ← nat
  let maxNodes ← opt nat
  let ntasks ← opt nat
  let perNode ← opt nat
  let cpus ← opt nat
  let oneThread ← flag
  let mem ← opt memReq
  let gres ← many gresReq
  let exclusive ← flag
  let nodelist ← many tok
  let exclude ← many tok
  pure ⟨minNodes, maxNodes, ntasks, perNode, cpus, oneThread, mem, gres, exclusive, nodelist, exclude⟩

def devAlloc : Parse DevAlloc := do
  let kind ← nat
  let device ← nat
  let units ← nat
  pure ⟨kind, device, units⟩

def countAlloc : Parse CountAlloc := do
  let kind ← nat
  let item ← nat
  let units ← nat
  pure ⟨kind, item, units⟩

def nodeAlloc : Parse NodeAlloc := do
  let node ← nat
  let cores ← nat
  let mem ← nat
  let tasks ← nat
  let devices ← many devAlloc
  let counts ← many countAlloc
  pure ⟨node, cores, mem, tasks, devices, counts⟩

/-- What a session keeps: the configuration, to rebuild from, and the scheduler. -/
structure Session where
  gres : List String := []
  configs : List (Option NodeConfig) := []
  parts : List (Option Partition) := []
  selectCore : Bool := true
  selectMemory : Bool := true
  depth : Nat := 1
  sched : Sched := default
  sky : Sky := default

def Session.gresIndex (s : Session) (name : String) : Option Nat := s.gres.idxOf? name

/-- Node names are `n0`, `n1`, ... -/
def Session.nodeIndex (s : Session) (name : String) : Option Nat :=
  match name.toList with
  | 'n' :: rest =>
    match (String.ofList rest).toNat? with
    | some i => if i < s.configs.length then some i else none
    | none => none
  | _ => none

/-! ## Writing -/

def list {α : Type} (f : α → String) (l : List α) : String :=
  "[" ++ ",".intercalate (l.map f) ++ "]"

def showVec (v : Vec) : String := list toString v

def showReason : Reason → String
  | .none => "None"
  | .priority => "Priority"
  | .resources => "Resources"
  | .partitionDown => "PartitionDown"
  | .partitionInactive => "PartitionInactive"
  | .partitionTimeLimit => "PartitionTimeLimit"
  | .partitionNodeLimit => "PartitionNodeLimit"
  | .arrayTaskLimit => "JobArrayTaskLimit"
  | .maxMemPerLimit => "MaxMemPerLimit"
  | .reqNodeNotAvail => "ReqNodeNotAvail"

def showImpossible : Impossible → String
  | .nodes => "Nodes"
  | .memory => "Memory"
  | .gres => "Gres"
  | .nodeName => "NodeName"

def showPlace (s : Sched) (p : Nat × Demand) : String :=
  let threads := ((s.nodes[p.1]?).map (·.node.threads)).getD 0
  let d := p.2
  let cores := amt d.amount CORES
  s!"({p.1} {d.tasks} {cores} {cores * threads} {amt d.amount MEM} " ++
    list (fun x : DevAlloc => s!"{x.kind}:{x.device}:{x.units}") d.devices ++ " " ++
    list (fun c : CountAlloc => s!"{c.kind}:{c.item}:{c.units}") d.counts ++ ")"

def showStart (s : Sched) (st : Start) : String :=
  s!"({st.job} {st.part} " ++ list (showPlace s) st.places ++ ")"

/-- Everything that can be asked of the scheduler. -/
def summary (s : Sched) : String :=
  let planned := list (fun p : Nat × Nat => s!"({p.1} {p.2})") s.pass.starts
  let free := list (fun n : NodeState => showVec n.base.current) s.nodes
  let plannedNodes := list toString
    ((s.nodes.zipIdx.filter fun p => p.1.plan.isSome).map (·.2))
  let queued := (s.queue.filter (!·.dead)).length
  s!"planned {planned} on {plannedNodes} free {free} stale {s.isStale} queued {queued} remembered {s.remembered}"

/-! ## Commands -/

def rebuild (ses : Session) (usable : List Bool) (now : Nat) : Sched :=
  Sched.new (ses.configs.zip usable) ses.parts ses.selectCore ses.selectMemory ses.depth
    ses.gresIndex now

def guestReport : Parse GuestReports.Report := do
  match ← tok with
  | "E" => pure .exitTwo
  | "Y" => pure .yielded
  | "T" => pure .timeLimit
  | t => throw s!"unknown guest report {t}"

def command (ses : Session) : Parse (Session × String) := do
  match ← tok with
  | "scan-generation" =>
    let previous ← nat
    let target ← nat
    let complete ← nat
    unless complete ≤ 1 do throw "expected 0 or 1"
    pure (ses, toString (QuorumScan.confirmedGeneration previous target (complete == 1)))
  | "cpu-bounds" =>
    let r : AccountingBounds.Request :=
      ⟨← nat, ← opt nat, ← opt nat, ← opt nat, ← nat, ← flag, ← many nat, ← many nat⟩
    let answer := AccountingBounds.cpuBounds r
    pure (ses, answer.elim "-" fun p => s!"{p.1} {p.2}")
  | "history-window" =>
    let submitted ← nat
    let upper ← nat
    let observed ← nat
    let clock : Accrual.Clock := ⟨← nat, ← opt nat, none⟩
    pure (ses, (AccountingBounds.historyRow submitted upper observed clock).elim "-" toString)
  | "guest-reports" =>
    let order := [← guestReport, ← guestReport, ← guestReport]
    unless order.Perm GuestReports.reports do throw "expected each of E, Y and T once"
    pure (ses, match order.foldl GuestReports.receive .waiting with
      | .timeout => "TIMEOUT"
      | .preempted => "PREEMPTED"
      | .failed => "FAILED"
      | .waiting => "WAITING")
  | "client-reports" =>
    let ordered ← nat
    unless ordered ≤ 1 do throw "expected 0 or 1"
    pure (ses, match ClientReports.classify (ordered == 1) with
      | .cancelled => "CANCELLED"
      | .timeout => "TIMEOUT"
      | .waiting => "WAITING")
  | "read-window" =>
    let action := ReadBarrier.next (← nat) (← nat) (← nat) (← nat)
    pure (ses, match action with
      | .wait => "wait"
      | .wake => "wake"
      | .take => "take")
  | "read-ready" =>
    let ok := ReadBarrier.ready (← nat) (← nat)
    pure (ses, if ok then "1" else "0")
  | "front-files" =>
    let limit ← nat
    let steps := (← many nat).zip (← many nat)
    let shown := (FrontFiles.trace limit FrontFiles.empty 1 steps).map fun (second, size, last) =>
      s!"{if second then 1 else 0}:{size}:{last}"
    pure (ses, " ".intercalate shown)
  | "front-start" =>
    let last ← nat
    let kept ← many nat
    pure (ses, toString (FrontFiles.continued kept.contains last kept.length))
  | "front-recovery" =>
    let owned ← flag
    let intact ← flag
    let current ← flag
    let last ← nat
    let kept ← many nat
    let recovered := FrontFiles.recovered owned intact last kept
    let cleanup := recovered.isSome && FrontFiles.mayDelete owned current
    pure (ses, recovered.elim "-" toString ++ if cleanup then " 1" else " 0")
  | "site-age" =>
    let age := SiteSummary.age (← nat) (← nat) (← nat)
    pure (ses, age.elim "-" toString)
  | "result" =>
    let ok ← flag
    let direct ← opt nat
    let ended ← opt nat
    let rpc ← opt nat
    let code := StructuredResult.selected ok direct ended rpc
    let linked := StructuredResult.linked ok direct ended rpc
    pure (ses, code.elim "-" toString ++ if linked then " 1" else " 0")
  | "group" =>
    let ok := Heterogeneous.complete (← nat) (← nat) (← many nat)
    pure (ses, if ok then "yes" else "no")
  | "member" =>
    let ok := Membership.permits (← flag) (← nat) (← nat) (← nat) (← nat)
      (← many nat) (← many nat)
    pure (ses, if ok then "yes" else "no")
  | "relocate" =>
    let ok := Relocation.eligible (← nat) (← nat) (← nat) (← nat)
    pure (ses, if ok then "yes" else "no")
  | "cancel-relay" =>
    let issued : CancelRelay.Run := ⟨← nat, ← nat⟩
    let rank ← nat
    let slot := if ← flag then some (issued, rank) else none
    let offered : CancelRelay.Run := ⟨← nat, ← nat⟩
    let ok := CancelRelay.accept slot offered (← flag) (← flag) (← flag)
    pure (ses, if ok then "yes" else "no")
  | "reorder-slot" =>
    let id ← nat
    let prior ← nat
    let score ← nat
    let previous ← opt (do pure (← nat, ← nat))
    pure (ses, (Reorder.ceiling id prior score previous).elim "-" toString)
  | "reorder-nice" =>
    let result := Reorder.adjust (← signedMs) (← signedMs) (← signedMs) (← signedMs)
    pure (ses, result.elim "-" fun p => s!"{p.1} {p.2}")
  | "relay" =>
    let parent := Fanout.parent (← nat) (← nat)
    let ok := Fanout.verified (← nat) (← many flag)
    pure (ses, parent.elim "-" toString ++ (if ok then " yes" else " no"))
  | "pressure" =>
    let load := Pressure.load (← nat) (← nat) (← nat)
    let result := Pressure.score (← flag) load (← nat) (← nat) (← nat) (← nat)
    pure (ses, s!"{load} {result}")
  | "rows" =>
    pure (ses, toString (Receipts.rows (← many flag)))
  | "domains" =>
    pure (ses, toString (Domains.width (← nat) (← nat)))
  | "idle" =>
    let observation := Stragglers.idle (← signedMs) (← signedMs) (← nat) (← flag)
    pure (ses, observation.elim "-" toString)
  | "slow" =>
    let warn := Stragglers.slow (← flag) (← nat) (← nat)
    let (atMs,count) := Stragglers.tick (← nat) (← nat) (← nat)
    pure (ses, s!"{warn} {atMs} {count}")
  | "balance" =>
    let n ← nat
    let t ← nat
    let rates ← vec
    let cs := Balance.caps rates t
    let prev := Balance.caps rates (t - 1)
    if (∀ c ∈ cs, 0 < c) ∧ cs.length ≤ n ∧ n ≤ cs.sum ∧
        ¬ ((∀ c ∈ prev, 0 < c) ∧ prev.length ≤ n ∧ n ≤ prev.sum) then
      pure (ses, String.intercalate " " ((Balance.allocate cs n).map toString))
    else pure (ses, "invalid")
  | "frame" =>
    let next := Receipts.next (← nat) (← nat) (← nat)
    pure (ses, next.elim "-" toString)
  | "credits" =>
    let rate ← nat
    let hold ← nat
    let ms ← nat
    let due := Credits.debit rate hold ms
    let free := Credits.available (← nat) (← nat) hold
    pure (ses, s!"{due} {free}")
  | "sweep" =>
    let ticket : Parse SweepLease.Ticket := do pure ⟨← nat, ← nat, ← nat, ← nat⟩
    let ok := SweepLease.fresh (← ticket) (← ticket) (← nat) (← nat)
    pure (ses, if ok then "yes" else "no")
  | "soak-quorum" =>
    let result := Soak.unanimous (← nat) (← many nat)
    pure (ses, if result then "yes" else "no")
  | "gpu_scrub" =>
    let ok := GpuScrub.cleared (← nat) (← nat) (← nat) (← nat) (← nat)
    pure (ses, if ok then "yes" else "no")
  | "warm" =>
    let stamp : Parse WarmPool.Fence := do
      let who : WarmPool.Owner := ⟨← nat, ← tok, ← tok⟩
      pure ⟨who, ← nat, ← nat, ← nat, ← nat⟩
    let ok := WarmPool.permits (← stamp) (← stamp) (← flag)
    pure (ses, if ok then "yes" else "no")
  | "pairing" =>
    let demand ← many nat
    let live ← many nat
    pure (ses, toString (Pairing.score demand live))
  | "phases" =>
    let cap ← nat
    let before ← nat
    let offered ← nat
    let top ← nat
    let ms ← nat
    let us ← nat
    pure (ses, s!"{Phases.kept cap before offered} {Phases.dropped cap before offered} " ++
      s!"{Phases.startNs top ms} {Phases.endNs top ms us}")
  | "policy-node" =>
    let node ← nat
    let profile ← nat
    let mask ← opt (many (do pure (← nat, ← nat)))
    pure (ses, toString (Policy.eligible mask node profile))
  | "timeline-release" =>
    let (atTime, timedOut) := Timeline.release (← nat) (← nat) (← opt nat) (← nat)
    pure (ses, s!"{atTime} {timedOut}")
  | "spec-order" =>
    let result := Specialization.coreAt (← nat) (← nat) (← flag) (← nat)
    pure (ses, (result.map toString).getD "-")
  | "spec-counts" =>
    let result := Specialization.counts (← nat) (← nat) (← nat) (← nat) (← flag)
    pure (ses, match result with
      | some (available, charge) => s!"{available} {charge}"
      | none => "-")
  | "socket-capacity" =>
    let free ← nat
    let threads ← nat
    let width ← nat
    let maximum ← nat
    let tasks ← nat
    let need := (Sockets.needed tasks threads width maximum).map toString
    pure (ses, s!"{Sockets.capacity free threads width maximum} {need.getD "-"}")
  | "gpu-consent" =>
    let result := GpuMode.permits (← nat) (← nat) (← nat) (← nat) (← nat)
    pure (ses, toString result)
  | "gpu-pressure" =>
    let result := GpuMode.admits (← nat) (← nat) (← nat) (← nat) (← nat) (← nat) (← nat)
    pure (ses, toString result)
  | "policy" =>
    let fits := Policy.fits (← nat) (← nat) (← nat) (← nat) (← nat)
    let sign ← nat
    let raw := Int.ofNat (← nat)
    let word := if sign = 1 then -raw else raw
    let reply := match Policy.decision word with
      | some true => "accept"
      | some false => "refuse"
      | none => "invalid"
    pure (ses, s!"{fits} {reply}")
  | "uniform" =>
    let result := Uniform.needed (← nat) (← nat) (← nat)
    pure (ses, toString result)
  | "undo-window" =>
    let result := Undo.inWindow (← nat) (← nat) (← opt nat) (← nat)
    pure (ses, if result then "yes" else "no")
  | "memory-attachment" =>
    let result := (Equipment.attach (← nat) (← nat) (← nat)).map toString
    pure (ses, result.getD "-")
  | "equipment-window" =>
    let result := Equipment.active (← nat) (← nat) (← nat)
    pure (ses, if result then "yes" else "no")
  | "equipment-cap" =>
    let result := Equipment.cap (← nat) (← nat) (← nat)
    pure (ses, toString result)
  | "reboot-changed" =>
    let result := Reboot.changed (← nat) (← nat) (← signedMs) (← signedMs)
    pure (ses, if result then "yes" else "no")
  | "reboot-ticket" =>
    let result := Reboot.advance (← nat) (← nat)
    pure (ses, if result.2 then "yes" else "no")
  | "reboot-blocks" =>
    let result := Reboot.blocks (← flag) (← flag) (← flag)
    pure (ses, if result then "yes" else "no")
  | "tenant-connect" =>
    let result := Tenant.connects (← nat) [← nat, ← nat] (← nat) (← nat) (← nat) (← nat) (← nat)
    pure (ses, if result then "1" else "0")
  | "tenant-slot" =>
    let result := (Tenant.networkSlot (← nat) (← nat) (← nat)).map toString
    pure (ses, result.getD "-")
  | "tenant-ttl" =>
    let result := (Tenant.ttl (← nat) (← nat)).map toString
    pure (ses, result.getD "-")
  | "tenant-live" =>
    let result := Tenant.live (← nat) (← nat) (← nat) (← nat) (← flag)
    pure (ses, if result then "yes" else "no")
  | "tenant-view" =>
    let result := Tenant.visible (← flag) (← flag) (← nat) (← nat)
    pure (ses, if result then "yes" else "no")
  | "eligible-since" =>
    pure (ses, toString (Accrual.eligibleSince (← signedMs) (← signedMs) (← signedMs)))
  | "grant" =>
    let result := Flexible.grant (← nat) (← nat) (← nat)
    pure (ses, result.elim "-" toString)
  | "budget" =>
    let result := Budget.charge (← nat) (← nat) (← nat)
    pure (ses, result.elim "-" toString)
  | "capacity" =>
    let result := UnifiedConfig.capacity (← nat) (← nat) (← nat) (← opt nat) (← nat) (← nat)
    pure (ses, result.elim "-" toString)
  | "federation" =>
    let result := Federation.deliver (← nat) (← nat) (← nat) (← nat) (← flag) (← opt nat)
    match result with
    | .refuse => pure (ses, "refuse")
    | .admit => pure (ses, "admit")
    | .known id => pure (ses, s!"known {id}")
  | "bundle-fits" =>
    let result := Provenance.fits (← nat) (← nat) (← nat)
    pure (ses, if result then "yes" else "no")
  | "bundle-decode" =>
    let result := Provenance.mayDecode (← flag) (← flag) (← opt flag)
    pure (ses, if result then "yes" else "no")
  | "energy" =>
    let result := UsageAccounting.interval (← nat) (← nat) (← nat)
    pure (ses, result.elim "-" toString)
  | "rank_shell" =>
    let ok := RankShell.accepts (← rankSlot) (← rankSlot) (← flag) (← flag)
    pure (ses, if ok then "yes" else "no")
  | "rank_debug" =>
    let ok := RankShell.debugPolicy (← flag) (← nat) (← flag) (← flag) (← flag)
    pure (ses, if ok then "yes" else "no")
  | "pci_path" =>
    let result := DeviceAffinity.distance (← nat) (← nat) (← nat) (← flag)
    pure (ses, result.elim "-" toString)
  | "hca_choice" =>
    let result := DeviceAffinity.choose (← nat) (← nat) (← flag) (← flag)
    pure (ses, result.elim "-" toString)
  | "sample_peak" =>
    let (anon, file) := UsageAccounting.peak (← nat) (← nat) (← nat) (← nat)
    pure (ses, s!"{anon} {file}")
  | "sizing" =>
    let result := Sizing.reduction (← nat) (← nat) (← nat) (← nat) (← flag)
    pure (ses, result.elim "-" toString)
  | "processor-floor" =>
    let tasks ← nat
    let devices ← nat
    let minimum ← nat
    let threads ← nat
    pure (ses, if threads = 0 then "-" else toString (BatchNodes.coresFor tasks devices minimum threads))
  | "node-minimum" =>
    let req : BatchNodes.Limits := ⟨← nat, ← nat, ← nat, ← nat⟩
    let cap : BatchNodes.Limits := ⟨← nat, ← nat, ← nat, ← nat⟩
    pure (ses, if BatchNodes.fits req cap then "yes" else "no")
  | "selectors" =>
    let names ← many tok
    let patterns ← many tok
    let answer := Selectors.resolve names patterns
    pure (ses, answer.elim "-" (String.intercalate " "))
  | "age-clock" =>
    let old : Accrual.Clock := ⟨← nat, ← opt nat, ← opt nat⟩
    let now ← nat
    let eligible ← flag
    let groups ← many (do pure (← nat, ← opt nat))
    let room := Accrual.room groups
    let new := Accrual.update old now eligible room
    let since := new.since.elim "-" toString
    let waiting := new.waiting.elim "-" toString
    let yes := if room then "yes" else "no"
    pure (ses, s!"{yes} {new.banked} {since} {waiting} {Accrual.earned new (now+1000)}")
  | "cursor" =>
    let oldest ← nat
    let latest ← nat
    let seen ← nat
    pure (ses, toString (Journal.resume oldest latest seen))
  | "preempt" =>
    let width ← nat
    if width > 7 then throw "exhaustive search supports at most seven jobs"
    let table ← many flag
    if table.length != 2 ^ width then throw "incomplete feasibility table"
    let result := Preemption.plan width fun m => table[m]?.getD false
    pure (ses, toString (result.getD 0))
  | "yield" =>
    let decision := Checkpoint.decideYield (← nat) (← opt nat) (← flag) (← flag)
    let answer := match decision with
      | .stop => "stop"
      | .hold => "hold"
      | .resume => "resume"
    pure (ses, answer)
  | "gpu-offer" =>
    let total ← nat
    let parts ← nat
    let free ← nat
    let count ← nat
    let allowed := Lending.cost total parts count
    pure (ses, s!"{Lending.offer total parts free} {allowed}")
  | "new" =>
    let selectCore ← flag
    let selectMemory ← flag
    let depth ← nat
    let plain ← flag
    let grace ← nat
    let gres ← many tok
    let nodes ← many (do
      let cfg ← opt nodeConfig
      let usable ← flag
      pure (cfg, usable))
    let parts ← many (opt partition)
    let now ← nat
    let configs := nodes.map (·.1)
    let ses : Session := { gres, configs, parts, selectCore, selectMemory, depth }
    let sched := Sched.new nodes parts selectCore selectMemory depth ses.gresIndex now
    let sched := { sched with plain, grace }
    pure ({ ses with sched }, summary sched)
  | "submit" =>
    let job ← nat
    let priority ← nat
    let parts ← many nat
    let limit ← nat
    let oneClient ← flag
    let throttle ← opt (do
      let a ← nat
      let m ← nat
      pure (a, m))
    let res ← request
    let sched := ses.sched.enqueue job priority parts res limit oneClient throttle ses.gresIndex
      ses.nodeIndex
    pure ({ ses with sched }, summary sched)
  | "dequeue" =>
    let job ← nat
    let (sched, found) := ses.sched.dequeue job
    pure ({ ses with sched }, s!"{found} {summary sched}")
  | "run" =>
    let now ← nat
    let maxStarts ← nat
    let (sched, report) := ses.sched.run atLeastAsHard now maxStarts
    let starts := list (showStart sched) report.starts
    let waiting := list (fun w : Nat × Reason => s!"({w.1} {showReason w.2})") report.waiting
    pure ({ ses with sched }, s!"starts {starts} waiting {waiting} {summary sched}")
  | "free" =>
    let job ← nat
    let node ← nat
    let now ← nat
    let sched := ses.sched.freeNode job node now
    pure ({ ses with sched }, summary sched)
  | "usable" =>
    let node ← nat
    let usable ← flag
    let sched := ses.sched.setUsable node usable
    pure ({ ses with sched }, summary sched)
  | "setend" =>
    let job ← nat
    let now ← nat
    let ends ← nat
    let sched := ses.sched.setEnd job now ends
    pure ({ ses with sched }, summary sched)
  | "throttle" =>
    let array ← nat
    let limit ← nat
    let sched := ses.sched.setThrottle array limit
    pure ({ ses with sched }, summary sched)
  | "rebuild" =>
    let now ← nat
    let usable ← many flag
    let jobs ← many (do
      let job ← nat
      let ends ← nat
      let throttle ← opt (do
        let a ← nat
        let m ← nat
        pure (a, m))
      let alloc ← many nodeAlloc
      pure (job, ends, throttle, alloc))
    let sched := jobs.foldl (fun s j => s.hold j.1 j.2.2.2 now j.2.1 j.2.2.1) (rebuild ses usable now)
    let sched := { sched with plain := ses.sched.plain, grace := ses.sched.grace }
    pure ({ ses with sched }, summary sched)
  | "estimate" =>
    let part ← nat
    let limit ← nat
    let oneClient ← flag
    let now ← nat
    let res ← request
    let answer := match ses.sched.estimate part res limit oneClient ses.gresIndex ses.nodeIndex now with
      | some (at_, nodes, cpus) => s!"{at_} {list toString nodes} {cpus}"
      | none => "-"
    pure (ses, s!"estimate {answer}")
  | "check" =>
    let part ← nat
    let limit ← nat
    let oneClient ← flag
    let res ← request
    let answer := match ses.sched.shapeFor part res limit oneClient ses.gresIndex ses.nodeIndex with
      | .ok sh => match sh.blocked with
        | some r => s!"ok {showReason r}"
        | none => "ok -"
      | .error e => s!"err {showImpossible e}"
    pure (ses, s!"check {answer}")
  -- Skylines on their own.
  | "sky-new" =>
    let origin ← nat
    let free ← vec
    let sky := Sky.new origin free
    pure ({ ses with sky }, showSky sky)
  | "sky-take" =>
    let a ← nat
    let b ← nat
    let x ← vec
    let sky := ses.sky.take a b x
    pure ({ ses with sky }, showSky sky)
  | "sky-give" =>
    let a ← nat
    let b ← nat
    let x ← vec
    let sky := ses.sky.give a b x
    pure ({ ses with sky }, showSky sky)
  | "sky-advance" =>
    let now ← nat
    let sky := ses.sky.advance now
    pure ({ ses with sky }, showSky sky)
  | "sky-min" =>
    let a ← nat
    let b ← nat
    pure (ses, showVec (ses.sky.windowMin a b))
  | "sky-dump" =>
    let segments := (ses.sky.origin, ses.sky.first) :: ses.sky.rest
    pure (ses, list (fun p : Nat × Vec => s!"({p.1} {showVec p.2})") segments)
  | "sky-next" =>
    let t ← nat
    let answer := match ses.sky.nextChange t with
      | some x => toString x
      | none => "-"
    pure (ses, answer)
  | "sky-earliest" =>
    let fr ← nat
    let len ← nat
    let kind ← tok
    let fits : Vec → Bool ← match kind with
      | "all" => do
        let want ← vec
        pure fun low => (want.zipIdx.all fun p => p.1 ≤ amt low p.2)
      | "any" => do
        -- One of two dimensions must have room: a choice between devices.
        let d ← nat
        let x ← nat
        let e ← nat
        let y ← nat
        pure fun low => x ≤ amt low d || y ≤ amt low e
      | t => throw s!"unknown predicate: {t}"
    let answer := match ses.sky.earliest fr len fits with
      | some (t, low) => s!"{t} {showVec low}"
      | none => "-"
    pure (ses, answer)
  -- Hospitality scalar checks (Purr.Hospitality).
  | "hospitality-pick" =>
    let short ← nat
    let gs ← many (do
      let id ← nat
      let num ← nat
      let leaving ← flag
      let amount ← nat
      pure ({ id, number := num, leaving, amount } : Purr.Hospitality.GuestEntry))
    let chosen := Purr.Hospitality.pickPrefix short gs
    let extra := Purr.Hospitality.sumAmount chosen - short
    let pruned := Purr.Hospitality.pruneRedundant extra chosen.reverse
    pure (ses, s!"{Purr.Hospitality.sumAmount chosen} {Purr.Hospitality.sumAmount pruned} {list (fun g => toString g.id) pruned}")
  | "hospitality-cap" =>
    let wall ← signedMs
    let latest ← signedMs
    let minimum ← signedMs
    let grace ← signedMs
    let now ← signedMs
    let (grant, endTime) := Purr.Hospitality.cappedGrant wall latest minimum grace now
    pure (ses, s!"{grant} {endTime}")
  -- Reservation & Openings table checks (Purr.Reservations).
  | "reservations-open" =>
    let target ← signedMs
    let entries ← many (opt signedMs)
    let openNow := Purr.Reservations.isOpenAt (Purr.Reservations.maxList entries) target
    let filtered := entries.filter (fun e => Purr.Reservations.isOpenAt e target)
    pure (ses, s!"{if openNow then 1 else 0} {filtered.length}")
  | "reservations-stay" =>
    let atTime ← signedMs
    let limit ← signedMs
    let hasOwn ← flag
    if hasOwn then
      let start ← signedMs
      let stop ← signedMs
      if h : start < stop then
        let r : Purr.Reservations.Interval := ⟨start, stop, h⟩
        pure (ses, toString (Purr.Reservations.stayUntil atTime limit (some r)))
      else
        throw "invalid interval"
    else
      pure (ses, toString (Purr.Reservations.stayUntil atTime limit none))
  | "reservations-periodic" =>
    let start ← signedMs
    let stop ← signedMs
    let every ← signedMs
    let k ← signedMs
    if h : start < stop then
      let base : Purr.Reservations.Interval := ⟨start, stop, h⟩
      let a := Purr.Reservations.occ base every k
      let b := Purr.Reservations.occ base every (k + 1)
      pure (ses, if Purr.Reservations.overlaps a b then "1" else "0")
    else
      throw "invalid interval"
  | t => throw s!"unknown command: {t}"
where
  showSky (k : Sky) : String := s!"{k.segments} {showVec k.current}"

partial def serve (stdin stdout : IO.FS.Stream) (ses : Session) : IO Unit := do
  let line ← stdin.getLine
  if line.isEmpty then return
  let tokens := ((line.splitOn " ").map fun s => s.trimAscii.toString).filter fun s => s != ""
  -- One line in, one line out, also for a line that cannot be read.
  let (ses, answer) := match (command ses).run tokens with
    | .error e => (ses, s!"error: {e}")
    | .ok ((next, answer), []) => (next, answer)
    | .ok (_, rest) => (ses, s!"error: {rest.length} tokens left over")
  stdout.putStrLn answer
  stdout.flush
  serve stdin stdout ses

def main : IO Unit := do
  serve (← IO.getStdin) (← IO.getStdout) {}
