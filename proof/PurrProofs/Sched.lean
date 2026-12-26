import PurrProofs.Shape

/-!
# The scheduler

Model of `crates/core/src/sched.rs`, `sched/pass.rs` and `sched/queue.rs`, function by function: the
queue, the pass (`run`, `begin_pass`, `consider`, `start`, the shortcuts) and the
operations the controller uses between passes.

Differences from the Rust code, none of which change a decision:

* The ids of the cores a job gets are not kept, only their number.
* `failed_in[shape] == pass number` is the list `failedIn`, emptied by each new pass.
* The index of jobs by end (`by_end`) is read off `held`.
* The counters are left out except `remembered`.
* Jobs of `Spare` partitions (guests), lending, and the locality of devices and cores are left
  out. Without them the code decides as modelled here.
* The shapes a request comes to are worked out anew each time, not cached.

The comparison of shapes is a parameter, `hard`; the code's is `atLeastAsHard`.
-/

namespace Purr

/-! ## The queue -/

/-- `Rank`: higher tier first, then higher priority, then lower job id. -/
structure Rank where
  hi : Nat
  job : Nat
  deriving DecidableEq, Repr, Inhabited

def Rank.new (tier priority job : Nat) : Rank :=
  ⟨(65535 - tier) * 4294967296 + (U32 - priority), job⟩

def Rank.le (a b : Rank) : Bool := decide (a.hi < b.hi) || (a.hi == b.hi && decide (a.job ≤ b.job))

/-- One job in one partition. -/
structure Entry where
  rank : Rank
  job : Nat
  shape : Nat
  /-- Job id of the array if the array limits how many tasks run at once. -/
  throttle : Option Nat
  /-- Last reason reported for the job. -/
  reason : Reason
  /-- Removed; positions are kept until `compact`. -/
  dead : Bool
  deriving DecidableEq, Repr, Inhabited

/-- Where an entry of this rank goes: after all that are not behind it. -/
def insertPos (q : List Entry) (r : Rank) : Nat := (q.takeWhile fun e => e.rank.le r).length

/-- `Queue::remove`: marks the first live entry of this rank. -/
def removeRank (q : List Entry) (r : Rank) : List Entry :=
  match q.findIdx? fun e => e.rank == r && !e.dead with
  | some i => q.modify i fun e => { e with dead := true }
  | none => q

/-- `Queue::compact`: drops removed entries if they are worth the work. -/
def compact (q : List Entry) : List Entry :=
  let dead := (q.filter (·.dead)).length
  if dead > 32 ∧ dead * 4 > q.length then q.filter (!·.dead) else q

/-! ## The state -/

/-- A node's scheduling state. -/
structure NodeState where
  node : Node
  usable : Bool
  /-- Running jobs only, each until its expected end. -/
  base : Sky
  /-- Running jobs plus this pass's plans, if there are any on the node. -/
  plan : Option Sky
  deriving Repr, Inhabited

/-- `Node::sky`: the skyline to schedule against. -/
def NodeState.sky (n : NodeState) : Sky := n.plan.getD n.base

/-- `Node::start`. The base skyline is moved up to `now` first, so that its first segment says
what is free now. -/
def NodeState.start (n : NodeState) (now ends : Nat) (amount : Vec) : NodeState :=
  { n with base := (n.base.advance now).take now ends amount,
           plan := n.plan.map (·.take now ends amount) }

/-- `Node::reserve`. -/
def NodeState.reserve (n : NodeState) (a b : Nat) (amount : Vec) : NodeState :=
  { n with plan := some (n.sky.take a b amount) }

/-- `Node::reset_plan`. -/
def NodeState.reset (n : NodeState) (now : Nat) : NodeState :=
  { n with plan := none, base := n.base.advance now }

/-- A job that holds resources. -/
structure Held where
  job : Nat
  /-- When its resources are expected back. -/
  ends : Nat
  /-- What it holds on each of its nodes. -/
  nodes : List (Nat × Vec)
  throttle : Option Nat
  deriving Repr, Inhabited

