import PurrProofs.Vec

/-!
# Nodes and shapes: what fits where, and what a job takes

Model of `crates/core/src/sched/node.rs` and of the data in `shape.rs`. Resource
vectors are laid out as in Rust: cores, memory in MB, one dimension per counted
resource, one per device.

Not modelled: which core ids a job gets (`pick_cores`). That choice affects only
later core ids, never whether or when anything can start.

The laws at the end are what the pass needs:

* `fits_mono`: more free never hurts (up to the node's capacity, which is all that
  can occur). This covers the choice between devices and between counted resources.
* `fits_antitone`: fewer tasks never hurt, so the binary search of `max_tasks`
  finds the maximum (`maxTasks_spec`).
* `demand_le`: what a job is given was free.
* `fits_demand`: what it is given is enough.
* `amountOf_demand`: the record of an allocation gives back the vector that was
  reserved, so a scheduler rebuilt from records holds what the old one held.

The last two need `Clean`: no two requests of one shape can be served by the same
dimension. `clean_of_checks` derives it from the check in `shape_gres`.
-/

namespace Purr

/-- Dimension of cores. -/
abbrev CORES : Nat := 0
/-- Dimension of memory. -/
abbrev MEM : Nat := 1

def U32 : Nat := 4294967295

/-- `u32::saturating_mul`. -/
def satMul (a b : Nat) : Nat := min (a * b) U32

/-- `u32::div_ceil`. -/
def divCeil (a b : Nat) : Nat := (a + b - 1) / b

/-- Why a job waits. -/
inductive Reason where
  | none
  | priority
  | resources
  | partitionDown
  | partitionInactive
  | partitionTimeLimit
  | partitionNodeLimit
  | arrayTaskLimit
  | maxMemPerLimit
  | reqNodeNotAvail
  deriving DecidableEq, Repr, Inhabited

/-- `ShapeMem`. -/
inductive ShapeMem where
  | none
  | perNode (mb : Nat)
  | perCpu (mb : Nat)
  | perGpu (mb : Nat)
  | whole
  deriving DecidableEq, Repr, Inhabited

/-- `Per`, after job-wide counts have been divided. -/
inductive Per where
  | node
  | task
  deriving DecidableEq, Repr, Inhabited

/-- `ShapeGres`. -/
structure ShapeGres where
  kind : Nat
  model : Option String
  count : Nat
  per : Per
  isGpu : Bool
  deriving DecidableEq, Repr, Inhabited

/-- `Shape`. -/
structure Shape where
  part : Nat
  candidates : List Nat
  required : List Nat
  minNodes : Nat
  maxNodes : Nat
  tasks : Nat
  nodeTasks : Nat
  cpusPerTask : Nat
  oneThread : Bool
  mem : ShapeMem
  /-- Most memory on any one node, in MB. -/
  memMost : Nat
  gres : List ShapeGres
  exclusive : Bool
  limit : Nat
  blocked : Option Reason
  deriving DecidableEq, Repr, Inhabited

/-- `is_single_node`. -/
def Shape.isSingle (sh : Shape) : Bool :=
  sh.maxNodes == 1 || (decide (sh.minNodes ≤ 1) && sh.tasks == 1 && decide (sh.required.length ≤ 1))

/-- `Shape::floor`: the least tasks on any node it uses, since the others could not have all
of them. -/
def Shape.floor (sh : Shape) : Nat := max (sh.tasks - satMul (sh.maxNodes - 1) sh.nodeTasks) 1

theorem Shape.floor_pos (sh : Shape) : 0 < sh.floor := Nat.le_max_right _ _

/-- `Shape::least`: the least cores, and the least memory, that it takes on any node it uses,
if no core has more than `threads` hardware threads. -/
def Shape.least (sh : Shape) (threads : Nat) : Nat × Nat :=
  let cpus := satMul sh.floor sh.cpusPerTask
  let cores := if sh.oneThread then cpus else divCeil cpus threads
  let mem := match sh.mem with
    | .perNode m => m
    | .perCpu m => satMul m cpus
    | _ => 0
  (max cores 1, mem)

/-- `DeviceDim`. -/
structure Device where
  kind : Nat
  model : Option String
  units : Nat
  sharedAs : Option Nat
  deriving DecidableEq, Repr, Inhabited

/-- The fixed part of `Node`. -/
structure Node where
  /-- Cores, memory, counted resources, devices. -/
  cap : Vec
  /-- Hardware threads that come with each allocated core. -/
  threads : Nat
  weight : Nat
  /-- Counted resources: kind and model. -/
  counts : List (Nat × Option String)
  devices : List Device
  deriving DecidableEq, Repr, Inhabited

/-- `DeviceAlloc`. -/
structure DevAlloc where
  kind : Nat
  device : Nat
  units : Nat
  deriving DecidableEq, Repr, Inhabited

/-- `CountAlloc`: an amount of the counted resource at a position of the node. -/
structure CountAlloc where
  kind : Nat
  item : Nat
  units : Nat
  deriving DecidableEq, Repr, Inhabited

/-- What a job would take on one node. -/
structure Demand where
  tasks : Nat
  amount : Vec
  devices : List DevAlloc
  counts : List CountAlloc
  deriving DecidableEq, Repr, Inhabited

/-- What the configuration says about a node. -/
structure NodeConfig where
  /-- Physical cores: sockets times cores per socket. -/
  cores : Nat
  threadsPerCore : Nat
  memMb : Nat
  /-- Name, model, count. -/
  counts : List (String × Option String × Nat)
  /-- Kind, model, units, sharing name. -/
  devices : List (String × Option String × Nat × Option String)
  weight : Nat
  deriving Repr, Inhabited

/-- `Node::new`. `selectCore` is `SelectBy::Core`; `gres` gives resource names their index.
Counted resources and devices with unknown names are dropped. -/
def Node.ofConfig (cfg : NodeConfig) (selectCore : Bool) (gres : String → Option Nat) : Node :=
  let threads := if selectCore then max cfg.threadsPerCore 1 else 1
  let cores := cfg.cores * cfg.threadsPerCore / threads
  let counts := cfg.counts.filterMap fun c => (gres c.1).map fun k => ((k, c.2.1), c.2.2)
  let devices := cfg.devices.filterMap fun d => (gres d.1).map fun k =>
    ({ kind := k, model := d.2.1, units := max d.2.2.1 1, sharedAs := d.2.2.2.bind gres } : Device)
  { cap := cores :: min cfg.memMb U32 :: (counts.map (·.2) ++ devices.map (·.units))
    threads, weight := cfg.weight, counts := counts.map (·.1), devices }

/-! ## Demand and fit -/

/-- `cores_for`: what the tasks need, at least one core, and every core for an exclusive
job. -/
def Node.coresFor (n : Node) (sh : Shape) (tasks : Nat) : Nat :=
  let cpus := satMul tasks sh.cpusPerTask
  max (if sh.oneThread then cpus else divCeil cpus n.threads)
    (if sh.exclusive then amt n.cap CORES else 1)

/-- `per_node`. -/
def perNode (count : Nat) (per : Per) (tasks : Nat) : Nat :=
  match per with
  | .task => satMul count tasks
  | .node => count

/-- `gpus_on_node`. -/
def gpusOnNode (sh : Shape) (tasks : Nat) : Nat :=
  ((sh.gres.filter (·.isGpu)).map fun g => perNode g.count g.per tasks).sum

/-- The memory of `fits` and `demand`, given the cores. -/
def Node.memFor (n : Node) (sh : Shape) (tasks cores : Nat) : Nat :=
  match sh.mem with
  | .none => 0
  | .perNode m => m
  | .perCpu m => satMul m (satMul cores n.threads)
  | .perGpu m => satMul m (gpusOnNode sh tasks)
  | .whole => min (amt n.cap MEM) sh.memMost

/-- `is_counted`. -/
def Node.isCounted (n : Node) (kind : Nat) : Bool := n.counts.any fun c => c.1 == kind

/-- `matching_counts`: (position, dimension). Without a model, all models together. -/
def Node.matchingCounts (n : Node) (kind : Nat) (model : Option String) : List (Nat × Nat) :=
  (n.counts.zipIdx.filter fun p => p.1.1 == kind && (model.isNone || p.1.2 == model)).map
    fun p => (p.2, 2 + p.2)

/-- True if `d` can serve a request, as a share or whole. -/
def Device.serves (d : Device) (kind : Nat) (model : Option String) (shared : Bool) : Bool :=
  (if shared then d.sharedAs == some kind else d.kind == kind) && (model.isNone || d.model == model)

/-- `matching_devices`: (position, dimension, units). -/
def Node.matching (n : Node) (kind : Nat) (model : Option String) (shared : Bool) :
    List (Nat × Nat × Nat) :=
  (n.devices.zipIdx.filter fun p => p.1.serves kind model shared).map fun p =>
    (p.2, 2 + n.counts.length + p.2, p.1.units)

/-- True if requests of this kind ask for shares on this node. -/
def Node.isShare (n : Node) (kind : Nat) : Bool := !(n.matching kind none true).isEmpty

/-- `devices_fit`. -/
def Node.devicesFit (n : Node) (g : ShapeGres) (count : Nat) (low : Vec) : Bool :=
  if n.isShare g.kind then
    (n.matching g.kind g.model true).any fun m => count ≤ amt low m.2.1
  else
    count ≤ ((n.matching g.kind g.model false).filter fun m => amt low m.2.1 == m.2.2).length

def Node.fitsGres (n : Node) (tasks : Nat) (low : Vec) (g : ShapeGres) : Bool :=
  let count := perNode g.count g.per tasks
  if count == 0 then true
  else if n.isCounted g.kind then
    decide (count ≤ ((n.matchingCounts g.kind g.model).map fun m => amt low m.2).sum)
  else n.devicesFit g count low

