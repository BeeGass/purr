import PurrProofs.PlaceLaws

/-!
# Shapes

Model of `Scheduler::shape`, `shape_gres` and `check_possible` in
`crates/core/src/sched/request.rs`, and of `at_least_as_hard_as` in `shape.rs`.

* `hardSound_atLeastAsHard`: if a shape that `at_least_as_hard_as` counts as at
  least as hard has a valid start at `s`, so has the other. So a failure may be
  carried over to it.
* `shape_ok`: a shape the model accepts is what placement assumes it to be.

The soundness rests on two things in the code: the candidates of a one-node
shape hold all of its tasks when empty, and every job holds at least one core,
so that a node with all cores free has everything free.

Sizes are `Nat`; Rust works in `u32`, saturating where it says so.
-/

namespace Purr

/-- `MemReq`, in MB. -/
inductive MemReq where
  | perNode (mb : Nat)
  | perCpu (mb : Nat)
  | perGpu (mb : Nat)
  | wholeNode
  deriving DecidableEq, Repr, Inhabited

/-- What a generic resource count applies to in a request. -/
inductive ReqPer where
  | node
  | task
  | job
  deriving DecidableEq, Repr, Inhabited

structure GresReq where
  kind : String
  model : Option String
  count : Nat
  per : ReqPer
  deriving DecidableEq, Repr, Inhabited

/-- `Resources`, without the constraint, which the scheduler does not read. -/
structure Request where
  minNodes : Nat
  maxNodes : Option Nat
  ntasks : Option Nat
  ntasksPerNode : Option Nat
  cpusPerTask : Option Nat
  oneThread : Bool
  mem : Option MemReq
  gres : List GresReq
  exclusive : Bool
  nodelist : List String
  exclude : List String
  deriving Repr, Inhabited

/-- The parts of a partition the scheduler reads. -/
structure Partition where
  nodes : List Nat
  starts : Bool
  downReason : Reason
  maxTime : Nat
  minNodes : Nat
  maxNodes : Option Nat
  exclusive : Bool
  defMem : Option MemReq
  /-- `MaxMemPerCPU` or `MaxMemPerNode`. -/
  maxMem : Option MemReq
  priorityTier : Nat
  deriving Repr, Inhabited

/-- `Impossible`, without the messages. -/
inductive Impossible where
  | nodes
  | memory
  | gres
  | nodeName
  deriving DecidableEq, Repr, Inhabited

/-- `Vec::dedup` after sorting. -/
def dedupSorted : List Nat → List Nat
  | [] => []
  | x :: xs =>
    match dedupSorted xs with
    | [] => [x]
    | y :: ys => if x = y then y :: ys else x :: y :: ys

/-- The named nodes, or the first name that is not one. -/
def lookupNodes (nodeName : String → Option Nat) (list : List String) :
    Except Impossible (List Nat) :=
  list.mapM fun n => match nodeName n with
    | some i => Except.ok i
    | none => Except.error Impossible.nodeName

/-- The indices of the named nodes, sorted, each once. -/
def nodeSet (nodeName : String → Option Nat) (list : List String) : Except Impossible (List Nat) :=
  (lookupNodes nodeName list).map fun (out : List Nat) =>
    dedupSorted (out.mergeSort fun a b => decide (a ≤ b))

/-- How a count applies: job-wide counts are divided over a fixed number of nodes. -/
def perCount (minNodes maxNodes : Nat) (g : GresReq) : Except Impossible (Nat × Per) :=
  match g.per with
  | .job =>
    if maxNodes > 1 then
      if minNodes ≠ maxNodes ∨ g.count % minNodes ≠ 0 then .error .gres
      else .ok (g.count / minNodes, .node)
    else .ok (g.count, .node)
  | .node => .ok (g.count, .node)
  | .task => .ok (g.count, .task)

/-- One turn of the loop of `shape_gres`: requests of one kind must name different
models, and no node may have a device that is one and shared as the other. -/
def gresStep (v : View) (minNodes maxNodes : Nat) (gres : String → Option Nat)
    (out : List ShapeGres) (g : GresReq) : Except Impossible (List ShapeGres) :=
  match gres g.kind, perCount minNodes maxNodes g with
  | none, _ => .error .gres
  | _, .error e => .error e
  | some kind, .ok (count, per) =>
    if out.any fun o =>
        (o.kind == kind && (o.model.isNone || g.model.isNone || o.model == g.model))
          || (v.any fun n => n.node.isSharedAs kind o.kind) then
      .error .gres
    else .ok (out ++ [{ kind, model := g.model, count, per, isGpu := g.kind == "gpu" }])

/-- `shape_gres`. -/
def shapeGres (v : View) (res : Request) (minNodes maxNodes : Nat) (gres : String → Option Nat) :
    Except Impossible (List ShapeGres) :=
  ((res.gres.filter fun g => decide (g.count > 0)).foldlM (gresStep v minNodes maxNodes gres) []).map
    fun (out : List ShapeGres) => out.mergeSort fun a b =>
      decide (a.kind < b.kind) || (a.kind == b.kind && (compare a.model b.model != .gt))

/-- How many tasks each candidate could take if it was empty. -/
def wholeRooms (v : View) (sh : Shape) : List (Nat × Nat) :=
  sh.candidates.filterMap fun i => v[i]?.map fun n =>
    (i, n.node.maxTasks sh (min sh.nodeTasks sh.tasks) n.node.cap)