/-- `Pass`: the state of the current pass, kept so that the next one can continue it. -/
structure Pass where
  /-- False if resources were freed or the queue changed before `next`. -/
  valid : Bool
  /-- Next queue position to look at. -/
  next : Nat
  plans : Nat
  /-- Shapes that could not start in this pass. -/
  failedIn : List Nat
  /-- Shapes kept for comparison. -/
  failed : List Nat
  /-- Planned starts. -/
  starts : List (Nat × Nat)
  /-- Partitions that already have a job waiting for resources. -/
  blockedParts : List Nat
  deriving Repr, Inhabited

/-- A pass that has looked at nothing. -/
def Pass.fresh : Pass := ⟨true, 0, 0, [], [], [], []⟩

structure Sched where
  nodes : List NodeState
  parts : List (Option Partition)
  selectMemory : Bool
  reserveDepth : Nat
  shapes : List Shape
  queue : List Entry
  /-- Queue ranks of each queued job, one for each of its partitions. -/
  ranks : List (Nat × List Rank)
  held : List Held
  /-- Arrays with a limit: id, running tasks, limit. -/
  throttles : List (Nat × Nat × Nat)
  pass : Pass
  /-- Compare shapes only if they have more candidate nodes than this. -/
  compareAbove : Nat
  /-- How long a job may run past its limit; part of how long it is expected to hold things. -/
  grace : Nat
  /-- Look at every job afresh instead of taking shortcuts. -/
  plain : Bool
  /-- The most free cores and the most free memory of any node in service when the pass
  began. -/
  room : Nat × Nat
  remembered : Nat
  deriving Repr, Inhabited

/-- What placement sees. -/
def Sched.view (s : Sched) : View := s.nodes.map fun n => ⟨n.node, n.usable, n.sky⟩

/-- `Scheduler::new`: nothing running or queued. A node without a configuration has no
room and is out of service. -/
def Sched.new (nodes : List (Option NodeConfig × Bool)) (parts : List (Option Partition))
    (selectCore selectMemory : Bool) (depth : Nat) (gres : String → Option Nat) (now : Nat) :
    Sched :=
  { nodes := nodes.map fun p =>
      let node := Node.ofConfig (p.1.getD ⟨0, 1, 0, [], [], 1⟩) selectCore gres
      ⟨node, p.2 && p.1.isSome, Sky.new now node.cap, none⟩
    parts, selectMemory, reserveDepth := max depth 1, shapes := [], queue := [], ranks := []
    held := [], throttles := [], pass := { Pass.fresh with valid := false }
    compareAbove := 8, grace := 0, plain := false, room := (0, 0), remembered := 0 }

/-! ## Between passes -/

def Sched.intern (s : Sched) (sh : Shape) : Sched × Nat :=
  match s.shapes.findIdx? (· == sh) with
  | some i => (s, i)
  | none => ({ s with shapes := s.shapes ++ [sh] }, s.shapes.length)

/-- `Scheduler::shape`. -/
def Sched.shapeFor (s : Sched) (part : Nat) (res : Request) (limit : Nat) (oneClient : Bool)
    (gres nodeName : String → Option Nat) : Except Impossible Shape :=
  shapeOf s.view s.parts s.selectMemory part res limit s.grace oneClient gres nodeName

/-- The loop of `enqueue` for one partition. -/
def Sched.enqueueIn (job priority : Nat) (res : Request) (limit : Nat) (oneClient : Bool)
    (throttle : Option (Nat × Nat)) (gres nodeName : String → Option Nat)
    (p : Sched × List Rank) (part : Nat) : Sched × List Rank :=
  match p.1.shapeFor part res limit oneClient gres nodeName with
  | .error _ => p
  | .ok sh =>
    let tier := ((p.1.parts.getD part none).map (·.priorityTier)).getD 1
    let q := p.1.intern sh
    let rank := Rank.new tier priority job
    let at_ := insertPos q.1.queue rank
    let entry : Entry := ⟨rank, job, q.2, throttle.map (·.1), .none, false⟩
    let s := { q.1 with queue := q.1.queue.insertIdx at_ entry }
    let s := if at_ < s.pass.next then { s with pass := { s.pass with valid := false } } else s
    (s, p.2 ++ [rank])

