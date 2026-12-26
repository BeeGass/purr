import PurrProofs.Sched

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

def command (ses : Session) : Parse (Session × String) := do
  match ← tok with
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