/-- `check_possible`: the shape against empty nodes. If they will do, the most tasks that any
of them has room for. -/
def checkPossible (v : View) (sh : Shape) (inPrinciple : List Nat) : Except Impossible Nat :=
  if (choose v sh (wholeRooms v sh)).isSome then
    .ok (((wholeRooms v sh).map Prod.snd).foldl max 0)
  else
    let nodes := inPrinciple.filterMap fun i => v[i]?.map (·.node)
    if sh.candidates.isEmpty then
      let cpus := (nodes.map fun n => amt n.cap CORES * n.threads).foldl max 0
      if sh.cpusPerTask > cpus then .error .nodes
      else if nodes.any fun n => n.couldHold { sh with mem := .none } then .error .memory
      else if nodes.any fun n => n.couldHold { sh with gres := [] } then .error .gres
      else .error .nodes
    else .error .nodes

/-- `is_within_reach`: the nodes in service could run a job of this shape if they were empty.
The code stops as soon as the first nodes will do. -/
def withinReach (v : View) (sh : Shape) : Bool :=
  let whole := sh.candidates.filterMap fun i => v[i]?.bind fun n =>
    if n.usable then some (i, n.node.maxTasks sh (min sh.nodeTasks sh.tasks) n.node.cap)
    else none
  (choose v sh whole).isSome

/-- `ShapeMem` of a request. -/
def shapeMem (selectMemory : Bool) (mem : Option MemReq) : ShapeMem :=
  if !selectMemory then .none
  else match mem with
    | none => .whole
    | some .wholeNode => .whole
    | some (.perNode m) => .perNode (min m U32)
    | some (.perCpu m) => .perCpu (min m U32)
    | some (.perGpu m) => .perGpu (min m U32)

/-- What the partition's memory limit makes of a demand: the demand, the CPUs for each
task and the most memory on a node. More CPUs make up for more memory than one may
have. -/
def applyMaxMem (maxMem : Option MemReq) (mem : ShapeMem) (cpusPerTask tasks minNodes
    perNodeTasks : Nat) : ShapeMem × Nat × Nat :=
  match maxMem with
  | some (.perCpu most) =>
    let most := max (min most U32) 1
    match mem with
    | .perCpu m =>
      if most < m then
        let task := satMul m cpusPerTask
        let cpus := divCeil task most
        (.perCpu (divCeil task cpus), cpus, U32)
      else (mem, cpusPerTask, U32)
    | .perNode m =>
      let here := min (divCeil tasks minNodes) perNodeTasks
      (mem, max cpusPerTask (divCeil (divCeil m most) here), U32)
    | _ => (mem, cpusPerTask, U32)
  | some (.perNode most) => (mem, cpusPerTask, min most U32)
  | _ => (mem, cpusPerTask, U32)

/-- True if the demand is more memory on a node than the partition allows. -/
def tooMuchMemory (mem : ShapeMem) (memMost : Nat) : Bool :=
  match mem with
  | .perNode m => decide (memMost < m)
  | _ => false