/-- What `enqueue` notes about the array of a job. -/
def Sched.limitArray (s : Sched) : Option (Nat × Nat) → Sched
  | some (a, m) =>
    if s.throttles.any (·.1 == a) then
      { s with throttles := s.throttles.map fun t => if t.1 == a then (t.1, t.2.1, m) else t }
    else { s with throttles := s.throttles ++ [(a, 0, m)] }
  | none => s

/-- `enqueue`: adds an eligible job. -/
def Sched.enqueue (s : Sched) (job priority : Nat) (parts : List Nat) (res : Request) (limit : Nat)
    (oneClient : Bool) (throttle : Option (Nat × Nat)) (gres nodeName : String → Option Nat) :
    Sched :=
  let s := s.limitArray throttle
  let r := parts.foldl (Sched.enqueueIn job priority res limit oneClient throttle gres nodeName) (s, [])
  { r.1 with ranks := r.1.ranks.filter (·.1 != job) ++ [(job, r.2)] }

/-- One turn of the loop of `dequeue`: removes one entry of the job, and voids the pass if
a plan of the job was behind it or another job is now the first to wait for resources. -/
def Sched.dequeueStep (job : Nat) (s : Sched) (rank : Rank) : Sched :=
  match s.queue.findIdx? fun e => e.rank == rank && !e.dead with
  | none => s
  | some slot =>
    let first := (s.queue[slot]?.map (·.reason)) == some .resources
    let s := { s with queue := s.queue.modify slot fun e => { e with dead := true } }
    if slot < s.pass.next && (s.pass.starts.any (·.1 == job) || first) then
      { s with pass := { s.pass with valid := false } }
    else s

/-- `dequeue`. -/
def Sched.dequeue (s : Sched) (job : Nat) : Sched × Bool :=
  match s.ranks.find? (·.1 == job) with
  | none => (s, false)
  | some (_, ranks) =>
    let s := { s with ranks := s.ranks.filter (·.1 != job) }
    (ranks.foldl (Sched.dequeueStep job) s, true)

/-- `set_throttle`. -/
def Sched.setThrottle (s : Sched) (array limit : Nat) : Sched :=
  if s.throttles.any (·.1 == array) then
    { s with
      throttles := s.throttles.map fun t => if t.1 == array then (t.1, t.2.1, limit) else t
      pass := { s.pass with valid := false } }
  else s

/-- `track`. -/
def Sched.track (s : Sched) (job : Nat) (nodes : List (Nat × Vec)) (ends : Nat)
    (throttle : Option (Nat × Nat)) : Sched :=
  let throttles := match throttle with
    | some (a, m) =>
      if s.throttles.any (·.1 == a) then
        s.throttles.map fun t => if t.1 == a then (t.1, t.2.1 + 1, t.2.2) else t
      else s.throttles ++ [(a, 1, m)]
    | none => s.throttles
  { s with
    throttles
    held := s.held.filter (·.job != job) ++ [⟨job, ends, nodes, throttle.map (·.1)⟩] }

/-- One turn of the loop of `hold`. -/
def holdStep (now ends : Nat) (p : Sched × List (Nat × Vec)) (a : NodeAlloc) :
    Sched × List (Nat × Vec) :=
  match p.1.nodes[a.node]? with
  | none => p
  | some n =>
    let amount := n.node.amountOf a
    ({ p.1 with nodes := p.1.nodes.modify a.node (·.start now ends amount) },
      p.2 ++ [(a.node, amount)])

/-- `hold`: records what a job holds, while rebuilding after a restart. -/
def Sched.hold (s : Sched) (job : Nat) (alloc : List NodeAlloc) (now ends : Nat)
    (throttle : Option (Nat × Nat)) : Sched :=
  let r := alloc.foldl (holdStep now ends) (s, [])
  r.1.track job r.2 ends throttle