/-- All devices are free. The code asks for equality with the capacity, which free never
exceeds. -/
def Node.devicesFree (n : Node) (low : Vec) : Bool :=
  (List.range' (2 + n.counts.length) n.devices.length).all fun d => decide (amt n.cap d ≤ amt low d)

/-- `fits`. -/
def Node.fits (n : Node) (sh : Shape) (tasks : Nat) (low : Vec) : Bool :=
  decide (n.coresFor sh tasks ≤ amt low CORES)
    && (!sh.exclusive || n.devicesFree low)
    && decide (n.memFor sh tasks (n.coresFor sh tasks) ≤ min (amt low MEM) sh.memMost)
    && sh.gres.all (n.fitsGres tasks low)

/-- The binary search of `max_tasks`; `fuel` bounds the number of halvings. -/
def bsearch (p : Nat → Bool) : Nat → Nat → Nat → Nat
  | 0, good, _ => good
  | fuel + 1, good, bad =>
    if bad - good > 1 then
      let mid := good + (bad - good) / 2
      if p mid then bsearch p fuel mid bad else bsearch p fuel good mid
    else good

/-- `max_tasks`. -/
def Node.maxTasks (n : Node) (sh : Shape) (limit : Nat) (low : Vec) : Nat :=
  if limit == 0 || !n.fits sh 1 low then 0
  else if n.fits sh limit low then limit
  else bsearch (fun k => n.fits sh k low) limit 1 limit

/-- `could_hold`: empty, the node has room for all tasks of a one-node shape, or for one
task of another. -/
def Node.couldHold (n : Node) (sh : Shape) : Bool :=
  n.fits sh (if sh.isSingle then sh.tasks else 1) n.cap

/-- `is_shared_as`: some device here is one of the two names and shared as the other. -/
def Node.isSharedAs (n : Node) (a b : Nat) : Bool :=
  n.devices.any fun d =>
    (d.kind == a && d.sharedAs == some b) || (d.kind == b && d.sharedAs == some a)

/-- The first of the elements with the smallest key, as `min_by_key`. -/
def firstMin {α : Type} (key : α → Nat) : List α → Option α
  | [] => none
  | x :: xs =>
    match firstMin key xs with
    | none => some x
    | some y => if key y < key x then some y else some x

/-- Vector, devices and counted resources of a demand being built. -/
abbrev Partial := Vec × List DevAlloc × List CountAlloc

/-- One counted resource gives what it can of what is still wanted. -/
def countStep (kind : Nat) (low : Vec) (st : Nat × Partial) (m : Nat × Nat) : Nat × Partial :=
  let units := min st.1 (amt low m.2)
  if 0 < units then
    (st.1 - units, (st.2.1.set m.2 units, st.2.2.1, st.2.2.2 ++ [⟨kind, m.1, units⟩]))
  else st

/-- One turn of the loop over `shape.gres` in `demand`. -/
def Node.grant (n : Node) (sh : Shape) (tasks : Nat) (low : Vec) (acc : Partial) (g : ShapeGres) :
    Partial :=
  let count := perNode g.count g.per tasks
  if count == 0 then acc
  else if n.isCounted g.kind then
    ((n.matchingCounts g.kind g.model).foldl (countStep g.kind low) (count, acc)).2
  else if sh.exclusive then acc
  else if n.isShare g.kind then
    -- The device with the least room that is still enough.
    match firstMin (fun m => amt low m.2.1)
        ((n.matching g.kind g.model true).filter fun m => count ≤ amt low m.2.1) with
    | some m => (acc.1.set m.2.1 count, acc.2.1 ++ [⟨g.kind, m.1, count⟩], acc.2.2)
    | none => acc
  else
    (((n.matching g.kind g.model false).filter fun m => amt low m.2.1 == m.2.2).take count).foldl
      (fun a m => (a.1.set m.2.1 m.2.2, a.2.1 ++ [⟨g.kind, m.1, m.2.2⟩], a.2.2)) acc

/-- What `demand` starts from: cores and memory, and every device for an exclusive job. -/
def Node.demandBase (n : Node) (sh : Shape) (tasks : Nat) : Partial :=
  let cores := n.coresFor sh tasks
  let v := ((List.replicate n.cap.length 0).set CORES cores).set MEM (n.memFor sh tasks cores)
  if sh.exclusive then
    n.devices.zipIdx.foldl
      (fun a p => (a.1.set (2 + n.counts.length + p.2) p.1.units,
        a.2.1 ++ [⟨p.1.kind, p.2, p.1.units⟩], a.2.2))
      (v, [], [])
  else (v, [], [])

/-- `demand`. -/
def Node.demand (n : Node) (sh : Shape) (tasks : Nat) (low : Vec) : Demand :=
  let p := sh.gres.foldl (n.grant sh tasks low) (n.demandBase sh tasks)
  ⟨tasks, p.1, p.2.1, p.2.2⟩

/-- An allocation on one node as it is recorded: cores as their number. -/
structure NodeAlloc where
  node : Nat
  cores : Nat
  memMb : Nat
  tasks : Nat
  devices : List DevAlloc
  counts : List CountAlloc
  deriving DecidableEq, Repr, Inhabited

/-- `amount_of`: what a job that already holds `a` takes in each dimension. -/
def Node.amountOf (n : Node) (a : NodeAlloc) : Vec :=
  let v := ((List.replicate n.cap.length 0).set CORES a.cores).set MEM (min a.memMb U32)
  let v := a.counts.foldl (fun v c => v.set (2 + c.item) (amt v (2 + c.item) + c.units)) v
  a.devices.foldl
    (fun v d => v.set (2 + n.counts.length + d.device) (amt v (2 + n.counts.length + d.device) + d.units))
    v

/-! ## Laws -/

/-- What `Node::new` guarantees. -/
structure Node.WF (n : Node) : Prop where
  cap_len : n.cap.length = 2 + n.counts.length + n.devices.length
  threads_pos : 0 < n.threads
  dev_cap : ∀ i d, n.devices[i]? = some d → amt n.cap (2 + n.counts.length + i) = d.units
  units_pos : ∀ d ∈ n.devices, 0 < d.units

theorem amt_cap_append (a b : Nat) (l r : List Nat) (i : Nat) :
    amt (a :: b :: (l ++ r)) (2 + l.length + i) = amt r i := by
  have : 2 + l.length + i = (l.length + i) + 1 + 1 := by omega
  rw [this, amt_cons_succ, amt_cons_succ]
  simp only [amt, List.getD_eq_getElem?_getD]
  rw [List.getElem?_append_right (by omega)]
  have : l.length + i - l.length = i := by omega
  rw [this]

theorem Node.wf_ofConfig (cfg : NodeConfig) (selectCore : Bool) (gres : String → Option Nat) :
    (Node.ofConfig cfg selectCore gres).WF := by
  refine ⟨?_, ?_, ?_, ?_⟩
  · simp [Node.ofConfig]; omega
  · simp only [Node.ofConfig]
    split <;> omega
  · intro i d h
    simp only [Node.ofConfig] at h ⊢
    have := amt_cap_append (cfg.cores * cfg.threadsPerCore / (if selectCore then max cfg.threadsPerCore 1 else 1))
      (min cfg.memMb U32)
      ((cfg.counts.filterMap fun c => (gres c.1).map fun k => ((k, c.2.1), c.2.2)).map (·.2))
      ((cfg.devices.filterMap fun d => (gres d.1).map fun k =>
        ({ kind := k, model := d.2.1, units := max d.2.2.1 1, sharedAs := d.2.2.2.bind gres } : Device)).map
          (·.units)) i
    simp only [List.length_map] at this ⊢
    rw [this]
    simp [amt, h]
  · intro d h
    simp only [Node.ofConfig, List.mem_filterMap, Option.map_eq_some_iff] at h
    obtain ⟨c, _, k, _, rfl⟩ := h
    show 0 < max c.2.2.1 1
    omega

theorem Node.mem_matching {n : Node} {kind : Nat} {model : Option String} {shared : Bool}
    {m : Nat × Nat × Nat} :
    m ∈ n.matching kind model shared ↔ ∃ d, n.devices[m.1]? = some d ∧
      d.serves kind model shared = true ∧ m.2.1 = 2 + n.counts.length + m.1 ∧ m.2.2 = d.units := by
  obtain ⟨i, dim, units⟩ := m
  simp only [Node.matching, List.mem_map, List.mem_filter, Prod.mk.injEq, Prod.exists,
    List.mem_zipIdx_iff_getElem?]
  constructor
  · rintro ⟨d, j, ⟨h, s⟩, rfl, rfl, rfl⟩
    exact ⟨d, h, s, rfl, rfl⟩
  · rintro ⟨d, h, s, rfl, rfl⟩
    exact ⟨d, i, ⟨h, s⟩, rfl, rfl, rfl⟩

theorem Node.mem_matchingCounts {n : Node} {kind : Nat} {model : Option String} {m : Nat × Nat} :
    m ∈ n.matchingCounts kind model ↔ ∃ c, n.counts[m.1]? = some c ∧ c.1 = kind ∧
      (model = none ∨ c.2 = model) ∧ m.2 = 2 + m.1 := by
  obtain ⟨i, dim⟩ := m
  simp only [Node.matchingCounts, List.mem_map, List.mem_filter, Prod.mk.injEq]
  constructor
  · rintro ⟨⟨c, j⟩, ⟨h, f⟩, rfl, rfl⟩
    rw [List.mem_zipIdx_iff_getElem?] at h
    simp only [Bool.and_eq_true, beq_iff_eq, Bool.or_eq_true, Option.isNone_iff_eq_none] at f
    exact ⟨c, h, f.1, f.2, rfl⟩
  · rintro ⟨c, h, e, f, rfl⟩
    exact ⟨(c, i), ⟨List.mem_zipIdx_iff_getElem?.mpr h, by simp [e]; exact f⟩, rfl, rfl⟩

theorem Node.matchingCounts_nodup (n : Node) (kind : Nat) (model : Option String) :
    ((n.matchingCounts kind model).map (·.2)).Nodup := by
  unfold Node.matchingCounts
  rw [List.map_map]
  have idx : (n.counts.zipIdx.map Prod.snd).Nodup := by
    rw [List.zipIdx_map_snd]
    exact List.nodup_range'
  have sub : ((n.counts.zipIdx.filter fun p =>
      p.1.1 == kind && (model.isNone || p.1.2 == model)).map Prod.snd).Nodup :=
    idx.sublist (List.filter_sublist.map _)
  have := List.Pairwise.map (R := fun a b : Nat => a ≠ b) (S := fun a b : Nat => a ≠ b)
    (fun x => 2 + x) (fun a b h => by omega) sub
  rw [List.map_map] at this
  exact this

theorem Node.matching_units {n : Node} (w : n.WF) {kind : Nat} {model : Option String}
    {shared : Bool} {m : Nat × Nat × Nat} (h : m ∈ n.matching kind model shared) :
    amt n.cap m.2.1 = m.2.2 ∧ 0 < m.2.2 ∧ 2 + n.counts.length ≤ m.2.1 ∧ m.2.1 < n.cap.length := by
  obtain ⟨d, hd, _, e1, e2⟩ := Node.mem_matching.mp h
  have lt := (List.getElem?_eq_some_iff.mp hd).1
  refine ⟨?_, ?_, by omega, ?_⟩
  · rw [e1, e2]; exact w.dev_cap _ _ hd
  · rw [e2]; exact w.units_pos d (List.mem_of_getElem? hd)
  · rw [w.cap_len]; omega

theorem Node.matchingCounts_dim {n : Node} (w : n.WF) {kind : Nat} {model : Option String}
    {m : Nat × Nat} (h : m ∈ n.matchingCounts kind model) :
    2 ≤ m.2 ∧ m.2 < 2 + n.counts.length ∧ m.2 < n.cap.length := by
  obtain ⟨c, hc, _, _, e⟩ := Node.mem_matchingCounts.mp h
  have lt := (List.getElem?_eq_some_iff.mp hc).1
  exact ⟨by omega, by omega, by rw [w.cap_len]; omega⟩

theorem length_filter_mono {α : Type} {p q : α → Bool} {l : List α}
    (h : ∀ x ∈ l, p x = true → q x = true) : (l.filter p).length ≤ (l.filter q).length := by
  rw [← List.countP_eq_length_filter, ← List.countP_eq_length_filter]
  exact List.countP_mono_left h

theorem sum_map_mono {α : Type} {f g : α → Nat} {l : List α} (h : ∀ x ∈ l, f x ≤ g x) :
    (l.map f).sum ≤ (l.map g).sum := by
  induction l with
  | nil => exact Nat.le_refl _
  | cons a l ih =>
    simp only [List.map_cons, List.sum_cons]
    exact Nat.add_le_add (h a (by simp)) (ih fun x hx => h x (List.mem_cons_of_mem _ hx))

theorem Node.devicesFit_mono {n : Node} (w : n.WF) {g : ShapeGres} {count : Nat} {x y : Vec}
    (le : VLe x y) (cap : VLe y n.cap) (h : n.devicesFit g count x = true) :
    n.devicesFit g count y = true := by
  unfold Node.devicesFit at h ⊢
  split
  · rename_i c
    rw [ite_eq_left c] at h
    obtain ⟨m, hm, hc⟩ := List.any_eq_true.mp h
    refine List.any_eq_true.mpr ⟨m, hm, ?_⟩
    simp only [decide_eq_true_eq] at hc ⊢
    exact Nat.le_trans hc (le _)
  · rename_i c
    rw [ite_eq_right c] at h
    simp only [decide_eq_true_eq] at h ⊢
    refine Nat.le_trans h (length_filter_mono fun m hm e => ?_)
    have u := (Node.matching_units w hm).1
    have := le m.2.1
    have := cap m.2.1
    simp only [beq_iff_eq] at e ⊢
    omega

theorem Node.fitsGres_mono {n : Node} (w : n.WF) {tasks : Nat} {g : ShapeGres} {x y : Vec}
    (le : VLe x y) (cap : VLe y n.cap) (h : n.fitsGres tasks x g = true) :
    n.fitsGres tasks y g = true := by
  unfold Node.fitsGres at h ⊢
  simp only at h ⊢
  split
  · rfl
  rename_i c
  rw [ite_eq_right c] at h
  split
  · rename_i counted
    rw [ite_eq_left counted] at h
    simp only [decide_eq_true_eq] at h ⊢
    exact Nat.le_trans h (sum_map_mono fun m _ => le m.2)
  · rename_i counted
    rw [ite_eq_right counted] at h
    exact Node.devicesFit_mono w le cap h

theorem Node.fits_iff {n : Node} {sh : Shape} {tasks : Nat} {low : Vec} :
    n.fits sh tasks low = true ↔ n.coresFor sh tasks ≤ amt low CORES ∧
      n.memFor sh tasks (n.coresFor sh tasks) ≤ min (amt low MEM) sh.memMost ∧
      (∀ g ∈ sh.gres, n.fitsGres tasks low g = true) ∧
      (sh.exclusive = true → n.devicesFree low = true) := by
  unfold Node.fits
  cases sh.exclusive <;> simp [List.all_eq_true, and_assoc, and_comm, and_left_comm]

theorem Node.devicesFree_iff {n : Node} {low : Vec} :
    n.devicesFree low = true ↔
      ∀ d, 2 + n.counts.length ≤ d → d < 2 + n.counts.length + n.devices.length →
        amt n.cap d ≤ amt low d := by
  unfold Node.devicesFree
  rw [List.all_eq_true]
  constructor
  · intro h d a b
    exact of_decide_eq_true (h d (List.mem_range'_1.mpr ⟨a, b⟩))
  · intro h d m
    obtain ⟨a, b⟩ := List.mem_range'_1.mp m
    exact decide_eq_true (h d a b)

/-- More free never hurts. -/
theorem Node.fits_mono {n : Node} (w : n.WF) {sh : Shape} {tasks : Nat} {x y : Vec} (le : VLe x y)
    (cap : VLe y n.cap) (h : n.fits sh tasks x = true) : n.fits sh tasks y = true := by
  rw [Node.fits_iff] at h ⊢
  obtain ⟨a, b, c, e⟩ := h
  refine ⟨Nat.le_trans a (le _), by have := le MEM; omega,
    fun g hg => Node.fitsGres_mono w le cap (c g hg), fun ex => ?_⟩
  exact Node.devicesFree_iff.mpr fun d x y => Nat.le_trans (Node.devicesFree_iff.mp (e ex) d x y) (le d)

theorem satMul_mono {a b c d : Nat} (h : a ≤ c) (g : b ≤ d) : satMul a b ≤ satMul c d := by
  unfold satMul
  have := Nat.mul_le_mul h g
  omega

theorem perNode_mono (count : Nat) (per : Per) {s t : Nat} (h : s ≤ t) :
    perNode count per s ≤ perNode count per t := by
  cases per
  · exact Nat.le_refl _
  · exact satMul_mono (Nat.le_refl _) h

theorem gpusOnNode_mono (sh : Shape) {s t : Nat} (h : s ≤ t) : gpusOnNode sh s ≤ gpusOnNode sh t :=
  sum_map_mono fun g _ => perNode_mono g.count g.per h

theorem divCeil_mono {a b : Nat} (t : Nat) (h : a ≤ b) : divCeil a t ≤ divCeil b t := by
  unfold divCeil
  exact Nat.div_le_div_right (by omega)

theorem Node.coresFor_mono (n : Node) (sh : Shape) {s t : Nat} (h : s ≤ t) :
    n.coresFor sh s ≤ n.coresFor sh t := by
  unfold Node.coresFor
  have c : satMul s sh.cpusPerTask ≤ satMul t sh.cpusPerTask := satMul_mono h (Nat.le_refl _)
  have d := divCeil_mono n.threads c
  simp only
  split <;> omega

theorem Node.coresFor_pos {n : Node} (sh : Shape) (tasks : Nat) (h : 0 < amt n.cap CORES) :
    0 < n.coresFor sh tasks := by
  unfold Node.coresFor
  simp only
  split <;> split <;> omega

/-- An exclusive job takes every core. -/
theorem Node.cap_le_coresFor {n : Node} {sh : Shape} (h : sh.exclusive = true) (tasks : Nat) :
    amt n.cap CORES ≤ n.coresFor sh tasks := by
  unfold Node.coresFor
  simp only [h, ite_true]
  exact Nat.le_max_right _ _

/-- Fewer tasks never hurt. -/
theorem Node.fits_antitone {n : Node} {sh : Shape} {s t : Nat} {low : Vec} (le : s ≤ t)
    (h : n.fits sh t low = true) : n.fits sh s low = true := by
  rw [Node.fits_iff] at h ⊢
  obtain ⟨a, b, c, e⟩ := h
  have hc := n.coresFor_mono sh le
  refine ⟨Nat.le_trans hc a, Nat.le_trans ?_ b, fun g hg => ?_, e⟩
  · unfold Node.memFor
    split
    · exact Nat.le_refl _
    · exact Nat.le_refl _
    · exact satMul_mono (Nat.le_refl _) (satMul_mono hc (Nat.le_refl _))
    · exact satMul_mono (Nat.le_refl _) (gpusOnNode_mono sh le)
    · exact Nat.le_refl _
  · have f := c g hg
    have m := perNode_mono g.count g.per le
    unfold Node.fitsGres at f ⊢
    simp only at f ⊢
    split
    · rfl
    rename_i z
    simp only [beq_iff_eq] at z
    rw [ite_eq_right (by simp only [beq_iff_eq]; omega)] at f
    split
    · rename_i counted
      rw [ite_eq_left counted] at f
      simp only [decide_eq_true_eq] at f ⊢
      omega
    · rename_i counted
      rw [ite_eq_right counted] at f
      unfold Node.devicesFit at f ⊢
      split
      · rename_i sh'
        rw [ite_eq_left sh'] at f
        obtain ⟨x, hx, hc'⟩ := List.any_eq_true.mp f
        refine List.any_eq_true.mpr ⟨x, hx, ?_⟩
        simp only [decide_eq_true_eq] at hc' ⊢
        omega
      · rename_i sh'
        rw [ite_eq_right sh'] at f
        simp only [decide_eq_true_eq] at f ⊢
        omega

theorem bsearch_spec {p : Nat → Bool} (anti : ∀ a b, a ≤ b → p b = true → p a = true) :
    ∀ fuel good bad, p good = true → p bad = false → good < bad → bad - good ≤ fuel + 1 →
      let r := bsearch p fuel good bad
      good ≤ r ∧ r < bad ∧ p r = true ∧ ∀ k, p k = true → k ≤ r := by
  intro fuel
  induction fuel with
  | zero =>
    intro good bad hg hb lt len
    simp only [bsearch]
    refine ⟨Nat.le_refl _, lt, hg, fun k hk => ?_⟩
    refine Nat.le_of_lt_succ (Nat.lt_of_not_le fun c => ?_)
    have : p bad = true := anti bad k (by omega) hk
    rw [hb] at this; cases this
  | succ fuel ih =>
    intro good bad hg hb lt len
    simp only [bsearch]
    split
    · rename_i gap
      split
      · rename_i mid
        have := ih (good + (bad - good) / 2) bad mid hb (by omega) (by omega)
        obtain ⟨a, b, c, d⟩ := this
        exact ⟨by omega, b, c, d⟩
      · rename_i mid
        have := ih good (good + (bad - good) / 2) hg (by simpa using mid) (by omega) (by omega)
        obtain ⟨a, b, c, d⟩ := this
        exact ⟨a, by omega, c, d⟩
    · rename_i gap
      refine ⟨Nat.le_refl _, lt, hg, fun k hk => ?_⟩
      refine Nat.le_of_lt_succ (Nat.lt_of_not_le fun c => ?_)
      have : p bad = true := anti bad k (by omega) hk
      rw [hb] at this; cases this

/-- `max_tasks` returns the largest number of tasks up to `limit` that fits. -/
theorem Node.maxTasks_spec (n : Node) (sh : Shape) (limit : Nat) (low : Vec) :
    n.maxTasks sh limit low ≤ limit ∧
      (0 < n.maxTasks sh limit low → n.fits sh (n.maxTasks sh limit low) low = true) ∧
      ∀ k, 0 < k → k ≤ limit → n.fits sh k low = true → k ≤ n.maxTasks sh limit low := by
  unfold Node.maxTasks
  split
  · rename_i c
    refine ⟨Nat.zero_le _, fun h => absurd h (Nat.lt_irrefl 0), fun k k0 kl f => ?_⟩
    simp only [Bool.or_eq_true, beq_iff_eq, Bool.not_eq_true'] at c
    rcases c with c | c
    · omega
    · rw [Node.fits_antitone (by omega) f] at c
      cases c
  · rename_i c
    simp only [Bool.or_eq_true, beq_iff_eq, Bool.not_eq_true', not_or, Bool.not_eq_false] at c
    split
    · rename_i f
      exact ⟨Nat.le_refl _, fun _ => f, fun k _ kl _ => kl⟩
    · rename_i f
      have l1 : 1 < limit := by
        refine Nat.lt_of_le_of_ne (by omega) fun e => ?_
        rw [← e] at f
        exact f c.2
      have := bsearch_spec (p := fun k => n.fits sh k low)
        (fun a b h g => Node.fits_antitone h g) limit 1 limit c.2 (by simpa using f) l1 (by omega)
      obtain ⟨_, b, cc, d⟩ := this
      exact ⟨Nat.le_of_lt b, fun _ => cc, fun k _ _ g => d k g⟩


/-! ## What a job is given was free, and is enough -/

/-- Dimensions a request for `g` may be served from on this node. -/
def Node.Touch (n : Node) (g : ShapeGres) (d : Nat) : Prop :=
  if n.isCounted g.kind then d ∈ (n.matchingCounts g.kind g.model).map (·.2)
  else d ∈ (n.matching g.kind g.model (n.isShare g.kind)).map (·.2.1)

/-- No two requests of the shape can be served from the same dimension. -/
def Node.Clean (n : Node) (sh : Shape) : Prop :=
  sh.gres.Pairwise fun g h => ∀ d, ¬ (n.Touch g d ∧ n.Touch h d)

theorem Node.touch_bounds {n : Node} (w : n.WF) {g : ShapeGres} {d : Nat} (h : n.Touch g d) :
    2 ≤ d ∧ d < n.cap.length := by
  unfold Node.Touch at h
  split at h
  · obtain ⟨m, hm, rfl⟩ := List.mem_map.mp h
    have := Node.matchingCounts_dim w hm
    exact ⟨this.1, this.2.2⟩
  · obtain ⟨m, hm, rfl⟩ := List.mem_map.mp h
    have := Node.matching_units w hm
    exact ⟨by omega, this.2.2.2⟩

/-- What the loop over counted resources changes: only the listed dimensions, and only
within `low`. -/
theorem countFill_frame (kind : Nat) (low : Vec) (l : List (Nat × Nat)) (left : Nat)
    (acc : Partial) :
    let r := l.foldl (countStep kind low) (left, acc)
    r.2.1.length = acc.1.length ∧ r.2.2.1 = acc.2.1 ∧
      (∀ d, d ∉ l.map (·.2) → amt r.2.1 d = amt acc.1 d) ∧ (VLe acc.1 low → VLe r.2.1 low) := by
  induction l generalizing left acc with
  | nil => exact ⟨rfl, rfl, fun _ _ => rfl, fun h => h⟩
  | cons m l ih =>
    simp only [List.foldl_cons]
    by_cases c : 0 < min left (amt low m.2)
    · have step : countStep kind low (left, acc) m
          = (left - min left (amt low m.2), (acc.1.set m.2 (min left (amt low m.2)), acc.2.1,
              acc.2.2 ++ [⟨kind, m.1, min left (amt low m.2)⟩])) := by
        simp only [countStep, ite_eq_left c]
      rw [step]
      obtain ⟨a, b, cc, d⟩ := ih (left - min left (amt low m.2))
        (acc.1.set m.2 (min left (amt low m.2)), acc.2.1,
          acc.2.2 ++ [⟨kind, m.1, min left (amt low m.2)⟩])
      refine ⟨a.trans (by simp), b, fun x hx => ?_, fun le => d fun x => ?_⟩
      · simp only [List.map_cons, List.mem_cons, not_or] at hx
        rw [cc x hx.2]
        simp only [amt_set]
        rw [ite_eq_right (by omega)]
      · simp only [amt_set]
        split
        · rename_i e; rw [← e.1]; omega
        · exact le x
    · have step : countStep kind low (left, acc) m = (left, acc) := by
        simp only [countStep, ite_eq_right c]
      rw [step]
      obtain ⟨a, b, cc, d⟩ := ih left acc
      refine ⟨a, b, fun x hx => cc x ?_, d⟩
      simp only [List.map_cons, List.mem_cons, not_or] at hx
      exact hx.2

/-- And how much: everything wanted, as long as the listed dimensions have it. -/
theorem countFill_total (kind : Nat) (low : Vec) (l : List (Nat × Nat)) (left : Nat) (acc : Partial)
    (nd : (l.map (·.2)).Nodup) (inl : ∀ m ∈ l, m.2 < acc.1.length)
    (zero : ∀ m ∈ l, amt acc.1 m.2 = 0) :
    let r := l.foldl (countStep kind low) (left, acc)
    r.1 = left - min left ((l.map fun m => amt low m.2).sum) ∧
      (l.map fun m => amt r.2.1 m.2).sum + r.1 = left := by
  induction l generalizing left acc with
  | nil => simp
  | cons m l ih =>
    rw [List.map_cons, List.nodup_cons] at nd
    simp only [List.foldl_cons, List.map_cons, List.sum_cons]
    have other : ∀ x ∈ l, x.2 ≠ m.2 := fun x hx e => nd.1 (List.mem_map.mpr ⟨x, hx, e⟩)
    by_cases c : 0 < min left (amt low m.2)
    · have step : countStep kind low (left, acc) m
          = (left - min left (amt low m.2), (acc.1.set m.2 (min left (amt low m.2)), acc.2.1,
              acc.2.2 ++ [⟨kind, m.1, min left (amt low m.2)⟩])) := by
        simp only [countStep, ite_eq_left c]
      rw [step]
      have := ih (left - min left (amt low m.2))
        (acc.1.set m.2 (min left (amt low m.2)), acc.2.1,
          acc.2.2 ++ [⟨kind, m.1, min left (amt low m.2)⟩]) nd.2
        (fun x hx => by simpa using inl x (List.mem_cons_of_mem _ hx))
        (fun x hx => by
          simp only [amt_set]
          rw [ite_eq_right (fun e => other x hx e.1.symm)]
          exact zero x (List.mem_cons_of_mem _ hx))
      obtain ⟨r1, r2⟩ := this
      have here := (countFill_frame kind low l (left - min left (amt low m.2))
        (acc.1.set m.2 (min left (amt low m.2)), acc.2.1,
          acc.2.2 ++ [⟨kind, m.1, min left (amt low m.2)⟩])).2.2.1 m.2 nd.1
      have own : amt (acc.1.set m.2 (min left (amt low m.2))) m.2 = min left (amt low m.2) := by
        rw [amt_set, ite_eq_left ⟨rfl, inl m (by simp)⟩]
      rw [here, own]
      exact ⟨by rw [r1]; omega, by omega⟩
    · have step : countStep kind low (left, acc) m = (left, acc) := by
        simp only [countStep, ite_eq_right c]
      rw [step]
      obtain ⟨r1, r2⟩ := ih left acc nd.2 (fun x hx => inl x (List.mem_cons_of_mem _ hx))
        (fun x hx => zero x (List.mem_cons_of_mem _ hx))
      have here := (countFill_frame kind low l left acc).2.2.1 m.2 nd.1
      rw [here, zero m (by simp)]
      exact ⟨by rw [r1]; omega, by omega⟩

/-- Effect of a run of `set`s over a list of devices. -/
theorem foldl_set_spec (kind : Nat) (value : Nat × Nat × Nat → Nat) (l : List (Nat × Nat × Nat))
    (a : Partial) :
    let r := l.foldl (fun a m => (a.1.set m.2.1 (value m), a.2.1 ++ [⟨kind, m.1, value m⟩], a.2.2)) a
    r.1.length = a.1.length ∧ r.2.2 = a.2.2 ∧
      (∀ d, d ∉ l.map (·.2.1) → amt r.1 d = amt a.1 d) ∧
      (∀ d x, d ∈ l.map (·.2.1) → d < a.1.length → (∀ m ∈ l, m.2.1 = d → value m = x) → amt r.1 d = x) := by
  induction l generalizing a with
  | nil => simp
  | cons m l ih =>
    simp only [List.foldl_cons]
    obtain ⟨len, cnt, same, set_⟩ := ih (a.1.set m.2.1 (value m), a.2.1 ++ [⟨kind, m.1, value m⟩], a.2.2)
    refine ⟨by simpa using len, cnt, fun d hd => ?_, fun d x hd lt h => ?_⟩
    · simp only [List.map_cons, List.mem_cons, not_or] at hd
      rw [same d hd.2]
      simp only [amt_set]
      rw [ite_eq_right (by omega)]
    · by_cases c : d ∈ l.map (·.2.1)
      · exact set_ d x c (by simpa using lt) fun m' hm' => h m' (List.mem_cons_of_mem _ hm')
      · rw [same d c]
        simp only [List.map_cons, List.mem_cons] at hd
        rcases hd with hd | hd
        · simp only [amt_set]
          rw [ite_eq_left ⟨hd.symm, by omega⟩]
          exact h m (by simp) hd.symm
        · exact absurd hd c

theorem firstMin_mem {α : Type} {key : α → Nat} {l : List α} {x : α} (h : firstMin key l = some x) :
    x ∈ l := by
  induction l generalizing x with
  | nil => simp [firstMin] at h
  | cons a l ih =>
    simp only [firstMin] at h
    split at h
    · simp only [Option.some.injEq] at h; simp [h]
    · rename_i y ey
      split at h
      · simp only [Option.some.injEq] at h
        subst h
        exact List.mem_cons_of_mem _ (ih ey)
      · simp only [Option.some.injEq] at h; simp [h]

theorem firstMin_some {α : Type} (key : α → Nat) {l : List α} (h : l ≠ []) :
    ∃ x, firstMin key l = some x := by
  cases l with
  | nil => exact absurd rfl h
  | cons a l =>
    simp only [firstMin]
    split
    · exact ⟨_, rfl⟩
    · split <;> exact ⟨_, rfl⟩

/-! The branches of `grant`. -/

theorem Node.grant_zero {n : Node} {sh : Shape} {tasks : Nat} {low : Vec} {acc : Partial}
    {g : ShapeGres} (h : perNode g.count g.per tasks = 0) : n.grant sh tasks low acc g = acc := by
  simp [Node.grant, h]

theorem Node.grant_counted {n : Node} {sh : Shape} {tasks : Nat} {low : Vec} {acc : Partial}
    {g : ShapeGres} (h : perNode g.count g.per tasks ≠ 0) (e : n.isCounted g.kind = true) :
    n.grant sh tasks low acc g = ((n.matchingCounts g.kind g.model).foldl (countStep g.kind low)
      (perNode g.count g.per tasks, acc)).2 := by
  simp only [Node.grant, beq_iff_eq, ite_eq_right h, e, ite_true]

theorem Node.grant_exclusive {n : Node} {sh : Shape} {tasks : Nat} {low : Vec} {acc : Partial}
    {g : ShapeGres} (e : n.isCounted g.kind = false) (ex : sh.exclusive = true) :
    n.grant sh tasks low acc g = acc := by
  simp [Node.grant, e, ex]

theorem Node.grant_share {n : Node} {sh : Shape} {tasks : Nat} {low : Vec} {acc : Partial}
    {g : ShapeGres} (h : perNode g.count g.per tasks ≠ 0) (e : n.isCounted g.kind = false)
    (ex : sh.exclusive = false) (share : n.isShare g.kind = true) :
    n.grant sh tasks low acc g
      = match firstMin (fun m => amt low m.2.1) ((n.matching g.kind g.model true).filter
            fun m => perNode g.count g.per tasks ≤ amt low m.2.1) with
        | some m => (acc.1.set m.2.1 (perNode g.count g.per tasks),
            acc.2.1 ++ [⟨g.kind, m.1, perNode g.count g.per tasks⟩], acc.2.2)
        | none => acc := by
  simp only [Node.grant, beq_iff_eq, ite_eq_right h, e, ex, Bool.false_eq_true, ite_false, share,
    ite_true]

theorem Node.grant_whole {n : Node} {sh : Shape} {tasks : Nat} {low : Vec} {acc : Partial}
    {g : ShapeGres} (h : perNode g.count g.per tasks ≠ 0) (e : n.isCounted g.kind = false)
    (ex : sh.exclusive = false) (share : n.isShare g.kind = false) :
    n.grant sh tasks low acc g
      = (((n.matching g.kind g.model false).filter fun m => amt low m.2.1 == m.2.2).take
          (perNode g.count g.per tasks)).foldl
          (fun a m => (a.1.set m.2.1 m.2.2, a.2.1 ++ [⟨g.kind, m.1, m.2.2⟩], a.2.2)) acc := by
  simp only [Node.grant, beq_iff_eq, ite_eq_right h, e, ex, Bool.false_eq_true, ite_false, share]

/-- A grant changes only dimensions the request can be served from, and keeps lengths. -/
theorem Node.grant_frame {n : Node} {sh : Shape} {tasks : Nat} {low : Vec} {acc : Partial}
    {g : ShapeGres} :
    (n.grant sh tasks low acc g).1.length = acc.1.length ∧
      ∀ d, ¬ n.Touch g d → amt (n.grant sh tasks low acc g).1 d = amt acc.1 d := by
  by_cases nz : perNode g.count g.per tasks = 0
  · rw [Node.grant_zero nz]; exact ⟨rfl, fun _ _ => rfl⟩
  cases e : n.isCounted g.kind with
  | true =>
    rw [Node.grant_counted nz e]
    obtain ⟨a, _, c, _⟩ := countFill_frame g.kind low (n.matchingCounts g.kind g.model)
      (perNode g.count g.per tasks) acc
    refine ⟨a, fun d hd => c d fun m => hd ?_⟩
    simp only [Node.Touch, e, ite_true]
    exact m
  | false =>
    cases ex : sh.exclusive
    case true => rw [Node.grant_exclusive e ex]; exact ⟨rfl, fun _ _ => rfl⟩
    cases share : n.isShare g.kind
    case false =>
      rw [Node.grant_whole nz e ex share]
      obtain ⟨len, _, same, _⟩ := foldl_set_spec g.kind (fun m => m.2.2)
        (((n.matching g.kind g.model false).filter fun m => amt low m.2.1 == m.2.2).take
          (perNode g.count g.per tasks)) acc
      refine ⟨len, fun d hd => same d fun c => hd ?_⟩
      simp only [Node.Touch, e, share, Bool.false_eq_true, ite_false]
      obtain ⟨m, hm, rfl⟩ := List.mem_map.mp c
      exact List.mem_map.mpr ⟨m, (List.mem_filter.mp (List.mem_of_mem_take hm)).1, rfl⟩
    case true =>
      rw [Node.grant_share nz e ex share]
      split
      · rename_i m f
        have mm := (List.mem_filter.mp (firstMin_mem f)).1
        refine ⟨by simp, fun d hd => ?_⟩
        simp only [Node.Touch, e, share, Bool.false_eq_true, ite_false] at hd
        simp only [amt_set]
        rw [ite_eq_right]
        rintro ⟨rfl, _⟩
        exact hd (List.mem_map.mpr ⟨m, mm, rfl⟩)
      · exact ⟨rfl, fun _ _ => rfl⟩

theorem Node.grants_frame {n : Node} {sh : Shape} {tasks : Nat} {low : Vec} (l : List ShapeGres)
    (acc : Partial) :
    (l.foldl (n.grant sh tasks low) acc).1.length = acc.1.length ∧
      ∀ d, (∀ g ∈ l, ¬ n.Touch g d) → amt (l.foldl (n.grant sh tasks low) acc).1 d = amt acc.1 d := by
  induction l generalizing acc with
  | nil => exact ⟨rfl, fun _ _ => rfl⟩
  | cons g l ih =>
    simp only [List.foldl_cons]
    obtain ⟨a, b⟩ := ih (n.grant sh tasks low acc g)
    obtain ⟨c, e⟩ := Node.grant_frame (n := n) (sh := sh) (tasks := tasks) (low := low) (acc := acc) (g := g)
    refine ⟨a.trans c, fun d h => ?_⟩
    rw [b d fun x hx => h x (List.mem_cons_of_mem _ hx), e d (h g (by simp))]

/-- A grant stays within what was free. -/
theorem Node.grant_le {n : Node} (w : n.WF) {sh : Shape} {tasks : Nat} {low : Vec} {acc : Partial}
    (len : acc.1.length = n.cap.length) (le : VLe acc.1 low) (g : ShapeGres) :
    VLe (n.grant sh tasks low acc g).1 low := by
  by_cases nz : perNode g.count g.per tasks = 0
  · rw [Node.grant_zero nz]; exact le
  cases e : n.isCounted g.kind with
  | true =>
    rw [Node.grant_counted nz e]
    exact (countFill_frame g.kind low (n.matchingCounts g.kind g.model)
      (perNode g.count g.per tasks) acc).2.2.2 le
  | false =>
    cases ex : sh.exclusive
    case true => rw [Node.grant_exclusive e ex]; exact le
    cases share : n.isShare g.kind
    case true =>
      rw [Node.grant_share nz e ex share]
      split
      · rename_i m f
        have room := (List.mem_filter.mp (firstMin_mem f)).2
        simp only [decide_eq_true_eq] at room
        intro d
        simp only [amt_set]
        split
        · rename_i c; rw [← c.1]; exact room
        · exact le d
      · exact le
    case false =>
      rw [Node.grant_whole nz e ex share]
      intro d
      obtain ⟨_, _, same, set_⟩ := foldl_set_spec g.kind (fun m => m.2.2)
        (((n.matching g.kind g.model false).filter fun m => amt low m.2.1 == m.2.2).take
          (perNode g.count g.per tasks)) acc
      by_cases c : d ∈ (((n.matching g.kind g.model false).filter
          fun m => amt low m.2.1 == m.2.2).take (perNode g.count g.per tasks)).map (·.2.1)
      · obtain ⟨m, hm, e1⟩ := List.mem_map.mp c
        have mf := List.mem_filter.mp (List.mem_of_mem_take hm)
        have free := mf.2
        simp only [beq_iff_eq] at free
        have lt : d < acc.1.length := by
          rw [len, ← e1]; exact (Node.matching_units w mf.1).2.2.2
        rw [set_ d (amt low d) c lt]
        · exact Nat.le_refl _
        · intro m' hm' e2
          have mf' := List.mem_filter.mp (List.mem_of_mem_take hm')
          have free' := mf'.2
          simp only [beq_iff_eq] at free'
          rw [← e2]
          exact free'.symm
      · rw [same d c]; exact le d

/-- The vector `demand` starts from. -/
theorem Node.demandBase_spec {n : Node} (w : n.WF) (sh : Shape) (tasks : Nat) :
    (n.demandBase sh tasks).1.length = n.cap.length ∧
      amt (n.demandBase sh tasks).1 CORES = n.coresFor sh tasks ∧
      amt (n.demandBase sh tasks).1 MEM = n.memFor sh tasks (n.coresFor sh tasks) ∧
      (∀ d, 2 ≤ d → sh.exclusive = false → amt (n.demandBase sh tasks).1 d = 0) ∧
      (∀ d, 2 ≤ d → d < 2 + n.counts.length → amt (n.demandBase sh tasks).1 d = 0) ∧
      (sh.exclusive = true → ∀ i dev, n.devices[i]? = some dev →
        amt (n.demandBase sh tasks).1 (2 + n.counts.length + i) = dev.units) := by
  have len : 2 ≤ n.cap.length := by rw [w.cap_len]; omega
  -- The part that every demand has.
  have base : ∀ v, v = ((List.replicate n.cap.length 0).set CORES (n.coresFor sh tasks)).set MEM
        (n.memFor sh tasks (n.coresFor sh tasks)) →
      v.length = n.cap.length ∧ amt v CORES = n.coresFor sh tasks ∧
        amt v MEM = n.memFor sh tasks (n.coresFor sh tasks) ∧ ∀ d, 2 ≤ d → amt v d = 0 := by
    rintro v rfl
    refine ⟨by simp, ?_, ?_, fun d hd => ?_⟩
    · rw [amt_set, ite_eq_right (fun h => by have := h.1; simp only [CORES, MEM] at this; omega), amt_set,
        ite_eq_left ⟨rfl, by simp only [List.length_replicate, CORES]; omega⟩]
    · rw [amt_set, ite_eq_left ⟨rfl, by simp only [List.length_set, List.length_replicate, MEM]; omega⟩]
    · rw [amt_set, ite_eq_right (fun h => by have := h.1; simp only [MEM] at this; omega), amt_set,
        ite_eq_right (fun h => by have := h.1; simp only [CORES] at this; omega), amt_replicate_zero]
  obtain ⟨l0, c0, m0, z0⟩ := base _ rfl
  unfold Node.demandBase
  simp only
  split
  · rename_i ex
    -- Every device, one `set` each.
    have run : ∀ (l : List (Device × Nat)) (a : Partial),
        let r := l.foldl (fun a p => (a.1.set (2 + n.counts.length + p.2) p.1.units,
          a.2.1 ++ [⟨p.1.kind, p.2, p.1.units⟩], a.2.2)) a
        r.1.length = a.1.length ∧
          (∀ d, (∀ p ∈ l, d ≠ 2 + n.counts.length + p.2) → amt r.1 d = amt a.1 d) ∧
          (∀ i x, (∃ p ∈ l, p.2 = i) → (∀ p ∈ l, p.2 = i → p.1.units = x) →
            2 + n.counts.length + i < a.1.length → amt r.1 (2 + n.counts.length + i) = x) := by
      intro l
      induction l with
      | nil => intro a; simp
      | cons q l ih =>
        intro a
        simp only [List.foldl_cons]
        obtain ⟨a1, a2, a3⟩ := ih (a.1.set (2 + n.counts.length + q.2) q.1.units,
          a.2.1 ++ [⟨q.1.kind, q.2, q.1.units⟩], a.2.2)
        refine ⟨by simpa using a1, fun d h => ?_, fun i x ex' all lt => ?_⟩
        · rw [a2 d fun p hp => h p (List.mem_cons_of_mem _ hp)]
          simp only [amt_set]
          rw [ite_eq_right]
          have := h q (by simp)
          omega
        · by_cases c : ∃ p ∈ l, p.2 = i
          · exact a3 i x c (fun p hp => all p (List.mem_cons_of_mem _ hp)) (by simpa using lt)
          · obtain ⟨p, hp, e⟩ := ex'
            rcases List.mem_cons.mp hp with rfl | hp
            · rw [a2]
              · simp only [amt_set]
                rw [ite_eq_left ⟨by omega, by omega⟩]
                exact all p (by simp) e
              · intro p' hp' e'
                exact c ⟨p', hp', by omega⟩
            · exact absurd ⟨p, hp, e⟩ c
    obtain ⟨r1, r2, r3⟩ := run n.devices.zipIdx
      (((List.replicate n.cap.length 0).set CORES (n.coresFor sh tasks)).set MEM
        (n.memFor sh tasks (n.coresFor sh tasks)), [], [])
    have below : ∀ d, d < 2 + n.counts.length → ∀ p ∈ n.devices.zipIdx, d ≠ 2 + n.counts.length + p.2 :=
      fun d h p _ => by omega
    refine ⟨r1.trans l0, ?_, ?_, fun d _ c => ?_, fun d hd h => ?_, fun _ i dev hdev => ?_⟩
    · rw [r2 CORES (below _ (by simp only [CORES]; omega))]; exact c0
    · rw [r2 MEM (below _ (by simp only [MEM]; omega))]; exact m0
    · rw [ex] at c; cases c
    · rw [r2 d (below d h)]; exact z0 d hd
    · have lt := (List.getElem?_eq_some_iff.mp hdev).1
      refine r3 i dev.units ⟨(dev, i), List.mem_zipIdx_iff_getElem?.mpr hdev, rfl⟩ (fun p hp e => ?_) ?_
      · have := List.mem_zipIdx_iff_getElem?.mp hp
        rw [e, hdev] at this
        rw [Option.some.inj this]
      · simp only
        rw [l0, w.cap_len]; omega
  · rename_i ex
    exact ⟨l0, c0, m0, fun d hd _ => z0 d hd, fun d hd _ => z0 d hd, fun c => absurd c ex⟩

/-- A node with all of its cores free is free altogether: every job holds at least one
core. -/
def Node.Idle (n : Node) (low : Vec) : Prop := amt n.cap CORES ≤ amt low CORES → VLe n.cap low

/-- What a job is given was free. -/
theorem Node.demand_le {n : Node} (w : n.WF) {sh : Shape} {tasks : Nat} {low : Vec}
    (idle : sh.exclusive = true → n.Idle low) (h : n.fits sh tasks low = true) :
    VLe (n.demand sh tasks low).amount low := by
  obtain ⟨blen, bc, bm, bz, bzc, bdev⟩ := Node.demandBase_spec w sh tasks
  obtain ⟨fc, fm, _, _⟩ := Node.fits_iff.mp h
  show VLe (sh.gres.foldl (n.grant sh tasks low) (n.demandBase sh tasks)).1 low
  have step : ∀ (l : List ShapeGres) (acc : Partial), acc.1.length = n.cap.length → VLe acc.1 low →
      VLe (l.foldl (n.grant sh tasks low) acc).1 low := by
    intro l
    induction l with
    | nil => intro acc _ h; exact h
    | cons g l ih =>
      intro acc len le
      simp only [List.foldl_cons]
      exact ih _ (Node.grant_frame.1.trans len) (Node.grant_le w len le g)
  refine step sh.gres _ blen fun d => ?_
  -- The starting vector is within `low`.
  by_cases c0 : d = CORES
  · subst c0; rw [bc]; exact fc
  by_cases c1 : d = MEM
  · subst c1; rw [bm]; exact Nat.le_trans fm (Nat.min_le_left _ _)
  have d2 : 2 ≤ d := by simp only [CORES] at c0; simp only [MEM] at c1; omega
  cases ex : sh.exclusive
  · rw [bz d d2 ex]; exact Nat.zero_le _
  by_cases cc : d < 2 + n.counts.length
  · rw [bzc d d2 cc]; exact Nat.zero_le _
  by_cases cd : d < n.cap.length
  · have : d = 2 + n.counts.length + (d - (2 + n.counts.length)) := by omega
    have lt : d - (2 + n.counts.length) < n.devices.length := by rw [w.cap_len] at cd; omega
    rw [this, bdev ex _ _ (List.getElem?_eq_getElem lt)]
    rw [← w.dev_cap _ _ (List.getElem?_eq_getElem lt)]
    exact idle ex (Nat.le_trans (Node.cap_le_coresFor ex tasks) fc) _
  · have : amt (n.demandBase sh tasks).1 d = 0 := by
      simp only [amt, List.getD_eq_getElem?_getD]
      rw [List.getElem?_eq_none (by omega)]
      rfl
    omega

/-- The dimensions of one request hold exactly what its own grant put there, on top of the
starting vector. -/
theorem Node.grant_value {n : Node} {sh : Shape} {tasks : Nat} {low : Vec} (clean : n.Clean sh)
    {pre post : List ShapeGres} {g : ShapeGres} (split : sh.gres = pre ++ g :: post) :
    (pre.foldl (n.grant sh tasks low) (n.demandBase sh tasks)).1.length
        = (n.demandBase sh tasks).1.length ∧
      (∀ d, n.Touch g d → amt (pre.foldl (n.grant sh tasks low) (n.demandBase sh tasks)).1 d
        = amt (n.demandBase sh tasks).1 d) ∧
      (∀ d, n.Touch g d → amt (sh.gres.foldl (n.grant sh tasks low) (n.demandBase sh tasks)).1 d
        = amt (n.grant sh tasks low (pre.foldl (n.grant sh tasks low) (n.demandBase sh tasks)) g).1 d) := by
  have pw : (pre ++ g :: post).Pairwise fun g h => ∀ d, ¬ (n.Touch g d ∧ n.Touch h d) := split ▸ clean
  rw [List.pairwise_append, List.pairwise_cons] at pw
  obtain ⟨_, ⟨after, _⟩, before⟩ := pw
  refine ⟨(Node.grants_frame pre _).1, fun d t => ?_, fun d t => ?_⟩
  · exact (Node.grants_frame pre _).2 d fun x hx tx => before x hx g (by simp) d ⟨tx, t⟩
  · rw [split, List.foldl_append, List.foldl_cons]
    exact (Node.grants_frame post _).2 d fun x hx tx => after x hx d ⟨t, tx⟩

/-- For an exclusive job no request changes what is taken of a device: it has them all. -/
theorem Node.grants_exclusive {n : Node} (w : n.WF) {sh : Shape} (ex : sh.exclusive = true)
    {tasks : Nat} {low : Vec} {d : Nat} (hd : 2 + n.counts.length ≤ d) (l : List ShapeGres)
    (acc : Partial) : amt (l.foldl (n.grant sh tasks low) acc).1 d = amt acc.1 d := by
  induction l generalizing acc with
  | nil => rfl
  | cons g l ih =>
    rw [List.foldl_cons, ih]
    by_cases nz : perNode g.count g.per tasks = 0
    · rw [Node.grant_zero nz]
    cases e : n.isCounted g.kind with
    | true =>
      rw [Node.grant_counted nz e]
      refine (countFill_frame g.kind low (n.matchingCounts g.kind g.model) _ acc).2.2.1 d fun m => ?_
      obtain ⟨x, hx, rfl⟩ := List.mem_map.mp m
      have := Node.matchingCounts_dim w hx
      omega
    | false => rw [Node.grant_exclusive e ex]

/-- What a job is given is enough for it. -/
theorem Node.fits_demand {n : Node} (w : n.WF) {sh : Shape} (clean : n.Clean sh) {tasks : Nat}
    {low : Vec} (cap : VLe low n.cap) (h : n.fits sh tasks low = true) :
    n.fits sh tasks (n.demand sh tasks low).amount = true := by
  obtain ⟨blen, bc, bm, bz, bzc, bdev⟩ := Node.demandBase_spec w sh tasks
  obtain ⟨_, fm, fg, _⟩ := Node.fits_iff.mp h
  have amount : (n.demand sh tasks low).amount
      = (sh.gres.foldl (n.grant sh tasks low) (n.demandBase sh tasks)).1 := rfl
  rw [amount, Node.fits_iff]
  -- Cores and memory are never touched by a grant.
  have low_dims : ∀ d, d < 2 → amt (sh.gres.foldl (n.grant sh tasks low) (n.demandBase sh tasks)).1 d
      = amt (n.demandBase sh tasks).1 d := fun d hd =>
    (Node.grants_frame sh.gres _).2 d fun g _ t => by have := (Node.touch_bounds w t).1; omega
  have devices : sh.exclusive = true → n.devicesFree
      (sh.gres.foldl (n.grant sh tasks low) (n.demandBase sh tasks)).1 = true := by
    intro ex
    refine Node.devicesFree_iff.mpr fun d a b => ?_
    rw [Node.grants_exclusive w ex a]
    have at_ : d = 2 + n.counts.length + (d - (2 + n.counts.length)) := by omega
    have lt : d - (2 + n.counts.length) < n.devices.length := by omega
    have dev := List.getElem?_eq_getElem lt
    rw [at_, bdev ex _ _ dev, w.dev_cap _ _ dev]
    exact Nat.le_refl _
  refine ⟨?_, ?_, fun g hg => ?_, devices⟩
  · rw [low_dims CORES (by decide), bc]; exact Nat.le_refl _
  · rw [low_dims MEM (by decide), bm]
    exact Nat.le_min.mpr ⟨Nat.le_refl _, Nat.le_trans fm (Nat.min_le_right _ _)⟩
  obtain ⟨pre, post, split⟩ := List.append_of_mem hg
  obtain ⟨plen0, earlier, value⟩ := Node.grant_value (tasks := tasks) (low := low) clean split
  have plen : (pre.foldl (n.grant sh tasks low) (n.demandBase sh tasks)).1.length = n.cap.length :=
    plen0.trans blen
  have gfit := fg g hg
  unfold Node.fitsGres at gfit ⊢
  simp only at gfit ⊢
  split
  · rfl
  rename_i nz
  have nz' : perNode g.count g.per tasks ≠ 0 := by simpa using nz
  rw [ite_eq_right nz] at gfit
  split
  · -- Counted: what the loop took adds up to what was wanted.
    rename_i counted
    rw [ite_eq_left counted] at gfit
    simp only [decide_eq_true_eq] at gfit ⊢
    have touched : ∀ m ∈ n.matchingCounts g.kind g.model, n.Touch g m.2 := fun m hm => by
      simp only [Node.Touch, counted, ite_true]
      exact List.mem_map.mpr ⟨m, hm, rfl⟩
    have zero : ∀ m ∈ n.matchingCounts g.kind g.model,
        amt (pre.foldl (n.grant sh tasks low) (n.demandBase sh tasks)).1 m.2 = 0 := fun m hm => by
      have d := Node.matchingCounts_dim w hm
      rw [earlier _ (touched m hm)]
      exact bzc _ d.1 d.2.1
    obtain ⟨r1, r2⟩ := countFill_total g.kind low (n.matchingCounts g.kind g.model)
      (perNode g.count g.per tasks) (pre.foldl (n.grant sh tasks low) (n.demandBase sh tasks))
      (n.matchingCounts_nodup _ _)
      (fun m hm => by rw [plen]; exact (Node.matchingCounts_dim w hm).2.2) zero
    have all : ∀ m ∈ n.matchingCounts g.kind g.model,
        amt (sh.gres.foldl (n.grant sh tasks low) (n.demandBase sh tasks)).1 m.2
          = amt ((n.matchingCounts g.kind g.model).foldl (countStep g.kind low)
              (perNode g.count g.per tasks,
                pre.foldl (n.grant sh tasks low) (n.demandBase sh tasks))).2.1 m.2 := fun m hm => by
      rw [value _ (touched m hm), Node.grant_counted nz' counted]
    rw [List.map_congr_left all]
    omega
  rename_i counted
  have counted' : n.isCounted g.kind = false := by simpa using counted
  rw [ite_eq_right counted] at gfit
  -- Exclusive jobs keep every device; others get what the grant chose.
  have touched : ∀ m ∈ n.matching g.kind g.model (n.isShare g.kind), n.Touch g m.2.1 := fun m hm => by
    simp only [Node.Touch, counted', Bool.false_eq_true, ite_false]
    exact List.mem_map.mpr ⟨m, hm, rfl⟩
  have all_devices : sh.exclusive = true → ∀ m ∈ n.matching g.kind g.model (n.isShare g.kind),
      amt (sh.gres.foldl (n.grant sh tasks low) (n.demandBase sh tasks)).1 m.2.1 = m.2.2 := by
    intro ex m hm
    rw [value _ (touched m hm), Node.grant_exclusive counted' ex, earlier _ (touched m hm)]
    obtain ⟨d, hd, _, e1, e2⟩ := Node.mem_matching.mp hm
    rw [e1, e2]
    exact bdev ex _ _ hd
  unfold Node.devicesFit at gfit ⊢
  split
  · rename_i share
    rw [ite_eq_left share] at gfit
    obtain ⟨m, hm, room⟩ := List.any_eq_true.mp gfit
    simp only [decide_eq_true_eq] at room
    cases ex : sh.exclusive
    · -- The chosen device holds exactly the count.
      have ne : (n.matching g.kind g.model true).filter
          (fun m => decide (perNode g.count g.per tasks ≤ amt low m.2.1)) ≠ [] :=
        List.ne_nil_of_mem (List.mem_filter.mpr ⟨hm, by simpa using room⟩)
      obtain ⟨x, ex'⟩ := firstMin_some (fun m => amt low m.2.1) ne
      have xm := (List.mem_filter.mp (firstMin_mem ex')).1
      refine List.any_eq_true.mpr ⟨x, xm, ?_⟩
      simp only [decide_eq_true_eq]
      rw [value _ (touched x (by rw [share]; exact xm)), Node.grant_share nz' counted' ex share, ex']
      simp only [amt_set]
      rw [ite_eq_left ⟨trivial, by rw [plen]; exact (Node.matching_units w xm).2.2.2⟩]
      exact Nat.le_refl _
    · refine List.any_eq_true.mpr ⟨m, hm, ?_⟩
      simp only [decide_eq_true_eq]
      rw [all_devices ex m (by rw [share]; exact hm)]
      have u := (Node.matching_units w hm).1
      have := cap m.2.1
      omega
  · rename_i share
    have share' : n.isShare g.kind = false := by simpa using share
    rw [ite_eq_right share] at gfit
    simp only [decide_eq_true_eq] at gfit ⊢
    cases ex : sh.exclusive
    · -- The first `count` free devices are handed out whole.
      let free := (n.matching g.kind g.model false).filter fun m => amt low m.2.1 == m.2.2
      let chosen := free.take (perNode g.count g.per tasks)
      have size : chosen.length = perNode g.count g.per tasks := by
        simp only [chosen, List.length_take]; exact Nat.min_eq_left gfit
      have kept : ∀ m ∈ chosen,
          amt (sh.gres.foldl (n.grant sh tasks low) (n.demandBase sh tasks)).1 m.2.1 = m.2.2 := by
        intro m hm
        have mf := List.mem_filter.mp (List.mem_of_mem_take hm)
        rw [value _ (touched m (by rw [share']; exact mf.1)), Node.grant_whole nz' counted' ex share']
        obtain ⟨_, _, _, set_⟩ := foldl_set_spec g.kind (fun m => m.2.2) chosen
          (pre.foldl (n.grant sh tasks low) (n.demandBase sh tasks))
        refine set_ m.2.1 m.2.2 (List.mem_map.mpr ⟨m, hm, rfl⟩)
          (by rw [plen]; exact (Node.matching_units w mf.1).2.2.2) fun m' hm' e2 => ?_
        have mf' := List.mem_filter.mp (List.mem_of_mem_take hm')
        have a := (Node.matching_units w mf'.1).1
        have b := (Node.matching_units w mf.1).1
        rw [e2] at a
        omega
      have sub : chosen.Sublist (n.matching g.kind g.model false) :=
        (List.take_sublist _ _).trans List.filter_sublist
      have := (sub.filter fun m =>
        amt (sh.gres.foldl (n.grant sh tasks low) (n.demandBase sh tasks)).1 m.2.1 == m.2.2).length_le
      rw [List.filter_eq_self.mpr (fun m hm => by simpa using kept m hm), size] at this
      exact this
    · refine Nat.le_trans gfit (length_filter_mono fun m hm _ => ?_)
      simp only [beq_iff_eq]
      exact all_devices ex m (by rw [share']; exact hm)

theorem Node.demand_cores {n : Node} (w : n.WF) (sh : Shape) (tasks : Nat) (low : Vec) :
    amt (n.demand sh tasks low).amount CORES = n.coresFor sh tasks := by
  have := (Node.grants_frame (n := n) (sh := sh) (tasks := tasks) (low := low) sh.gres
    (n.demandBase sh tasks)).2 CORES fun g _ t => by
      have := (Node.touch_bounds w t).1
      simp only [CORES] at this
      omega
  exact this.trans (Node.demandBase_spec w sh tasks).2.1

/-! ## The record of an allocation -/

/-- What the recorded counted resources add up to in dimension `d`. -/
def countSum (l : List CountAlloc) (d : Nat) : Nat :=
  ((l.filter fun c => 2 + c.item == d).map (·.units)).sum

/-- What the recorded devices add up to in dimension `d`. -/
def deviceSum (n : Node) (l : List DevAlloc) (d : Nat) : Nat :=
  ((l.filter fun x => 2 + n.counts.length + x.device == d).map (·.units)).sum

theorem countSum_append (l m : List CountAlloc) (d : Nat) :
    countSum (l ++ m) d = countSum l d + countSum m d := by
  simp [countSum, List.filter_append, List.sum_append]

theorem deviceSum_append (n : Node) (l m : List DevAlloc) (d : Nat) :
    deviceSum n (l ++ m) d = deviceSum n l d + deviceSum n m d := by
  simp [deviceSum, List.filter_append, List.sum_append]

/-- Adding records one at a time to a vector. -/
theorem foldl_add {α : Type} (key : α → Nat) (units : α → Nat) (l : List α) (v : Vec) (d : Nat)
    (hd : d < v.length) :
    amt (l.foldl (fun v c => v.set (key c) (amt v (key c) + units c)) v) d
      = amt v d + ((l.filter fun c => key c == d).map units).sum ∧
    (l.foldl (fun v c => v.set (key c) (amt v (key c) + units c)) v).length = v.length := by
  induction l generalizing v with
  | nil => simp
  | cons c l ih =>
    simp only [List.foldl_cons]
    obtain ⟨a, b⟩ := ih (v.set (key c) (amt v (key c) + units c)) (by simpa using hd)
    refine ⟨?_, by rw [b]; simp⟩
    rw [a, amt_set]
    by_cases e : key c = d
    · rw [ite_eq_left ⟨e, by omega⟩, List.filter_cons_of_pos (by simpa using e)]
      simp only [List.map_cons, List.sum_cons, e]
      omega
    · rw [ite_eq_right (fun h => e h.1), List.filter_cons_of_neg (by simpa using e)]

/-- The vector built by `demand` is its cores and memory plus what the records say. -/
def Recorded (n : Node) (base : Vec) (p : Partial) : Prop :=
  p.1.length = n.cap.length ∧
    ∀ d, d < n.cap.length → amt p.1 d = amt base d + countSum p.2.2 d + deviceSum n p.2.1 d

theorem Recorded.set_count {n : Node} {base : Vec} {p : Partial} (h : Recorded n base p)
    {d x : Nat} (zero : amt p.1 d = 0) {c : CountAlloc} (at_ : 2 + c.item = d) (units : c.units = x) :
    Recorded n base (p.1.set d x, p.2.1, p.2.2 ++ [c]) := by
  refine ⟨by simpa using h.1, fun e he => ?_⟩
  have := h.2 e he
  have one : countSum [c] e = if d = e then x else 0 := by
    simp only [countSum, List.filter_cons, List.filter_nil, at_, beq_iff_eq]
    split <;> simp [units]
  simp only [countSum_append, one, amt_set]
  by_cases c' : d = e
  · subst c'
    rw [ite_eq_left ⟨rfl, by rw [h.1]; exact he⟩, ite_eq_left rfl]
    omega
  · rw [ite_eq_right (fun h => c' h.1), ite_eq_right c']
    omega

theorem Recorded.set_device {n : Node} {base : Vec} {p : Partial} (h : Recorded n base p)
    {d x : Nat} (zero : amt p.1 d = 0) {a : DevAlloc} (at_ : 2 + n.counts.length + a.device = d)
    (units : a.units = x) : Recorded n base (p.1.set d x, p.2.1 ++ [a], p.2.2) := by
  refine ⟨by simpa using h.1, fun e he => ?_⟩
  have := h.2 e he
  have one : deviceSum n [a] e = if d = e then x else 0 := by
    simp only [deviceSum, List.filter_cons, List.filter_nil, at_, beq_iff_eq]
    split <;> simp [units]
  simp only [deviceSum_append, one, amt_set]
  by_cases c' : d = e
  · subst c'
    rw [ite_eq_left ⟨rfl, by rw [h.1]; exact he⟩, ite_eq_left rfl]
    omega
  · rw [ite_eq_right (fun h => c' h.1), ite_eq_right c']
    omega

theorem Node.matching_nodup (n : Node) (kind : Nat) (model : Option String) (shared : Bool) :
    ((n.matching kind model shared).map (·.2.1)).Nodup := by
  unfold Node.matching
  rw [List.map_map]
  have idx : (n.devices.zipIdx.map Prod.snd).Nodup := by
    rw [List.zipIdx_map_snd]
    exact List.nodup_range'
  have sub : ((n.devices.zipIdx.filter fun p => p.1.serves kind model shared).map Prod.snd).Nodup :=
    idx.sublist (List.filter_sublist.map _)
  have := List.Pairwise.map (R := fun a b : Nat => a ≠ b) (S := fun a b : Nat => a ≠ b)
    (fun x => 2 + n.counts.length + x) (fun a b h => by omega) sub
  rw [List.map_map] at this
  exact this

theorem countFill_recorded {n : Node} {base : Vec} (kind : Nat) (low : Vec)
    (l : List (Nat × Nat)) (left : Nat) (acc : Partial) (recd : Recorded n base acc)
    (zero : ∀ m ∈ l, amt acc.1 m.2 = 0) (dims : ∀ m ∈ l, 2 + m.1 = m.2)
    (nd : (l.map (·.2)).Nodup) : Recorded n base (l.foldl (countStep kind low) (left, acc)).2 := by
  induction l generalizing left acc with
  | nil => exact recd
  | cons m l ih =>
    rw [List.map_cons, List.nodup_cons] at nd
    simp only [List.foldl_cons]
    have other : ∀ x ∈ l, x.2 ≠ m.2 := fun x hx e => nd.1 (List.mem_map.mpr ⟨x, hx, e⟩)
    by_cases c : 0 < min left (amt low m.2)
    · have step : countStep kind low (left, acc) m
          = (left - min left (amt low m.2), (acc.1.set m.2 (min left (amt low m.2)), acc.2.1,
              acc.2.2 ++ [⟨kind, m.1, min left (amt low m.2)⟩])) := by
        simp only [countStep, ite_eq_left c]
      rw [step]
      refine ih _ _ (recd.set_count (zero m (by simp)) (dims m (by simp)) rfl) (fun x hx => ?_)
        (fun x hx => dims x (List.mem_cons_of_mem _ hx)) nd.2
      simp only [amt_set]
      rw [ite_eq_right (fun h => other x hx h.1.symm)]
      exact zero x (List.mem_cons_of_mem _ hx)
    · have step : countStep kind low (left, acc) m = (left, acc) := by
        simp only [countStep, ite_eq_right c]
      rw [step]
      exact ih _ _ recd (fun x hx => zero x (List.mem_cons_of_mem _ hx))
        (fun x hx => dims x (List.mem_cons_of_mem _ hx)) nd.2

theorem deviceFill_recorded {β : Type} {n : Node} {base : Vec} (kind : β → Nat)
    (f : β → Nat × Nat × Nat) (l : List β) (acc : Partial) (recd : Recorded n base acc)
    (zero : ∀ x ∈ l, amt acc.1 (f x).2.1 = 0)
    (dims : ∀ x ∈ l, 2 + n.counts.length + (f x).1 = (f x).2.1)
    (nd : (l.map fun x => (f x).2.1).Nodup) :
    Recorded n base (l.foldl (fun a x => (a.1.set (f x).2.1 (f x).2.2,
      a.2.1 ++ [⟨kind x, (f x).1, (f x).2.2⟩], a.2.2)) acc) := by
  induction l generalizing acc with
  | nil => exact recd
  | cons m l ih =>
    rw [List.map_cons, List.nodup_cons] at nd
    simp only [List.foldl_cons]
    have other : ∀ x ∈ l, (f x).2.1 ≠ (f m).2.1 := fun x hx e => nd.1 (List.mem_map.mpr ⟨x, hx, e⟩)
    refine ih _ (recd.set_device (zero m (by simp)) (dims m (by simp)) rfl) (fun x hx => ?_)
      (fun x hx => dims x (List.mem_cons_of_mem _ hx)) nd.2
    simp only [amt_set]
    rw [ite_eq_right (fun h => other x hx h.1.symm)]
    exact zero x (List.mem_cons_of_mem _ hx)

/-- A grant to untouched dimensions keeps the records in step with the vector. -/
theorem Node.grant_recorded {n : Node} {sh : Shape} {tasks : Nat} {low : Vec}
    {base : Vec} {acc : Partial} (recd : Recorded n base acc) {g : ShapeGres}
    (fresh : (sh.exclusive = false ∨ n.isCounted g.kind = true) → ∀ d, n.Touch g d → amt acc.1 d = 0) :
    Recorded n base (n.grant sh tasks low acc g) := by
  by_cases nz : perNode g.count g.per tasks = 0
  · rw [Node.grant_zero nz]; exact recd
  cases e : n.isCounted g.kind with
  | true =>
    rw [Node.grant_counted nz e]
    refine countFill_recorded _ _ _ _ _ recd (fun m hm => ?_) (fun m hm => ?_)
      (n.matchingCounts_nodup _ _)
    · refine fresh (Or.inr e) _ ?_
      simp only [Node.Touch, e, ite_true]
      exact List.mem_map.mpr ⟨m, hm, rfl⟩
    · obtain ⟨_, _, _, _, d⟩ := Node.mem_matchingCounts.mp hm
      exact d.symm
  | false =>
    cases ex : sh.exclusive
    case true => rw [Node.grant_exclusive e ex]; exact recd
    have zero : ∀ m ∈ n.matching g.kind g.model (n.isShare g.kind), amt acc.1 m.2.1 = 0 := fun m hm => by
      refine fresh (Or.inl ex) _ ?_
      simp only [Node.Touch, e, Bool.false_eq_true, ite_false]
      exact List.mem_map.mpr ⟨m, hm, rfl⟩
    have dims : ∀ {shared : Bool}, ∀ m ∈ n.matching g.kind g.model shared,
        2 + n.counts.length + m.1 = m.2.1 := fun m hm => by
      obtain ⟨_, _, _, d, _⟩ := Node.mem_matching.mp hm
      exact d.symm
    cases share : n.isShare g.kind
    case true =>
      rw [Node.grant_share nz e ex share]
      split
      · rename_i m f
        have mm := (List.mem_filter.mp (firstMin_mem f)).1
        exact recd.set_device (zero m (by rw [share]; exact mm)) (dims m mm) rfl
      · exact recd
    case false =>
      rw [Node.grant_whole nz e ex share]
      have sub : (((n.matching g.kind g.model false).filter fun m => amt low m.2.1 == m.2.2).take
          (perNode g.count g.per tasks)).Sublist (n.matching g.kind g.model false) :=
        (List.take_sublist _ _).trans List.filter_sublist
      exact deviceFill_recorded (fun _ => g.kind) (fun m => m) _ _ recd
        (fun m hm => zero m (by rw [share]; exact sub.subset hm))
        (fun m hm => dims m (sub.subset hm))
        ((n.matching_nodup _ _ _).sublist (sub.map _))

/-- The record of what `demand` gave reconstructs the vector it reserved. -/
theorem Node.amountOf_demand {n : Node} (w : n.WF) {sh : Shape} (clean : n.Clean sh)
    {tasks : Nat} {low : Vec} (mem : amt (n.demand sh tasks low).amount MEM ≤ U32) (node : Nat)
    (d : Nat) :
    let a := n.demand sh tasks low
    amt (n.amountOf ⟨node, amt a.amount CORES, amt a.amount MEM, a.tasks, a.devices, a.counts⟩) d
      = amt a.amount d := by
  intro a
  obtain ⟨blen, bc, bm, bz, bzc, _⟩ := Node.demandBase_spec w sh tasks
  have two : 2 ≤ n.cap.length := by rw [w.cap_len]; omega
  -- The vector with only cores and memory.
  have base_eq : ∀ x y : Nat, ((List.replicate n.cap.length 0).set CORES x |>.set MEM y).length
      = n.cap.length := fun _ _ => by simp
  let base := (List.replicate n.cap.length 0).set CORES (n.coresFor sh tasks)
    |>.set MEM (n.memFor sh tasks (n.coresFor sh tasks))
  have recd0 : Recorded n base (n.demandBase sh tasks) := by
    have plain : Recorded n base (base, [], []) :=
      ⟨base_eq _ _, fun e _ => by simp [countSum, deviceSum]⟩
    unfold Node.demandBase
    simp only
    split
    · have zero : ∀ p ∈ n.devices.zipIdx, amt base (2 + n.counts.length + p.2) = 0 := fun p _ => by
        simp only [base, amt_set, List.length_set, List.length_replicate, amt_replicate_zero]
        rw [ite_eq_right (fun h => by have := h.1; simp only [MEM] at this; omega),
          ite_eq_right (fun h => by have := h.1; simp only [CORES] at this; omega)]
      have nd : (n.devices.zipIdx.map fun p => 2 + n.counts.length + p.2).Nodup := by
        have idx : (n.devices.zipIdx.map Prod.snd).Nodup := by
          rw [List.zipIdx_map_snd]; exact List.nodup_range'
        have := List.Pairwise.map (R := fun a b : Nat => a ≠ b) (S := fun a b : Nat => a ≠ b)
          (fun x => 2 + n.counts.length + x) (fun a b h => by omega) idx
        rw [List.map_map] at this
        exact this
      exact deviceFill_recorded (fun p : Device × Nat => p.1.kind)
        (fun p => (p.2, 2 + n.counts.length + p.2, p.1.units)) _ _ plain zero (fun _ _ => rfl) nd
    · exact plain
  -- Every grant keeps the records in step, because nothing was given out there before.
  have step : ∀ (l : List ShapeGres) (acc : Partial), Recorded n base acc →
      (l.Pairwise fun g h => ∀ d, ¬ (n.Touch g d ∧ n.Touch h d)) →
      (∀ g ∈ l, (sh.exclusive = false ∨ n.isCounted g.kind = true) → ∀ d, n.Touch g d →
        amt acc.1 d = 0) →
      Recorded n base (l.foldl (n.grant sh tasks low) acc) := by
    intro l
    induction l with
    | nil => intro acc recd _ _; exact recd
    | cons g l ih =>
      intro acc recd pw fresh
      rw [List.pairwise_cons] at pw
      simp only [List.foldl_cons]
      refine ih _ (Node.grant_recorded recd (fresh g (by simp))) pw.2 fun h hh cond d th => ?_
      rw [Node.grant_frame.2 d fun tg => pw.1 h hh d ⟨tg, th⟩]
      exact fresh h (List.mem_cons_of_mem _ hh) cond d th
  have recd := step sh.gres _ recd0 clean fun g _ cond d t => by
    have b := Node.touch_bounds w t
    rcases cond with cond | cond
    · exact bz d b.1 cond
    · simp only [Node.Touch, cond, ite_true] at t
      obtain ⟨m, hm, rfl⟩ := List.mem_map.mp t
      have := Node.matchingCounts_dim w hm
      exact bzc _ this.1 this.2.1
  change Recorded n base (sh.gres.foldl (n.grant sh tasks low) (n.demandBase sh tasks)) at recd
  have cores : amt a.amount CORES = n.coresFor sh tasks := Node.demand_cores w sh tasks low
  have memory : amt a.amount MEM = n.memFor sh tasks (n.coresFor sh tasks) := by
    have := (Node.grants_frame (n := n) (sh := sh) (tasks := tasks) (low := low) sh.gres
      (n.demandBase sh tasks)).2 MEM fun g _ t => by
        have := (Node.touch_bounds w t).1
        simp only [MEM] at this
        omega
    exact this.trans bm
  have same : ((List.replicate n.cap.length 0).set CORES (amt a.amount CORES)).set MEM
      (min (amt a.amount MEM) U32) = base := by
    have : min (amt a.amount MEM) U32 = amt a.amount MEM := Nat.min_eq_left mem
    rw [this, cores, memory]
  have alen : a.amount.length = n.cap.length := recd.1
  unfold Node.amountOf
  simp only
  rw [same]
  by_cases inside : d < n.cap.length
  · obtain ⟨c1, c2⟩ := foldl_add (fun c : CountAlloc => 2 + c.item) (fun c => c.units) a.counts base d
      (by rw [base_eq]; exact inside)
    obtain ⟨d1, _⟩ := foldl_add (fun x : DevAlloc => 2 + n.counts.length + x.device) (fun x => x.units)
      a.devices _ d (by rw [c2, base_eq]; exact inside)
    rw [d1, c1]
    exact (recd.2 d inside).symm
  · have out : ∀ v : Vec, v.length = n.cap.length → amt v d = 0 := fun v h => by
      simp only [amt, List.getD_eq_getElem?_getD]
      rw [List.getElem?_eq_none (by omega)]
      rfl
    rw [out a.amount alen]
    refine out _ ?_
    have keep : ∀ (α : Type) (key units : α → Nat) (l : List α) (v : Vec),
        (l.foldl (fun v c => v.set (key c) (amt v (key c) + units c)) v).length = v.length := by
      intro α key units l
      induction l with
      | nil => intro v; rfl
      | cons c l ih => intro v; simp only [List.foldl_cons]; rw [ih]; simp
    rw [keep _ _ _ a.devices, keep _ _ _ a.counts, base_eq]

/-- The check in `shape_gres`: requests of one kind name different models, and no two name
a device and a share of it on any node. -/
def GresChecked (shared : Nat → Nat → Prop) (gres : List ShapeGres) : Prop :=
  gres.Pairwise fun g h =>
    (g.kind = h.kind → ∃ a b, g.model = some a ∧ h.model = some b ∧ a ≠ b) ∧
      ¬ shared g.kind h.kind ∧ ¬ shared h.kind g.kind

/-- The check suffices for every node it looked at. -/
theorem Node.clean_of_checks {n : Node} {sh : Shape}
    (checked : GresChecked (fun a b => n.isSharedAs a b = true) sh.gres) : n.Clean sh := by
  refine checked.imp fun {g h} ⟨kinds, no1, no2⟩ d ⟨tg, th⟩ => ?_
  have models : g.kind = h.kind → ∀ m : Option String,
      (g.model = none ∨ m = g.model) → (h.model = none ∨ m = h.model) → False := by
    intro k m a b
    obtain ⟨x, y, ex, ey, ne⟩ := kinds k
    rcases a with a | a
    · rw [ex] at a; cases a
    rcases b with b | b
    · rw [ey] at b; cases b
    rw [a, ex, ey] at b
    exact ne (Option.some.inj b)
  unfold Node.Touch at tg th
  split at tg <;> split at th
  · obtain ⟨mg, hmg, eg⟩ := List.mem_map.mp tg
    obtain ⟨mh, hmh, eh⟩ := List.mem_map.mp th
    obtain ⟨cg, hcg, kg, mog, dg⟩ := Node.mem_matchingCounts.mp hmg
    obtain ⟨ch, hch, kh, moh, dh⟩ := Node.mem_matchingCounts.mp hmh
    have same : mg.1 = mh.1 := by omega
    rw [same, hch] at hcg
    cases hcg
    exact models (kg.symm.trans kh) cg.2 mog moh
  · obtain ⟨mg, hmg, eg⟩ := List.mem_map.mp tg
    obtain ⟨mh, hmh, eh⟩ := List.mem_map.mp th
    obtain ⟨cg, hcg, _, _, dg⟩ := Node.mem_matchingCounts.mp hmg
    obtain ⟨_, _, _, dh, _⟩ := Node.mem_matching.mp hmh
    have := (List.getElem?_eq_some_iff.mp hcg).1
    omega
  · obtain ⟨mg, hmg, eg⟩ := List.mem_map.mp tg
    obtain ⟨mh, hmh, eh⟩ := List.mem_map.mp th
    obtain ⟨ch, hch, _, _, dh⟩ := Node.mem_matchingCounts.mp hmh
    obtain ⟨_, _, _, dg, _⟩ := Node.mem_matching.mp hmg
    have := (List.getElem?_eq_some_iff.mp hch).1
    omega
  · obtain ⟨mg, hmg, eg⟩ := List.mem_map.mp tg
    obtain ⟨mh, hmh, eh⟩ := List.mem_map.mp th
    obtain ⟨dg, hdg, sg, e1, _⟩ := Node.mem_matching.mp hmg
    obtain ⟨dh, hdh, sh', f1, _⟩ := Node.mem_matching.mp hmh
    have same : mg.1 = mh.1 := by omega
    rw [same, hdh] at hdg
    cases hdg
    have dmem := List.mem_of_getElem? hdh
    unfold Device.serves at sg sh'
    simp only [Bool.and_eq_true, Bool.or_eq_true, Option.isNone_iff_eq_none, beq_iff_eq] at sg sh'
    have shared : ∀ a b, dg.kind = a → dg.sharedAs = some b → n.isSharedAs a b = true :=
      fun a b ka sb => List.any_eq_true.mpr ⟨dg, dmem, by simp [ka, sb]⟩
    cases cg : n.isShare g.kind <;> cases ch : n.isShare h.kind <;>
      simp only [cg, ch, ite_true, ite_false, Bool.false_eq_true, beq_iff_eq] at sg sh'
    · exact models (sg.1.symm.trans sh'.1) dg.model sg.2 sh'.2
    · -- `g` takes the device whole, `h` a share of it.
      exact no1 (shared _ _ sg.1 sh'.1)
    · exact no2 (shared _ _ sh'.1 sg.1)
    · have := sg.1.symm.trans sh'.1
      exact models (Option.some.inj this) dg.model sg.2 sh'.2

end Purr