/-- The shape of a request before its candidates are known. A limit is at least one
instant, and a job is expected to hold its resources for the grace time longer. -/
def rawShape (v : View) (p : Partition) (selectMemory : Bool) (part : Nat) (res : Request)
    (limit grace : Nat) (oneClient : Bool) (required : List Nat) (gresList : String → Option Nat) :
    Except Impossible Shape := do
  let minNodes := max (max res.minNodes 1) required.length
  let perNodeTasks := max (res.ntasksPerNode.getD U32) 1
  let tasks := match res.ntasks, res.ntasksPerNode with
    | some n, _ => max n 1
    | none, some per => satMul (max per 1) minNodes
    | none, none => minNodes
  let minNodes' := if tasks < minNodes ∧ oneClient = true then max tasks required.length else minNodes
  let tasks' := max tasks minNodes'
  let maxNodes := min (max (res.maxNodes.getD U32) minNodes') tasks'
  let m := applyMaxMem p.maxMem (shapeMem selectMemory (res.mem.or p.defMem))
    (max (res.cpusPerTask.getD 1) 1) tasks' minNodes' perNodeTasks
  let mem := m.1
  let memMost := m.2.2
  let gres ← shapeGres v res minNodes' maxNodes gresList
  let blocked :=
    if !p.starts then some p.downReason
    else if tooMuchMemory mem memMost then some .maxMemPerLimit
    else if limit > p.maxTime then some .partitionTimeLimit
    else if (p.maxNodes.any fun m => decide (minNodes' > m)) || decide (maxNodes < p.minNodes) then
      some .partitionNodeLimit
    else none
  .ok {
    part, candidates := [], required, minNodes := minNodes'
    maxNodes := min maxNodes (max (p.maxNodes.getD U32) minNodes')
    tasks := tasks', nodeTasks := perNodeTasks, cpusPerTask := m.2.1
    oneThread := res.oneThread, mem
    -- A limit that may be raised is no reason to refuse a job for ever.
    memMost := if blocked = some .maxMemPerLimit then U32 else memMost
    gres, exclusive := res.exclusive || p.exclusive
    limit := plus (max limit 1) grace, blocked }

/-- Whether node `i` could serve the shape when empty. -/
def couldHoldAt (v : View) (sh : Shape) (i : Nat) : Bool :=
  match v[i]? with
  | some n => n.node.couldHold sh
  | none => false

/-- `shape`: everything about a job in a partition that decides where and when it can
run, or why it never can. -/
def shapeOf (v : View) (parts : List (Option Partition)) (selectMemory : Bool) (part : Nat)
    (res : Request) (limit grace : Nat) (oneClient : Bool) (gres nodeName : String → Option Nat) :
    Except Impossible Shape :=
  match parts.getD part none with
  | none => .error .nodes
  | some p => do
    let required ← nodeSet nodeName res.nodelist
    let excluded ← nodeSet nodeName res.exclude
    if required.any fun i => !p.nodes.contains i then .error .nodeName
    else
      let raw ← rawShape v p selectMemory part res limit grace oneClient required gres
      let inPrinciple := p.nodes.filter fun i => !excluded.contains i
      let candidates := inPrinciple.filter (couldHoldAt v raw)
      let sh := { raw with candidates }
      let most ← checkPossible v sh inPrinciple
      .ok { sh with nodeTasks := min sh.nodeTasks most }

/-! ## At least as hard -/

/-- `needs_all_that`: room for `self` is room for `other`, for jobs that share nodes. -/
def needsAllThat (self other : Shape) : Bool :=
  self.oneThread == other.oneThread
    && self.memMost == other.memMost
    && decide (other.tasks * other.cpusPerTask ≤ self.tasks * self.cpusPerTask)
    && (match self.mem, other.mem with
      | _, .none => true
      | .whole, _ => true
      | .perNode a, .perNode b => decide (b ≤ a)
      | .perCpu a, .perCpu b => decide (b ≤ a)
      | _, _ => false)
    && (other.gres.all fun o => self.gres.any fun s =>
      s.kind == o.kind && s.per == o.per && (o.per != .task || decide (other.tasks ≤ self.tasks))
        && decide (o.count ≤ s.count) && (o.model.isNone || s.model == o.model))

/-- `Shape::at_least_as_hard_as`. -/
def atLeastAsHard (self other : Shape) : Bool :=
  self.isSingle && other.isSingle && other.blocked.isNone && other.required.isEmpty
    && decide (other.limit ≤ self.limit)
    && (self.exclusive || (!other.exclusive && needsAllThat self other))
    && self.candidates == other.candidates

/-- Every candidate could hold the shape when empty, which is how candidates are chosen. -/
def CandidatesFit (v : View) (sh : Shape) : Prop :=
  ∀ i ∈ sh.candidates, ∀ n, v[i]? = some n → n.node.couldHold sh = true

theorem filter_sublist_of_imp {α : Type} {p q : α → Bool} {l : List α}
    (h : ∀ x ∈ l, p x = true → q x = true) : (l.filter p).Sublist (l.filter q) := by
  induction l with
  | nil => exact List.Sublist.slnil
  | cons a l ih =>
    have tail := ih fun x hx => h x (List.mem_cons_of_mem _ hx)
    cases c : p a
    · rw [List.filter_cons_of_neg (by simp [c])]
      cases d : q a
      · rw [List.filter_cons_of_neg (by simp [d])]; exact tail
      · rw [List.filter_cons_of_pos d]; exact tail.cons _
    · rw [List.filter_cons_of_pos c, List.filter_cons_of_pos (h a (by simp) c)]
      exact tail.cons_cons _

theorem Node.matchingCounts_sublist {n : Node} {kind : Nat} {a b : Option String}
    (h : b = none ∨ a = b) : (n.matchingCounts kind a).Sublist (n.matchingCounts kind b) := by
  rcases h with rfl | rfl
  · unfold Node.matchingCounts
    refine List.Sublist.map _ (filter_sublist_of_imp fun p _ hp => ?_)
    simp only [Bool.and_eq_true, Option.isNone_none, Bool.true_or, and_true] at hp ⊢
    exact hp.1
  · exact List.Sublist.refl _

theorem Node.matching_sublist {n : Node} {kind : Nat} {a b : Option String} {shared : Bool}
    (h : b = none ∨ a = b) : (n.matching kind a shared).Sublist (n.matching kind b shared) := by
  rcases h with rfl | rfl
  · unfold Node.matching
    refine List.Sublist.map _ (filter_sublist_of_imp fun p _ hp => ?_)
    unfold Device.serves at hp ⊢
    simp only [Bool.and_eq_true, Option.isNone_none, Bool.true_or, and_true] at hp ⊢
    exact hp.1
  · exact List.Sublist.refl _

theorem sum_map_sublist {α : Type} {f : α → Nat} {a b : List α} (h : a.Sublist b) :
    (a.map f).sum ≤ (b.map f).sum := by
  induction h with
  | slnil => exact Nat.le_refl _
  | cons x _ ih => simp only [List.map_cons, List.sum_cons]; omega
  | cons_cons x _ ih => simp only [List.map_cons, List.sum_cons]; omega

/-- A request that asks for no more, of no narrower choice, is met where the other is. -/
theorem Node.fitsGres_weaker {n : Node} {low : Vec} {x y : Nat} {s o : ShapeGres}
    (kind : s.kind = o.kind) (model : o.model = none ∨ s.model = o.model)
    (count : perNode o.count o.per y ≤ perNode s.count s.per x) (h : n.fitsGres x low s = true) :
    n.fitsGres y low o = true := by
  unfold Node.fitsGres at h ⊢
  simp only at h ⊢
  split
  · rfl
  rename_i z
  have z' : perNode o.count o.per y ≠ 0 := by simpa using z
  rw [ite_eq_right (by simp only [beq_iff_eq]; omega), kind] at h
  split
  · rename_i counted
    rw [ite_eq_left counted] at h
    simp only [decide_eq_true_eq] at h ⊢
    exact Nat.le_trans count (Nat.le_trans h
      (sum_map_sublist (Node.matchingCounts_sublist model)))
  · rename_i counted
    rw [ite_eq_right counted] at h
    unfold Node.devicesFit at h ⊢
    rw [kind] at h
    split
    · rename_i share
      rw [ite_eq_left share] at h
      obtain ⟨m, hm, room⟩ := List.any_eq_true.mp h
      refine List.any_eq_true.mpr ⟨m, (Node.matching_sublist model).subset hm, ?_⟩
      simp only [decide_eq_true_eq] at room ⊢
      omega
    · rename_i share
      rw [ite_eq_right share] at h
      simp only [decide_eq_true_eq] at h ⊢
      have := ((Node.matching_sublist (n := n) (kind := o.kind) (shared := false) model).filter
        fun m => amt low m.2.1 == m.2.2).length_le
      omega

/-- Sharing the node: where `x` fits, so does `y`, given that `y` fits an empty node. -/
theorem needsAllThat_fits {n : Node} {x y : Shape} (h : needsAllThat x y = true)
    (ex : x.exclusive = false) (ey : y.exclusive = false) (empty : n.fits y y.tasks n.cap = true)
    {low : Vec} (f : n.fits x x.tasks low = true) : n.fits y y.tasks low = true := by
  simp only [needsAllThat, Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at h
  obtain ⟨⟨⟨⟨one, most⟩, cpus⟩, mem⟩, gres⟩ := h
  rw [Node.fits_iff] at f ⊢
  obtain ⟨fc, fm, fg, _⟩ := f
  have cores : n.coresFor y y.tasks ≤ n.coresFor x x.tasks := by
    unfold Node.coresFor
    simp only [ex, ey, one, Bool.false_eq_true, ite_false]
    have d := divCeil_mono n.threads (show satMul y.tasks y.cpusPerTask ≤ satMul x.tasks x.cpusPerTask by
      unfold satMul; omega)
    have s : satMul y.tasks y.cpusPerTask ≤ satMul x.tasks x.cpusPerTask := by unfold satMul; omega
    split <;> omega
  have memory : n.memFor y y.tasks (n.coresFor y y.tasks) ≤ min (amt low MEM) y.memMost := by
    rw [← most]
    unfold Node.memFor at fm ⊢
    split at mem
    · rename_i e
      rw [e]
      exact Nat.zero_le _
    · rename_i ex' _
      rw [ex'] at fm
      -- The empty node has room for all of `y`, and `x` takes all of the memory.
      rw [Node.fits_iff] at empty
      have := empty.2.1
      unfold Node.memFor at this
      simp only at fm
      omega
    · rename_i a b ex' ey'
      rw [ex'] at fm
      rw [ey']
      simp only [decide_eq_true_eq] at mem fm ⊢
      omega
    · rename_i a b ex' ey'
      rw [ex'] at fm
      rw [ey']
      simp only [decide_eq_true_eq] at mem
      exact Nat.le_trans (satMul_mono mem (satMul_mono cores (Nat.le_refl _))) fm
    · cases mem
  refine ⟨Nat.le_trans cores fc, memory, fun o ho => ?_, fun c => by rw [ey] at c; cases c⟩
  obtain ⟨s, hs, hm⟩ := List.any_eq_true.mp (List.all_eq_true.mp gres o ho)
  simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq, Bool.or_eq_true, bne_iff_ne,
    Option.isNone_iff_eq_none] at hm
  obtain ⟨⟨⟨⟨kind, per⟩, tasks⟩, count⟩, model⟩ := hm
  refine Node.fitsGres_weaker kind model ?_ (fg s hs)
  rw [per]
  cases c : o.per
  · exact count
  · rw [c] at tasks
    exact satMul_mono count (by simpa using tasks)

/-- A way of comparing shapes is sound if, whenever a shape has a valid start at `s`, so
has every shape it counts as no harder. -/
def HardSound (hard : Shape → Shape → Bool) : Prop :=
  ∀ (v : View) (now : Nat) (x y : Shape), ViewOk v now → ShapeOk v x → ShapeOk v y →
    CandidatesFit v y → hard x y = true → ∀ s P, now ≤ s → s < FAR → Valid v x s P →
      ∃ Q, Valid v y s Q

theorem hardSound_atLeastAsHard : HardSound atLeastAsHard := by
  intro v now x y ok okx oky cy h s P hs hs' valid
  simp only [atLeastAsHard, Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq, List.isEmpty_iff,
    Bool.or_eq_true, Bool.not_eq_true'] at h
  obtain ⟨⟨⟨⟨⟨⟨sx, sy⟩, _⟩, required⟩, limit⟩, excl⟩, cands⟩ := h
  obtain ⟨i, d, rfl, mem, tasks⟩ := valid.single sx
  obtain ⟨n, hn, us, fx⟩ := fits_of_fits1 ok okx.limit_pos hs' (valid.each (i, d) (by simp))
  simp only at fx hn
  rw [tasks] at fx
  have hi : i ∈ y.candidates := by
    rw [← cands]
    unfold Shape.singleCandidates at mem
    split at mem
    · exact mem
    · exact okx.required_sub i mem
  have m := mem_of_get hn
  have w := ok.node n m
  -- What is free for the shorter window of `y` is at least what is free for `x`.
  have window : VLe (n.sky.windowMin s (plus s x.limit)) (n.sky.windowMin s (plus s y.limit)) := by
    refine Sky.le_windowMin (ok.sky n m) (lt_plus hs' oky.limit_pos) fun u a b => ?_
    exact Sky.windowMin_le (ok.sky n m) a
      (Or.inl (Nat.lt_of_lt_of_le b (plus_mono (Nat.le_refl _) limit)))
  have cap := ok.window_le_cap m hs' oky.limit_pos
  have empty : n.node.fits y y.tasks n.node.cap = true := by
    have := cy i hi n hn
    simpa [Node.couldHold, sy] using this
  have fy : n.node.fits y y.tasks (n.sky.windowMin s (plus s y.limit)) = true := by
    rcases excl with exclusive | ⟨shares, needs⟩
    · -- All cores free for `x`, so the node is empty during its window.
      have idle := ok.window_idle m hs hs' okx.limit_pos
      have cores := Nat.le_trans (Node.cap_le_coresFor exclusive x.tasks) (Node.fits_iff.mp fx).1
      exact Node.fits_mono w ((idle cores).trans window) cap empty
    · cases ex : x.exclusive
      · exact needsAllThat_fits needs ex shares empty (Node.fits_mono w window cap fx)
      · have idle := ok.window_idle m hs hs' okx.limit_pos
        have cores := Nat.le_trans (Node.cap_le_coresFor ex x.tasks) (Node.fits_iff.mp fx).1
        exact Node.fits_mono w ((idle cores).trans window) cap empty
  have valid_y := fits1_demand ok oky hn us hs hs' fy
  refine ⟨[(i, n.node.demand y y.tasks (n.sky.windowMin s (plus s y.limit)))], by simp,
    fun p hp => ?_, fun _ => ⟨i, _, rfl, ?_, rfl⟩, fun c => by rw [sy] at c; cases c⟩
  · rw [List.mem_singleton] at hp
    subst hp
    exact valid_y
  · unfold Shape.singleCandidates
    rw [required]
    exact hi

/-! ## Shapes the model accepts are well formed -/

theorem dedupSorted_spec {l : List Nat} (h : l.Pairwise (· ≤ ·)) :
    (dedupSorted l).Pairwise (· < ·) ∧ ∀ x, x ∈ dedupSorted l ↔ x ∈ l := by
  induction l with
  | nil => simp [dedupSorted]
  | cons x l ih =>
    rw [List.pairwise_cons] at h
    obtain ⟨lt, mem⟩ := ih h.2
    simp only [dedupSorted]
    cases e : dedupSorted l with
    | nil =>
      have : l = [] := by
        cases l with
        | nil => rfl
        | cons y l => have := (mem y).mpr (by simp); rw [e] at this; cases this
      subst this
      simp
    | cons y ys =>
      rw [e] at lt mem
      simp only
      split
      · rename_i eq
        refine ⟨lt, fun z => ?_⟩
        rw [mem z, List.mem_cons]
        refine ⟨Or.inr, fun h' => h'.elim (fun c => ?_) id⟩
        rw [c, eq]
        exact (mem y).mp (by simp)
      · rename_i ne
        have xy : x < y := by
          have := h.1 y ((mem y).mp (by simp))
          omega
        refine ⟨List.pairwise_cons.mpr ⟨fun z hz => ?_, lt⟩, fun z => by rw [List.mem_cons, mem z, List.mem_cons]⟩
        rcases List.mem_cons.mp hz with rfl | hz
        · exact xy
        · exact Nat.lt_trans xy ((List.pairwise_cons.mp lt).1 z hz)

theorem nodeSet_nodup {nodeName : String → Option Nat} {list : List String} {out : List Nat}
    (h : nodeSet nodeName list = .ok out) : out.Nodup := by
  unfold nodeSet at h
  generalize lookupNodes nodeName list = r at h
  cases r with
  | error e => cases h
  | ok a =>
    simp only [Except.map, Except.ok.injEq] at h
    subst h
    have sorted : (a.mergeSort fun a b => decide (a ≤ b)).Pairwise (· ≤ ·) := by
      have := List.pairwise_mergeSort (le := fun a b : Nat => decide (a ≤ b))
        (fun a b c h g => by simp only [decide_eq_true_eq] at h g ⊢; omega)
        (fun a b => by simp only [Bool.or_eq_true, decide_eq_true_eq]; omega) a
      exact this.imp fun h => by simpa using h
    exact (dedupSorted_spec sorted).1.imp fun h => Nat.ne_of_lt h

theorem Node.isSharedAs_comm (n : Node) (a b : Nat) : n.isSharedAs a b = n.isSharedAs b a := by
  unfold Node.isSharedAs
  congr 1
  funext d
  rw [Bool.or_comm]

/-- What the loop of `shape_gres` has made sure of. -/
theorem gresStep_keeps {v : View} {a b : Nat} {gres : String → Option Nat} {out out' : List ShapeGres}
    {r : GresReq} (inv : ∀ n ∈ v, GresChecked (fun a b => n.node.isSharedAs a b = true) out)
    (h : gresStep v a b gres out r = .ok out') :
    ∀ n ∈ v, GresChecked (fun a b => n.node.isSharedAs a b = true) out' := by
  unfold gresStep at h
  split at h
  · cases h
  · cases h
  rename_i kind count per _ _
  split at h
  · cases h
  rename_i clash
  simp only [Except.ok.injEq] at h
  subst h
  intro n hn
  have no_clash : ∀ o ∈ out,
      ((o.kind == kind && (o.model.isNone || r.model.isNone || o.model == r.model))
        || (v.any fun n => n.node.isSharedAs kind o.kind)) = false := by
    intro o ho
    have := List.any_eq_false.mp (Bool.eq_false_iff.mpr clash) o ho
    exact Bool.eq_false_iff.mpr this
  refine List.pairwise_append.mpr ⟨inv n hn, List.pairwise_singleton _ _, fun g hg x hx => ?_⟩
  rw [List.mem_singleton] at hx
  subst hx
  have c := no_clash g hg
  simp only [Bool.or_eq_false_iff] at c
  obtain ⟨c1, c2⟩ := c
  have here : n.node.isSharedAs kind g.kind = false := by
    have := List.any_eq_false.mp c2 n hn
    exact Bool.eq_false_iff.mpr this
  refine ⟨fun same => ?_, ?_, ?_⟩
  · simp only at same
    have k : (g.kind == kind) = true := by simp [same]
    rw [k, Bool.true_and] at c1
    simp only [Bool.or_eq_false_iff, Option.isNone_eq_false_iff, beq_eq_false_iff_ne] at c1
    obtain ⟨⟨x, y⟩, z⟩ := c1
    obtain ⟨m, em⟩ := Option.isSome_iff_exists.mp x
    obtain ⟨m', em'⟩ := Option.isSome_iff_exists.mp y
    refine ⟨m, m', em, em', fun q => z ?_⟩
    rw [em, em', q]
  · simp only
    rw [Node.isSharedAs_comm, here]
    decide
  · simp only
    rw [here]
    decide

/-- `shape_gres` produces requests that pass the check for every node it saw, in any
order. -/
theorem shapeGres_spec {v : View} {res : Request} {a b : Nat} {gres : String → Option Nat}
    {out : List ShapeGres} (h : shapeGres v res a b gres = .ok out) :
    ∀ n ∈ v, GresChecked (fun a b => n.node.isSharedAs a b = true) out := by
  unfold shapeGres at h
  have fold : ∀ (l : List GresReq) (acc : List ShapeGres),
      (∀ n ∈ v, GresChecked (fun a b => n.node.isSharedAs a b = true) acc) →
      ∀ o, l.foldlM (gresStep v a b gres) acc = .ok o →
        ∀ n ∈ v, GresChecked (fun a b => n.node.isSharedAs a b = true) o := by
    intro l
    induction l with
    | nil =>
      intro acc inv o e
      simp only [List.foldlM_nil, pure, Except.pure, Except.ok.injEq] at e
      exact e ▸ inv
    | cons r l ih =>
      intro acc inv o e
      rw [List.foldlM_cons] at e
      cases s : gresStep v a b gres acc r with
      | error x => rw [s] at e; cases e
      | ok acc' =>
        rw [s] at e
        exact ih acc' (gresStep_keeps inv s) o e
  generalize e : (res.gres.filter fun g => decide (g.count > 0)).foldlM (gresStep v a b gres) [] = r at h
  cases r with
  | error x => cases h
  | ok o =>
    simp only [Except.map, Except.ok.injEq] at h
    subst h
    intro n hn
    have inv := fold _ [] (fun _ _ => List.Pairwise.nil) o e n hn
    have perm : (o.mergeSort fun a b => decide (a.kind < b.kind)
        || (a.kind == b.kind && (compare a.model b.model != .gt))).Perm o := List.mergeSort_perm _ _
    refine (perm.pairwise_iff fun {x y} c => ?_).mpr inv
    obtain ⟨c1, c2, c3⟩ := c
    refine ⟨fun k => ?_, c3, c2⟩
    obtain ⟨p, q, ep, eq, ne⟩ := c1 k.symm
    exact ⟨q, p, eq, ep, fun h => ne h.symm⟩

/-- What a request and the cluster have to satisfy for the statement below; the
controller guarantees each. -/
structure ShapeInput (parts : List (Option Partition)) (res : Request) : Prop where
  /-- Numbers from `u32`. -/
  bounded : res.minNodes ≤ U32 ∧ (∀ n, res.ntasks = some n → n ≤ U32) ∧ res.nodelist.length ≤ U32
  /-- A partition lists each node once. -/
  partitions : ∀ p, some p ∈ parts → p.nodes.Nodup

/-- A shape the model accepts is well formed. -/
theorem shape_ok {v : View} {parts : List (Option Partition)} {selectMemory : Bool} {part : Nat}
    {res : Request} {limit grace : Nat} {oneClient : Bool} {gres nodeName : String → Option Nat}
    {sh : Shape} (input : ShapeInput parts res)
    (h : shapeOf v parts selectMemory part res limit grace oneClient gres nodeName = .ok sh) :
    ShapeOk v sh ∧ CandidatesFit v sh ∧ sh.limit = plus (max limit 1) grace := by
  unfold shapeOf at h
  split at h
  · cases h
  rename_i p ep
  have pmem : some p ∈ parts := by
    rw [List.getD_eq_getElem?_getD] at ep
    cases e : parts[part]? with
    | none => rw [e] at ep; cases ep
    | some q =>
      rw [e] at ep
      simp only [Option.getD_some] at ep
      exact ep ▸ List.mem_of_getElem? e
  cases er : nodeSet nodeName res.nodelist with
  | error x => rw [er] at h; cases h
  | ok required =>
  rw [er] at h
  cases ee : nodeSet nodeName res.exclude with
  | error x => rw [ee] at h; cases h
  | ok excluded =>
  rw [ee] at h
  simp only [bind, Except.bind] at h
  split at h
  · cases h
  cases rs : rawShape v p selectMemory part res limit grace oneClient required gres with
  | error x => rw [rs] at h; cases h
  | ok raw =>
  rw [rs] at h
  simp only at h
  generalize cs : ((p.nodes.filter fun i => !excluded.contains i).filter (couldHoldAt v raw))
    = candidates at h
  cases cp : checkPossible v { raw with candidates := candidates }
      (p.nodes.filter fun i => !excluded.contains i) with
  | error x => rw [cp] at h; cases h
  | ok most =>
  rw [cp] at h
  simp only [Except.ok.injEq] at h
  subst h
  -- What `rawShape` computed.
  unfold rawShape at rs
  simp only [bind, Except.bind] at rs
  generalize eg : shapeGres v res _ _ gres = g at rs
  cases g with
  | error x => cases rs
  | ok gl =>
  simp only [Except.ok.injEq] at rs
  have cnd : candidates.Nodup := by
    rw [← cs]
    exact ((input.partitions p pmem).sublist List.filter_sublist).sublist List.filter_sublist
  have each : ∀ i ∈ candidates, ∃ n, v[i]? = some n ∧ n.node.couldHold raw = true := by
    intro i hi
    rw [← cs] at hi
    have := (List.mem_filter.mp hi).2
    unfold couldHoldAt at this
    cases e : v[i]? with
    | none => rw [e] at this; cases this
    | some n => rw [e] at this; exact ⟨n, rfl, this⟩
  have rnd := nodeSet_nodup er
  have req : raw.required = required := by rw [← rs]
  have lim : raw.limit = plus (max limit 1) grace := by rw [← rs]
  have nt : 0 < raw.nodeTasks := by rw [← rs]; exact Nat.le_max_right _ _
  have base_pos : 0 < (match res.ntasks, res.ntasksPerNode with
      | some n, _ => max n 1
      | none, some per => satMul (max per 1) (max (max res.minNodes 1) required.length)
      | none, none => max (max res.minNodes 1) required.length) := by
    have mn : 0 < max (max res.minNodes 1) required.length := by omega
    split
    · exact Nat.lt_of_lt_of_le Nat.zero_lt_one (Nat.le_max_right _ _)
    · rename_i per _ _
      have := Nat.mul_pos (Nat.lt_of_lt_of_le Nat.zero_lt_one (Nat.le_max_right per 1)) mn
      simp only [satMul, U32]; omega
    · exact mn
  have t1 : 1 ≤ raw.minNodes := by
    rw [← rs]
    dsimp only
    have either : ∀ (p : Prop) [Decidable p] (a b : Nat), 1 ≤ a → 1 ≤ b → 1 ≤ if p then a else b := by
      intro p _ a b ha hb; split <;> assumption
    exact either _ _ _ (Nat.lt_of_lt_of_le base_pos (Nat.le_max_left _ _)) (by omega)
  have mt : raw.minNodes ≤ raw.tasks := by rw [← rs]; exact Nat.le_max_right _ _
  have tt : raw.tasks ≤ U32 := by
    obtain ⟨b1, b2, b3⟩ := input.bounded
    have rl : required.length ≤ U32 := by
      have : required.length ≤ res.nodelist.length := by
        unfold nodeSet at er
        generalize em : lookupNodes nodeName res.nodelist = m at er
        cases m with
        | error x => cases er
        | ok a =>
          simp only [Except.map, Except.ok.injEq] at er
          subst er
          have len : ∀ (l : List Nat), (dedupSorted l).length ≤ l.length := by
            intro l
            induction l with
            | nil => simp [dedupSorted]
            | cons x l ih =>
              simp only [dedupSorted]
              split
              · simp
              · rename_i y ys e
                rw [e] at ih
                split <;> simp at ih ⊢ <;> omega
          have al : ∀ (l : List String) (o : List Nat), l.mapM (fun n => match nodeName n with
              | some i => Except.ok i
              | none => Except.error Impossible.nodeName) = .ok o → o.length = l.length := by
            intro l
            induction l with
            | nil => intro o e; simp only [List.mapM_nil, pure, Except.pure, Except.ok.injEq] at e; simp [← e]
            | cons x l ih =>
              intro o e
              rw [List.mapM_cons] at e
              simp only [bind, Except.bind] at e
              split at e
              · cases e
              split at e
              · cases e
              rename_i v' e'
              simp only [pure, Except.pure, Except.ok.injEq] at e
              rw [← e, List.length_cons, ih _ e', List.length_cons]
          have := len (a.mergeSort fun a b => decide (a ≤ b))
          rw [List.length_mergeSort, al _ _ em] at this
          exact this
      omega
    have mn : max (max res.minNodes 1) required.length ≤ U32 := by
      simp only [U32] at rl b1 ⊢; omega
    have base : (match res.ntasks, res.ntasksPerNode with
        | some n, _ => max n 1
        | none, some per => satMul (max per 1) (max (max res.minNodes 1) required.length)
        | none, none => max (max res.minNodes 1) required.length) ≤ U32 := by
      cases hn : res.ntasks with
      | some n =>
        have := b2 n hn
        simp only [U32] at this ⊢; omega
      | none =>
        cases res.ntasksPerNode with
        | some per => exact Nat.min_le_right _ _
        | none => exact mn
    rw [← rs]
    dsimp only
    have either : ∀ (p : Prop) [Decidable p] (a b : Nat), a ≤ U32 → b ≤ U32 → (if p then a else b) ≤ U32 := by
      intro p _ a b ha hb; split <;> assumption
    exact Nat.max_le.mpr ⟨base, either _ _ _ (Nat.max_le.mpr ⟨base, rl⟩) mn⟩
  have rq : required.length ≤ raw.minNodes := by
    rw [← rs]
    dsimp only
    have either : ∀ (p : Prop) [Decidable p] (a b : Nat), required.length ≤ a → required.length ≤ b →
        required.length ≤ if p then a else b := by
      intro p _ a b ha hb; split <;> assumption
    exact either _ _ _ (Nat.le_max_right _ _) (Nat.le_max_right _ _)
  have gl_eq : raw.gres = gl := by rw [← rs]
  have clean : ∀ n ∈ v, n.node.Clean { raw with candidates := candidates } := by
    intro n hn
    show n.node.Clean raw
    exact Node.clean_of_checks (gl_eq ▸ shapeGres_spec eg n hn)
  refine ⟨⟨clean, by
      rw [show ({ raw with candidates := candidates } : Shape).limit = plus (max limit 1) grace from lim]
      unfold plus FAR; omega,
    cnd, req ▸ rnd, fun i hi => ?_, t1, mt, req ▸ rq, tt⟩, fun i hi n hn => ?_, lim⟩
  · -- The empty cluster has room for every required node, so each is a candidate.
    have possible : (choose v { raw with candidates := candidates }
        (candidates.filterMap fun i => v[i]?.map fun n =>
          (i, n.node.maxTasks { raw with candidates := candidates }
            (min raw.nodeTasks raw.tasks) n.node.cap))).isSome = true := by
      unfold checkPossible wholeRooms at cp
      simp only at cp
      split at cp
      · rename_i c; exact c
      · split at cp
        · split at cp
          · cases cp
          · split at cp
            · cases cp
            · split at cp <;> cases cp
        · cases cp
    obtain ⟨out, e⟩ := Option.isSome_iff_exists.mp possible
    have keys : ((candidates.filterMap fun i => v[i]?.map fun n =>
        (i, n.node.maxTasks { raw with candidates := candidates } (min raw.nodeTasks raw.tasks)
          n.node.cap)).map Prod.fst) = candidates := by
      have : ∀ (l : List Nat), (∀ i ∈ l, ∃ n : Seen, v[i]? = some n) →
          ((l.filterMap fun i => v[i]?.map fun n =>
            (i, n.node.maxTasks { raw with candidates := candidates } (min raw.nodeTasks raw.tasks)
              n.node.cap)).map Prod.fst) = l := by
        intro l
        induction l with
        | nil => intro _; rfl
        | cons x l ih =>
          intro h'
          obtain ⟨n, hn⟩ := h' x (by simp)
          rw [List.filterMap_cons_some (b := (x, n.node.maxTasks { raw with candidates := candidates }
            (min raw.nodeTasks raw.tasks) n.node.cap)) (by rw [hn]; rfl), List.map_cons,
            ih fun i hi => h' i (List.mem_cons_of_mem _ hi)]
      exact this candidates fun i hi => let ⟨n, hn, _⟩ := each i hi; ⟨n, hn⟩
    have pos : ∀ q ∈ (candidates.filterMap fun i => v[i]?.map fun n =>
        (i, n.node.maxTasks { raw with candidates := candidates } (min raw.nodeTasks raw.tasks)
          n.node.cap)), 0 < q.2 := by
      intro q hq
      obtain ⟨j, hj, f⟩ := List.mem_filterMap.mp hq
      obtain ⟨n, hn, holds⟩ := each j hj
      rw [hn] at f
      simp only [Option.map_some, Option.some.injEq] at f
      rw [← f]
      have limit1 : 0 < min raw.nodeTasks raw.tasks := by omega
      have one : n.node.fits raw 1 n.node.cap = true := by
        unfold Node.couldHold at holds
        refine Node.fits_antitone ?_ holds
        split <;> omega
      exact Nat.lt_of_lt_of_le Nat.zero_lt_one
        ((n.node.maxTasks_spec { raw with candidates := candidates } _ n.node.cap).2.2 1
          Nat.zero_lt_one limit1 (by exact one))
    have nd' : ((candidates.filterMap fun i => v[i]?.map fun n =>
        (i, n.node.maxTasks { raw with candidates := candidates } (min raw.nodeTasks raw.tasks)
          n.node.cap)).map Prod.fst).Nodup := by rw [keys]; exact cnd
    obtain ⟨_, chosen, required_in, _⟩ := choose_spec (sh := { raw with candidates := candidates })
      nd' (req ▸ rnd) pos mt (req ▸ rq) e
    obtain ⟨q, hq, rfl⟩ := List.mem_map.mp (required_in i (by simpa using hi))
    obtain ⟨t, ht, _⟩ := chosen q hq
    have := List.mem_map_of_mem (f := Prod.fst) ht
    rw [keys] at this
    exact this
  · obtain ⟨m, hm, holds⟩ := each i hi
    rw [hn] at hm
    cases hm
    exact holds


/-- **No node ever takes more tasks than some empty one has room for.** So lowering the limit on
the tasks of a node to that, as `shapeOf` does, takes no assignment away and adds none. -/
theorem valid_most {v : View} {now : Nat} (ok : ViewOk v now) {sh : Shape} (shok : ShapeOk v sh)
    {s : Nat} (hs : s < FAR) {P : Places} :
    Valid v { sh with
        nodeTasks := min sh.nodeTasks (((wholeRooms v sh).map Prod.snd).foldl max 0) } s P
      ↔ Valid v sh s P := by
  constructor
  · intro valid
    refine ⟨valid.distinct, valid.each, valid.single, fun multi => ?_⟩
    obtain ⟨each, rest⟩ := valid.multi multi
    refine ⟨fun p hp => ?_, rest⟩
    obtain ⟨cand, pos, le⟩ := each p hp
    exact ⟨cand, pos, Nat.le_trans le (by simp only; omega)⟩
  · intro valid
    refine ⟨valid.distinct, valid.each, valid.single, fun multi => ?_⟩
    obtain ⟨each, rest⟩ := valid.multi multi
    refine ⟨fun p hp => ?_, rest⟩
    obtain ⟨cand, pos, le⟩ := each p hp
    obtain ⟨n, hn, _, fits⟩ := fits_of_fits1 ok shok.limit_pos hs (valid.each p hp)
    have mem := mem_of_get hn
    have whole : n.node.fits sh p.2.tasks n.node.cap = true :=
      Node.fits_mono (ok.node n mem) (ok.window_le_cap mem hs shok.limit_pos) (VLe.refl _) fits
    have most := (n.node.maxTasks_spec sh (min sh.nodeTasks sh.tasks) n.node.cap).2.2
      p.2.tasks pos le whole
    have listed : (p.1, n.node.maxTasks sh (min sh.nodeTasks sh.tasks) n.node.cap)
        ∈ wholeRooms v sh := List.mem_filterMap.mpr ⟨p.1, cand, by rw [hn]; rfl⟩
    have : _ ≤ ((wholeRooms v sh).map Prod.snd).foldl max 0 :=
      (le_foldl_max id _ 0).2 _ (List.mem_map_of_mem listed)
    refine ⟨cand, pos, ?_⟩
    simp only [id] at this ⊢
    omega

end Purr