/-- `free_node`: returns what a job holds on one node. -/
def Sched.freeNode (s : Sched) (job node now : Nat) : Sched :=
  match s.held.find? (·.job == job) with
  | none => s
  | some h =>
    let found := h.nodes.find? (·.1 == node)
    let s := match found with
      | some p =>
        { s with
          nodes := s.nodes.modify node fun n => { n with base := n.base.give now h.ends p.2 }
          pass := { s.pass with valid := false } }
      | none => s
    let rest := h.nodes.eraseP (·.1 == node)
    if rest.isEmpty then
      { s with
        held := s.held.filter (·.job != job)
        throttles := match h.throttle with
          | some a => s.throttles.map fun t => if t.1 == a then (t.1, t.2.1 - 1, t.2.2) else t
          | none => s.throttles }
    else
      { s with held := s.held.map fun x => if x.job == job then { x with nodes := rest } else x }

/-- What `set_end` does on one node. -/
def NodeState.moveEnd (n : NodeState) (now old ends : Nat) (amount : Vec) : NodeState :=
  { n with base :=
      if ends > old then n.base.take (max old now) ends amount
      else n.base.give (max ends now) old amount }

/-- `set_end`: changes when a running job is expected to end. -/
def Sched.setEnd (s : Sched) (job now ends : Nat) : Sched :=
  match s.held.find? (·.job == job) with
  | none => s
  | some h =>
    if h.ends = ends then s
    else
      { s with
        nodes := h.nodes.foldl (fun ns p => ns.modify p.1 (·.moveEnd now h.ends ends p.2)) s.nodes
        held := s.held.map fun x => if x.job == job then { x with ends := ends } else x
        pass := { s.pass with valid := false } }

/-- `set_usable`. -/
def Sched.setUsable (s : Sched) (node : Nat) (usable : Bool) : Sched :=
  match s.nodes[node]? with
  | none => s
  | some n =>
    if n.usable = usable then s
    else
      { s with
        nodes := s.nodes.modify node fun n => { n with usable }
        pass := { s.pass with valid := false } }

/-! ## The pass -/

/-- A decision to start a job. -/
structure Start where
  job : Nat
  part : Nat
  places : Places
  deriving Repr, Inhabited

/-- What a pass says about one queue entry. -/
inductive Answer where
  | started (s : Start)
  | waits (reason : Reason)
  deriving Repr, Inhabited

/-- The jobs past their expected end, in the order of `by_end`. -/
def Sched.overdue (s : Sched) (now : Nat) : List Held :=
  (s.held.filter fun h => decide (h.ends ≤ now)).mergeSort fun a b =>
    decide (a.ends < b.ends) || (a.ends == b.ends && decide (a.job ≤ b.job))

/-- The most free cores and the most free memory on any node in service, as far as the first
segments of the skylines say. -/
def roomOf (nodes : List NodeState) : Nat × Nat :=
  (nodes.filter (·.usable)).foldl
    (fun r n => (max r.1 (amt n.base.current CORES), max r.2 (amt n.base.current MEM))) (0, 0)

/-- `begin_pass`. Jobs past their limit are expected back one instant from now. -/
def Sched.beginPass (s : Sched) (now : Nat) : Sched :=
  let s := (s.overdue now).foldl (fun s h => s.setEnd h.job now (plus now 1)) s
  let nodes := s.nodes.map (·.reset now)
  { s with nodes, room := roomOf nodes, queue := compact s.queue, pass := Pass.fresh }

def Sched.throttled (s : Sched) (e : Entry) : Bool :=
  match e.throttle with
  | none => false
  | some a =>
    match s.throttles.find? (·.1 == a) with
    | some t => decide (t.2.2 ≤ t.2.1)
    | none => false

/-- The first blocked job of a partition waits for resources, the others for their turn. One
that could not start on empty nodes either waits for nodes. -/
def Sched.waitingReason (s : Sched) (sh : Shape) : Sched × Reason :=
  if !withinReach s.view sh then (s, .reqNodeNotAvail)
  else if s.pass.blockedParts.contains sh.part then (s, .priority)
  else
    ({ s with pass := { s.pass with blockedParts := sh.part :: s.pass.blockedParts } }, .resources)

/-- `known_to_fail`. -/
def Sched.knownToFail (hard : Shape → Shape → Bool) (s : Sched) (id : Nat) : Sched × Bool :=
  if s.pass.failedIn.contains id then (s, true)
  else
    let sh := s.shapes.getD id default
    if sh.candidates.length ≤ s.compareAbove then (s, false)
    else
      let known := s.pass.failed.any fun f => hard sh (s.shapes.getD f default)
      (if known then { s with pass := { s.pass with failedIn := id :: s.pass.failedIn } } else s,
        known)

/-- `remember_failure`. -/
def Sched.remember (s : Sched) (id : Nat) (sh : Shape) : Sched :=
  { s with
    pass := { s.pass with
      failedIn := id :: s.pass.failedIn
      failed :=
        if decide (s.pass.failed.length < 24) && sh.isSingle then s.pass.failed ++ [id]
        else s.pass.failed } }

/-- The planning half of `consider`: reserves from `a` on. -/
def Sched.reserve (s : Sched) (job a b : Nat) (places : Places) : Sched :=
  { s with
    nodes := places.foldl (fun ns (p : Nat × Demand) => ns.modify p.1 fun n => n.reserve a b p.2.amount) s.nodes
    pass := { s.pass with plans := s.pass.plans + 1, starts := s.pass.starts ++ [(job, a)] } }

/-- `start`. -/
def Sched.start (s : Sched) (e : Entry) (sh : Shape) (places : Places) (now : Nat) : Sched × Start :=
  let ends := plus now sh.limit
  -- A plan made for the job under another of its partitions would go on holding that place.
  let s : Sched := { s with
    pass := { s.pass with valid := s.pass.valid && !s.pass.starts.any (·.1 == e.job) } }
  let s : Sched := { s with
    nodes := places.foldl (fun ns (p : Nat × Demand) => ns.modify p.1 fun n => n.start now ends p.2.amount) s.nodes }
  let throttle := e.throttle.bind fun a =>
    (s.throttles.find? (·.1 == a)).map fun t => (a, t.2.2)
  let s : Sched := s.track e.job (places.map fun p => (p.1, p.2.amount)) ends throttle
  let ranks := ((s.ranks.find? (·.1 == e.job)).map (·.2)).getD []
  ({ s with ranks := s.ranks.filter (·.1 != e.job), queue := ranks.foldl removeRank s.queue },
    ⟨e.job, sh.part, places⟩)

/-- `waiting_reason`, as the answer about an entry. -/
def Sched.wait (s : Sched) (sh : Shape) : Sched × Answer :=
  let w := s.waitingReason sh
  (w.1, .waits w.2)

/-- Plans a job at its earliest start, if it has one. -/
def Sched.planFor (s : Sched) (job : Nat) (sh : Shape) (now : Nat) : Sched :=
  match earliest s.view sh now with
  | some (at_, places) => s.reserve job at_ (plus at_ sh.limit) places
  | none => s

/-- The most hardware threads in a core of any node. -/
def Sched.threadsMost (s : Sched) : Nat := s.nodes.foldl (fun m n => max m n.node.threads) 1

/-- `beyond_room`: an owner of this shape asks more of each node than any node has free. -/
def Sched.beyondRoom (s : Sched) (sh : Shape) : Bool :=
  let least := sh.least s.threadsMost
  decide (s.room.1 < least.1) || decide (s.room.2 < least.2)

/-- Where a job could start at once, if the pass looks. It does not if the shape is already
known not to fit, or asks for more than any node has free. -/
def Sched.found (s : Sched) (sh : Shape) (now : Nat) (hopeless : Bool) : Option Places :=
  if hopeless || (!s.plain && s.beyondRoom sh) then none
  else place s.view sh now (plus now sh.limit)

theorem Sched.found_some {s : Sched} {sh : Shape} {now : Nat} {hopeless : Bool} {P : Places}
    (h : s.found sh now hopeless = some P) :
    place s.view sh now (plus now sh.limit) = some P := by
  unfold Sched.found at h
  split at h
  · cases h
  · exact h

/-- The second half of `consider`: starts the job, or remembers that its shape did not
fit and perhaps plans it. `hopeless` says that the shape is already known not to fit. -/
def Sched.settle (s : Sched) (e : Entry) (sh : Shape) (now : Nat) (mayPlan hopeless : Bool) :
    Sched × Answer :=
  if hopeless && !mayPlan then { s with remembered := s.remembered + 1 }.wait sh
  else
    match s.found sh now hopeless with
    | some places =>
      let r := s.start e sh places now
      (r.1, .started r.2)
    | none =>
      let s := if hopeless then s else s.remember e.shape sh
      (if mayPlan then s.planFor e.job sh now else s).wait sh

/-- `consider`: starts or plans one queued job, or says why it waits. -/
def Sched.consider (hard : Shape → Shape → Bool) (s : Sched) (e : Entry) (now : Nat) :
    Sched × Answer :=
  let sh := s.shapes.getD e.shape default
  match sh.blocked with
  | some r => (s, .waits r)
  | none =>
    if s.throttled e then (s, .waits .arrayTaskLimit)
    else
      let k := if s.plain then (s, false) else s.knownToFail hard e.shape
      k.1.settle e sh now (decide (s.pass.plans < s.reserveDepth)) k.2

/-- The results of a pass: jobs started, and changed reasons. -/
structure Report where
  starts : List Start
  waiting : List (Nat × Reason)
  deriving Repr, Inhabited

/-- One turn of the loop of `run`: looks at the next queue position. -/
def Sched.visit (hard : Shape → Shape → Bool) (now : Nat) (s : Sched) (r : Report) :
    Sched × Report :=
  let slot := s.pass.next
  let s := { s with pass := { s.pass with next := slot + 1 } }
  match s.queue[slot]? with
  | none => (s, r)
  | some e =>
    if e.dead then (s, r)
    else
      let c := s.consider hard e now
      match c.2 with
      | .started start => (c.1, { r with starts := r.starts ++ [start] })
      | .waits reason =>
        if e.reason = reason then (c.1, r)
        else
          ({ c.1 with queue := c.1.queue.modify slot fun x => { x with reason } },
            { r with waiting := r.waiting ++ [(e.job, reason)] })

/-- The loop of `run`, which stops if the pass gives itself up. `fuel` is the number of queue
positions left. -/
def Sched.walk (hard : Shape → Shape → Bool) (now maxStarts : Nat) :
    Nat → Sched → Report → Sched × Report
  | 0, s, r => (s, r)
  | fuel + 1, s, r =>
    if s.pass.valid = true ∧ s.pass.next < s.queue.length ∧ r.starts.length < maxStarts then
      let p := s.visit hard now r
      Sched.walk hard now maxStarts fuel p.1 p.2
    else (s, r)

/-- `run`: a new pass if something was freed or a job is past its limit, else the last
pass continued. -/
def Sched.run (hard : Shape → Shape → Bool) (s : Sched) (now maxStarts : Nat) : Sched × Report :=
  let s := if !s.pass.valid || s.held.any (fun h => decide (h.ends ≤ now)) then s.beginPass now else s
  Sched.walk hard now maxStarts (s.queue.length - s.pass.next) s ⟨[], []⟩

/-- `is_stale`. -/
def Sched.isStale (s : Sched) : Bool := !s.pass.valid || decide (s.pass.next < s.queue.length)

/-- `estimate`: when and where a request would start if it were queued now. -/
def Sched.estimate (s : Sched) (part : Nat) (res : Request) (limit : Nat) (oneClient : Bool)
    (gres nodeName : String → Option Nat) (now : Nat) : Option (Nat × List Nat × Nat) :=
  match s.shapeFor part res limit oneClient gres nodeName with
  | .error _ => none
  | .ok sh =>
    if sh.blocked.isSome then none
    else
      (earliest s.view sh now).map fun r =>
        (r.1, r.2.map (·.1),
          (r.2.map fun p => amt p.2.amount CORES * ((s.nodes[p.1]?.map (·.node.threads)).getD 0)).sum)

end Purr
