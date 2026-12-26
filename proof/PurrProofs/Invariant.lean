import PurrProofs.Ledger
import PurrProofs.Shape

/-!
# The invariant

`Inv s now` is what holds of the scheduler between operations.

* `Sound`: facts that do not depend on the time. In particular `fits`: **what the running
  jobs hold on a node is within its capacity**, whatever their expected ends say.
* `base`: from `now` on, on every node, what is free and what running jobs hold until
  their expected ends make up the node exactly.
* `plans`: while the pass is valid, the same with this pass's plans booked as well.

This file shows that every operation between passes keeps it: a new scheduler, `enqueue`,
`dequeue`, `free_node`, `set_end`, `set_usable`, `set_throttle`, `hold` and `begin_pass`.
`Pass.lean` does the same for the pass itself.

Each operation assumes what the controller guarantees when it calls it. Those assumptions
are the hypotheses of the theorems, and `Pass.lean` collects them in `Step`.
-/

namespace Purr

/-! ## What is held and queued -/

def heldBookings (l : List (Nat × Vec)) (ends : Nat) : List Booking :=
  l.map fun p => ⟨p.1, 0, ends, p.2⟩

/-- What the running jobs hold, each until its expected end. -/
def Sched.running (s : Sched) : List Booking := s.held.flatMap fun h => heldBookings h.nodes h.ends

def Sched.heldIds (s : Sched) : List Nat := s.held.map (·.job)

/-- The ranks under which a job is queued. -/
def Sched.ranksOf (s : Sched) (job : Nat) : List Rank :=
  ((s.ranks.find? (·.1 == job)).map (·.2)).getD []

/-- How many entries of the queue have this rank and are not removed. -/
def liveCount (q : List Entry) (r : Rank) : Nat := q.countP fun e => e.rank == r && !e.dead

/-- What the statements about the queue depend on. -/
def Entry.key (e : Entry) : Rank × Nat × Nat × Bool := (e.rank, e.job, e.shape, e.dead)

def Sorted (q : List Entry) : Prop := q.Pairwise fun a b => a.rank.le b.rank = true

/-- No job is past its expected end. -/
def NotOverdue (s : Sched) (now : Nat) : Prop := ∀ h ∈ s.held, now < h.ends

/-- A planned start and what it reserves. -/
structure Plan where
  job : Nat
  at_ : Nat
  ends : Nat
  places : Places

def Plan.bookings (p : Plan) : List Booking := bookingsOf p.places p.at_ p.ends

/-- What a node looks like to an estimate that knows the running jobs only. -/
def Sched.baseView (s : Sched) : View := s.nodes.map fun n => ⟨n.node, n.usable, n.base⟩

/-! ## The invariant -/

structure Sound (s : Sched) : Prop where
  depth : 0 < s.reserveDepth
  parts : ∀ p, some p ∈ s.parts → p.nodes.Nodup
  nodes : ∀ n ∈ s.nodes, n.node.WF ∧ (n.usable = true → 0 < amt n.node.cap CORES)
  shapes : ∀ sh ∈ s.shapes, ShapeOk s.view sh ∧ CandidatesFit s.view sh
  entries : ∀ e ∈ s.queue, e.shape < s.shapes.length ∧ e.rank.job = e.job
  sorted : Sorted s.queue
  /-- A job's ranks name all of its entries, so that starting it removes them all. -/
  ranked : ∀ r, liveCount s.queue r ≤ (s.ranksOf r.job).count r
  ranks_jobs : ∀ p ∈ s.ranks, ∀ r ∈ p.2, r.job = p.1
  unheld : ∀ e ∈ s.queue, e.dead = false → e.job ∉ s.heldIds
  ids : s.heldIds.Nodup
  ends : ∀ h ∈ s.held, h.ends ≤ FAR
  fits : ∀ i n, s.nodes[i]? = some n → ∀ d, demandOn s.running i d ≤ amt n.node.cap d
  /-- Every job holds a core on each of its nodes. -/
  cored : ∀ b ∈ s.running, 0 < amt b.amount CORES

/-- The pass's plans, with what each reserves. -/
structure Planned (s : Sched) (P : List Plan) (now : Nat) : Prop where
  starts : s.pass.starts = P.map fun p => (p.job, p.at_)
  cored : ∀ p ∈ P, ∀ q ∈ p.places, 0 < amt q.2.amount CORES
  /-- Each plan holds its places for the time limit of its job. -/
  shaped : ∀ p ∈ P, ∃ sh ∈ s.shapes, p.ends = plus p.at_ sh.limit
  ledger : ∀ i n, s.nodes[i]? = some n →
    Ledger n.node.cap n.sky (s.running ++ P.flatMap Plan.bookings) i now

structure Inv (s : Sched) (now : Nat) : Prop where
  sound : Sound s
  time : now < FAR
  base : ∀ i n, s.nodes[i]? = some n → Ledger n.node.cap n.base s.running i now
  plans : s.pass.valid = true → ∃ P, Planned s P now

/-! ## What the invariant gives -/

theorem Inv.later {s : Sched} {now now' : Nat} (h : Inv s now) (g : now ≤ now') (early : now' < FAR) :
    Inv s now' :=
  ⟨h.sound, early, fun i n e => (h.base i n e).later g, fun v => by
    obtain ⟨P, p⟩ := h.plans v
    exact ⟨P, p.starts, p.cored, p.shaped, fun i n e => (p.ledger i n e).later g⟩⟩

theorem plan_bookings_cored {P : List Plan}
    (h : ∀ p ∈ P, ∀ q ∈ p.places, 0 < amt q.2.amount CORES) :
    ∀ b ∈ P.flatMap Plan.bookings, 0 < amt b.amount CORES := by
  intro b hb
  obtain ⟨p, hp, hb⟩ := List.mem_flatMap.mp hb
  obtain ⟨q, hq, rfl⟩ := List.mem_map.mp hb
  exact h p hp q hq

/-- What placement needs to know of a view follows from the ledgers of its skylines. -/
theorem viewOk_of_ledgers {nodes : List NodeState} {sky : NodeState → Sky} {bs : List Booking}
    {now : Nat} (early : now < FAR)
    (ok : ∀ n ∈ nodes, n.node.WF ∧ (n.usable = true → 0 < amt n.node.cap CORES))
    (ledger : ∀ i n, nodes[i]? = some n → Ledger n.node.cap (sky n) bs i now)
    (cored : ∀ b ∈ bs, 0 < amt b.amount CORES) :
    ViewOk (nodes.map fun n => ⟨n.node, n.usable, sky n⟩) now := by
  have each : ∀ v ∈ nodes.map (fun n => (⟨n.node, n.usable, sky n⟩ : Seen)),
      ∃ (i : Nat) (n : NodeState), nodes[i]? = some n ∧ n ∈ nodes ∧ v = ⟨n.node, n.usable, sky n⟩ := by
    intro v hv
    obtain ⟨n, hn, rfl⟩ := List.mem_map.mp hv
    obtain ⟨i, hi⟩ := List.mem_iff_getElem?.mp hn
    exact ⟨i, n, hi, hn, rfl⟩
  refine ⟨early, fun v hv => ?_, fun v hv => ?_, fun v hv => ?_, fun v hv => ?_,
    fun v hv t ht => ?_, fun v hv => ?_⟩
  all_goals obtain ⟨i, n, hi, hn, rfl⟩ := each v hv
  · exact (ok n hn).1
  · exact (ledger i n hi).wf
  · exact (ledger i n hi).past
  · exact (ledger i n hi).below
  · -- From just before `FAR` on nothing changes, so it is enough to look before it.
    have l := ledger i n hi
    have at_ : (sky n).value t = (sky n).value (min t (FAR - 1)) := by
      by_cases c : t ≤ FAR - 1
      · rw [Nat.min_eq_left c]
      · rw [Nat.min_eq_right (by omega), Sky.value_after l.wf (by omega)]
    intro free
    change amt n.node.cap CORES ≤ amt ((sky n).value t) CORES at free
    show VLe n.node.cap ((sky n).value t)
    rw [at_] at free ⊢
    exact l.idle cored (by omega) (by omega) free
  · exact (ok n hn).2

theorem Inv.viewOfPlans {s : Sched} {now : Nat} (h : Inv s now) (plans : ∃ P, Planned s P now) :
    ViewOk s.view now := by
  obtain ⟨P, p⟩ := plans
  refine viewOk_of_ledgers h.time h.sound.nodes p.ledger fun b hb => ?_
  rcases List.mem_append.mp hb with hb | hb
  · exact h.sound.cored b hb
  · exact plan_bookings_cored p.cored b hb

theorem Inv.viewOk {s : Sched} {now : Nat} (h : Inv s now) (valid : s.pass.valid = true) :
    ViewOk s.view now :=
  h.viewOfPlans (h.plans valid)

theorem Inv.baseViewOk {s : Sched} {now : Nat} (h : Inv s now) : ViewOk s.baseView now :=
  viewOk_of_ledgers h.time h.sound.nodes h.base h.sound.cored

/-! ## Views of the same nodes -/

theorem view_nodes (s : Sched) : s.view.map Seen.node = s.nodes.map NodeState.node := by
  simp [Sched.view, Function.comp_def]

theorem ShapeOk.of_nodes {v v' : View} {sh : Shape} (same : v'.map Seen.node = v.map Seen.node)
    (h : ShapeOk v sh) : ShapeOk v' sh := by
  refine { h with clean := fun n hn => ?_ }
  have : n.node ∈ v.map Seen.node := same ▸ List.mem_map_of_mem hn
  obtain ⟨m, hm, e⟩ := List.mem_map.mp this
  exact e ▸ h.clean m hm

theorem CandidatesFit.of_nodes {v v' : View} {sh : Shape} (same : v'.map Seen.node = v.map Seen.node)
    (h : CandidatesFit v sh) : CandidatesFit v' sh := by
  intro i hi n hn
  have : (v.map Seen.node)[i]? = some n.node := by rw [← same, List.getElem?_map, hn]; rfl
  rw [List.getElem?_map] at this
  obtain ⟨m, hm, e⟩ := Option.map_eq_some_iff.mp this
  exact e ▸ h i hi m hm

/-- What is sound stays sound when only the skylines change, and the usability of nodes that
have cores. -/
theorem Sound.with_nodes {s : Sched} (h : Sound s) {nodes : List NodeState} {pass : Pass}
    (same : nodes.map NodeState.node = s.nodes.map NodeState.node)
    (ok : ∀ n ∈ nodes, n.node.WF ∧ (n.usable = true → 0 < amt n.node.cap CORES)) :
    Sound { s with nodes := nodes, pass := pass } := by
  have view : ({ s with nodes := nodes, pass := pass } : Sched).view.map Seen.node
      = s.view.map Seen.node := by rw [view_nodes, view_nodes, same]
  refine { h with nodes := ok, shapes := fun sh hs => ?_, fits := fun i n hn d => ?_ }
  · exact ⟨(h.shapes sh hs).1.of_nodes view, (h.shapes sh hs).2.of_nodes view⟩
  · have : (s.nodes.map NodeState.node)[i]? = some n.node := by
      rw [← same, List.getElem?_map]
      exact congrArg (Option.map NodeState.node) hn
    rw [List.getElem?_map] at this
    obtain ⟨m, hm, e⟩ := Option.map_eq_some_iff.mp this
    exact e ▸ h.fits i m hm d

theorem ok_of_nodes {s : Sched} (h : Sound s) {nodes : List NodeState}
    (same : nodes.map (fun n => (n.node, n.usable)) = s.nodes.map fun n => (n.node, n.usable)) :
    (∀ n ∈ nodes, n.node.WF ∧ (n.usable = true → 0 < amt n.node.cap CORES)) ∧
      nodes.map NodeState.node = s.nodes.map NodeState.node := by
  refine ⟨fun n hn => ?_, ?_⟩
  · have : (n.node, n.usable) ∈ s.nodes.map fun n => (n.node, n.usable) :=
      same ▸ List.mem_map_of_mem (f := fun n => (n.node, n.usable)) hn
    obtain ⟨m, hm, e⟩ := List.mem_map.mp this
    have := h.nodes m hm
    simp only [Prod.mk.injEq] at e
    rw [e.1, e.2] at this
    exact this
  · have := congrArg (List.map Prod.fst) same
    simpa [Function.comp_def] using this

/-- What is sound about the queue depends only on the keys of its entries. -/
theorem Sound.with_queue {s : Sched} (h : Sound s) {queue : List Entry} {pass : Pass}
    {throttles : List (Nat × Nat × Nat)} {remembered : Nat}
    (same : queue.map Entry.key = s.queue.map Entry.key) :
    Sound { s with queue := queue, pass := pass, throttles := throttles, remembered := remembered } := by
  have mem : ∀ e ∈ queue, ∃ e' ∈ s.queue, e'.key = e.key := fun e he =>
    List.mem_map.mp (same ▸ List.mem_map_of_mem (f := Entry.key) he)
  refine { h with entries := fun e he => ?_, sorted := ?_, ranked := fun r => ?_,
                  unheld := fun e he live => ?_ }
  · obtain ⟨e', he', k⟩ := mem e he
    simp only [Entry.key, Prod.mk.injEq] at k
    have := h.entries e' he'
    rw [k.1, k.2.1, k.2.2.1] at this
    exact this
  · have keyed : ∀ q : List Entry, Sorted q ↔
        (q.map Entry.key).Pairwise fun a b => a.1.le b.1 = true := by
      intro q
      rw [List.pairwise_map]
      rfl
    exact (keyed _).mpr (same ▸ (keyed _).mp h.sorted)
  · have count : ∀ q : List Entry,
        liveCount q r = (q.map Entry.key).countP fun k => k.1 == r && !k.2.2.2 := by
      intro q
      rw [List.countP_map]
      rfl
    show liveCount queue r ≤ (s.ranksOf r.job).count r
    rw [count, same, ← count]
    exact h.ranked r
  · obtain ⟨e', he', k⟩ := mem e he
    simp only [Entry.key, Prod.mk.injEq] at k
    rw [← k.2.1]
    exact h.unheld e' he' (by rw [k.2.2.2]; exact live)

/-- What the invariant does not look at may change: the position and the memory of the
pass, reasons, counters, and the running counts of arrays. -/
theorem Inv.irrelevant {s : Sched} {now : Nat} (h : Inv s now) {queue : List Entry} {pass : Pass}
    {throttles : List (Nat × Nat × Nat)} {remembered : Nat}
    (same : queue.map Entry.key = s.queue.map Entry.key)
    (valid : pass.valid = true → s.pass.valid = true) (starts : pass.starts = s.pass.starts) :
    Inv { s with queue := queue, pass := pass, throttles := throttles, remembered := remembered }
      now := by
  refine ⟨h.sound.with_queue same, h.time, h.base, fun v => ?_⟩
  obtain ⟨P, p⟩ := h.plans (valid v)
  exact ⟨P, starts.trans p.starts, p.cored, p.shaped, p.ledger⟩

/-! ## A new scheduler -/

theorem Inv.new {nodes : List (Option NodeConfig × Bool)} {parts : List (Option Partition)}
    {selectCore selectMemory : Bool} {depth now : Nat} {gres : String → Option Nat}
    (early : now < FAR)
    (cores : ∀ p ∈ nodes, ∀ cfg, p.1 = some cfg → p.2 = true →
      0 < amt (Node.ofConfig cfg selectCore gres).cap CORES)
    (nodup : ∀ p, some p ∈ parts → p.nodes.Nodup) :
    Inv (Sched.new nodes parts selectCore selectMemory depth gres now) now := by
  have each : ∀ n ∈ (Sched.new nodes parts selectCore selectMemory depth gres now).nodes,
      n.node.WF ∧ (n.usable = true → 0 < amt n.node.cap CORES) ∧
        n.base = Sky.new now n.node.cap := by
    intro n hn
    obtain ⟨p, hp, rfl⟩ := List.mem_map.mp hn
    refine ⟨Node.wf_ofConfig _ _ _, fun usable => ?_, rfl⟩
    simp only [Bool.and_eq_true] at usable
    obtain ⟨cfg, e⟩ := Option.isSome_iff_exists.mp usable.2
    simp only [e, Option.getD_some]
    exact cores p hp cfg e usable.1
  refine ⟨?_, early, fun i n hn => ?_, fun c => by cases c⟩
  · exact {
      depth := Nat.lt_of_lt_of_le Nat.zero_lt_one (Nat.le_max_right _ _)
      parts := nodup
      nodes := fun n hn => ⟨(each n hn).1, (each n hn).2.1⟩
      shapes := fun _ h => by cases h
      entries := fun _ h => by cases h
      sorted := List.Pairwise.nil
      ranked := fun _ => Nat.zero_le _
      ranks_jobs := fun _ h => by cases h
      unheld := fun _ h => by cases h
      ids := List.Pairwise.nil
      ends := fun _ h => by cases h
      fits := fun _ _ _ _ => Nat.zero_le _
      cored := fun _ h => by cases h }
  · have := (each n (List.mem_of_getElem? hn)).2.2
    rw [this]
    exact Ledger.new early

/-! ## Arrays and nodes -/

theorem Inv.setThrottle {s : Sched} {now : Nat} (h : Inv s now) (array limit : Nat) :
    Inv (s.setThrottle array limit) now := by
  unfold Sched.setThrottle
  split
  · exact h.irrelevant (remembered := s.remembered) rfl (fun c => by cases c) rfl
  · exact h

/-- A node may only enter service if it has cores, which a configured node does. -/
theorem Inv.setUsable {s : Sched} {now : Nat} (h : Inv s now) (node : Nat) (usable : Bool)
    (cores : usable = true → ∀ n, s.nodes[node]? = some n → 0 < amt n.node.cap CORES) :
    Inv (s.setUsable node usable) now := by
  unfold Sched.setUsable
  split
  · exact h
  rename_i n hn
  split
  · exact h
  have get : ∀ i m, (s.nodes.modify node fun n => { n with usable })[i]? = some m →
      ∃ m', s.nodes[i]? = some m' ∧ m.node = m'.node ∧ m.base = m'.base ∧
        (m = m' ∨ (node = i ∧ m.usable = usable)) := by
    intro i m hm
    rw [List.getElem?_modify] at hm
    cases e : s.nodes[i]? with
    | none => rw [e] at hm; cases hm
    | some m' =>
      rw [e] at hm
      simp only [Option.map_eq_map, Option.map_some, Option.some.injEq] at hm
      refine ⟨m', rfl, ?_⟩
      split at hm
      · rename_i c
        subst hm
        exact ⟨rfl, rfl, Or.inr ⟨c, rfl⟩⟩
      · subst hm
        exact ⟨rfl, rfl, Or.inl rfl⟩
  have nodes : (s.nodes.modify node fun n => { n with usable }).map NodeState.node
      = s.nodes.map NodeState.node := by
    refine map_modify_of_keeps _ (fun _ => ?_) _ _
    rfl
  refine ⟨h.sound.with_nodes nodes fun m hm => ?_, h.time, fun i m hm => ?_, fun c => by cases c⟩
  · obtain ⟨i, hi⟩ := List.mem_iff_getElem?.mp hm
    obtain ⟨m', hm', enode, _, q⟩ := get i m hi
    have old := h.sound.nodes m' (List.mem_of_getElem? hm')
    rcases q with rfl | ⟨rfl, u⟩
    · exact old
    · refine ⟨enode ▸ old.1, fun c => ?_⟩
      rw [enode]
      exact cores (u ▸ c) m' hm'
  · obtain ⟨m', hm', enode, ebase, _⟩ := get i m hm
    rw [enode, ebase]
    exact h.base i m' hm'

theorem ranksOf_mem {s : Sched} {j : Nat} {r : Rank} (h : r ∈ s.ranksOf j) :
    ∃ p ∈ s.ranks, p.1 = j ∧ r ∈ p.2 := by
  unfold Sched.ranksOf at h
  cases c : s.ranks.find? (·.1 == j) with
  | none => rw [c] at h; cases h
  | some p =>
    rw [c] at h
    exact ⟨p, List.mem_of_find?_eq_some c, by simpa using List.find?_some c, h⟩

/-! ## Removing entries -/

theorem mem_removeRank {q : List Entry} {r : Rank} {e : Entry} (h : e ∈ removeRank q r)
    (live : e.dead = false) : e ∈ q := by
  unfold removeRank at h
  split at h
  · obtain ⟨j, hj⟩ := List.mem_iff_getElem?.mp h
    rw [List.getElem?_modify] at hj
    cases c : q[j]? with
    | none => rw [c] at hj; cases hj
    | some x =>
      rw [c] at hj
      simp only [Option.map_eq_map, Option.map_some, Option.some.injEq] at hj
      split at hj
      · rw [← hj] at live
        cases live
      · exact hj ▸ List.mem_of_getElem? c
  · exact h

theorem mem_foldl_removeRank {rs : List Rank} {q : List Entry} {e : Entry}
    (h : e ∈ rs.foldl removeRank q) (live : e.dead = false) : e ∈ q := by
  induction rs generalizing q with
  | nil => exact h
  | cons r rs ih => exact mem_removeRank (ih h) live

/-- Removal changes nothing but the marks. -/
def Entry.what (e : Entry) : Rank × Nat × Nat := (e.rank, e.job, e.shape)

theorem removeRank_what (q : List Entry) (r : Rank) :
    (removeRank q r).map Entry.what = q.map Entry.what := by
  unfold removeRank
  split
  · refine map_modify_of_keeps _ (fun _ => ?_) _ _
    rfl
  · rfl

theorem foldl_removeRank_what (rs : List Rank) (q : List Entry) :
    (rs.foldl removeRank q).map Entry.what = q.map Entry.what := by
  induction rs generalizing q with
  | nil => rfl
  | cons r rs ih => rw [List.foldl_cons, ih, removeRank_what]

theorem sorted_of_what {q q' : List Entry} (same : q'.map Entry.what = q.map Entry.what)
    (h : Sorted q) : Sorted q' := by
  have keyed : ∀ q : List Entry,
      Sorted q ↔ (q.map Entry.what).Pairwise fun a b => a.1.le b.1 = true := by
    intro q
    rw [List.pairwise_map]
    rfl
  exact (keyed _).mpr (same ▸ (keyed _).mp h)

theorem liveCount_removeRank (q : List Entry) (r r' : Rank) :
    liveCount (removeRank q r) r' = liveCount q r' - if r = r' then 1 else 0 := by
  unfold removeRank
  split
  · rename_i i hi
    obtain ⟨lt, here, _⟩ := List.findIdx?_eq_some_iff_getElem.mp hi
    simp only [Bool.and_eq_true, beq_iff_eq, Bool.not_eq_true'] at here
    have whole : q = q.take i ++ q[i] :: q.drop (i + 1) := by
      rw [List.getElem_cons_drop lt, List.take_append_drop]
    have count : liveCount q r' = liveCount (q.take i) r' + liveCount (q.drop (i + 1)) r'
        + if r = r' then 1 else 0 := by
      conv => lhs; rw [whole]
      simp only [liveCount, List.countP_append, List.countP_cons, here.1, here.2, beq_iff_eq,
        Bool.not_false, Bool.and_true]
      omega
    rw [List.modify_eq_take_cons_drop lt, count]
    simp only [liveCount, List.countP_append, List.countP_cons, Bool.not_true, Bool.and_false,
      Bool.false_eq_true, ite_false, Nat.add_zero]
    omega
  · rename_i none_
    rw [List.findIdx?_eq_none_iff] at none_
    split
    · rename_i c
      have : liveCount q r' = 0 := List.countP_eq_zero.mpr fun e he => by
        rw [← c, none_ e he]
        decide
      omega
    · rfl

theorem liveCount_foldl_removeRank (rs : List Rank) (q : List Entry) (r : Rank) :
    liveCount (rs.foldl removeRank q) r = liveCount q r - rs.count r := by
  induction rs generalizing q with
  | nil => simp
  | cons x rs ih =>
    rw [List.foldl_cons, ih, liveCount_removeRank, List.count_cons]
    by_cases c : x = r
    · simp [c]
      omega
    · simp [c]

theorem ranksOf_without (ranks : List (Nat × List Rank)) (job j : Nat) :
    (((ranks.filter (·.1 != job)).find? (·.1 == j)).map (·.2)).getD []
      = if j = job then [] else ((ranks.find? (·.1 == j)).map (·.2)).getD [] := by
  rw [List.find?_filter]
  split
  · rename_i c
    have : ranks.find? (fun a => decide ((a.1 != job) = true ∧ (a.1 == j) = true)) = none := by
      refine List.find?_eq_none.mpr fun a _ h => ?_
      simp only [bne_iff_ne, ne_eq, beq_iff_eq, decide_eq_true_eq] at h
      exact h.1 (h.2.trans c)
    rw [this]
    rfl
  · rename_i c
    have : (fun a : Nat × List Rank => decide ((a.1 != job) = true ∧ (a.1 == j) = true))
        = fun a => a.1 == j := by
      funext a
      by_cases e : a.1 = j
      · have : a.1 ≠ job := fun x => c (e.symm.trans x)
        simp [e, c]
      · simp [e]
    rw [this]

/-- Once a job's ranks have been removed from the queue, the job is gone from it, and what is
true of the queue stays true. -/
theorem Sound.remove {s : Sched} (h : Sound s) (job : Nat) {pass : Pass} :
    Sound { s with ranks := s.ranks.filter (·.1 != job),
                   queue := (s.ranksOf job).foldl removeRank s.queue, pass := pass } ∧
      ∀ e ∈ (s.ranksOf job).foldl removeRank s.queue, e.dead = false → e.job ≠ job ∧ e ∈ s.queue := by
  have what := foldl_removeRank_what (s.ranksOf job) s.queue
  have mem : ∀ e ∈ (s.ranksOf job).foldl removeRank s.queue,
      ∃ e' ∈ s.queue, e'.what = e.what := fun e he =>
    List.mem_map.mp (what ▸ List.mem_map_of_mem (f := Entry.what) he)
  have gone : ∀ e ∈ (s.ranksOf job).foldl removeRank s.queue, e.dead = false →
      e.job ≠ job ∧ e ∈ s.queue := by
    intro e he live
    have old := mem_foldl_removeRank he live
    refine ⟨fun c => ?_, old⟩
    have rj : e.rank.job = job := (h.entries e old).2.trans c
    have none_ : liveCount ((s.ranksOf job).foldl removeRank s.queue) e.rank = 0 := by
      rw [liveCount_foldl_removeRank]
      have := h.ranked e.rank
      rw [rj] at this
      omega
    exact List.countP_eq_zero.mp none_ e he (by simp [live])
  refine ⟨?_, gone⟩
  have ranks : ∀ j, ({ s with ranks := s.ranks.filter (·.1 != job),
                              queue := (s.ranksOf job).foldl removeRank s.queue,
                              pass := pass } : Sched).ranksOf j
      = if j = job then [] else s.ranksOf j := fun j => ranksOf_without s.ranks job j
  refine { h with
    entries := fun e he => ?_, sorted := sorted_of_what what h.sorted, ranked := fun r => ?_,
    ranks_jobs := fun p hp => h.ranks_jobs p (List.mem_filter.mp hp).1,
    unheld := fun e he live => h.unheld e (gone e he live).2 live }
  · obtain ⟨e', he', k⟩ := mem e he
    simp only [Entry.what, Prod.mk.injEq] at k
    have := h.entries e' he'
    rw [k.1, k.2.1, k.2.2] at this
    exact this
  · rw [ranks]
    show liveCount ((s.ranksOf job).foldl removeRank s.queue) r ≤ _
    rw [liveCount_foldl_removeRank]
    have := h.ranked r
    split
    · rename_i c
      rw [c] at this
      omega
    · omega

theorem Sched.dequeue_folds (job : Nat) (rs : List Rank) (t : Sched) :
    ∃ v : Bool, (v = true → t.pass.valid = true) ∧
      rs.foldl (Sched.dequeueStep job) t
        = { t with queue := rs.foldl removeRank t.queue, pass := { t.pass with valid := v } } := by
  induction rs generalizing t with
  | nil => exact ⟨t.pass.valid, id, rfl⟩
  | cons r rs ih =>
    have step : ∃ v : Bool, (v = true → t.pass.valid = true) ∧ Sched.dequeueStep job t r
        = { t with queue := removeRank t.queue r, pass := { t.pass with valid := v } } := by
      unfold Sched.dequeueStep removeRank
      cases hi : t.queue.findIdx? (fun e => e.rank == r && !e.dead) with
      | none => exact ⟨t.pass.valid, id, rfl⟩
      | some slot =>
        simp only
        split
        · exact ⟨false, (fun c => by cases c), rfl⟩
        · exact ⟨t.pass.valid, id, rfl⟩
    obtain ⟨v, hv, e⟩ := step
    obtain ⟨w, hw, e'⟩ := ih (Sched.dequeueStep job t r)
    refine ⟨w, fun c => ?_, ?_⟩
    · have := hw c
      rw [e] at this
      exact hv this
    · rw [List.foldl_cons, e', e]
      rfl

theorem Inv.dequeue {s : Sched} {now : Nat} (h : Inv s now) (job : Nat) :
    Inv (s.dequeue job).1 now := by
  unfold Sched.dequeue
  split
  · exact h
  rename_i ranks found
  have of : s.ranksOf job = ranks := by simp [Sched.ranksOf, found]
  obtain ⟨v, hv, e⟩ := Sched.dequeue_folds job ranks { s with ranks := s.ranks.filter (·.1 != job) }
  simp only
  rw [e, ← of]
  refine ⟨(h.sound.remove job).1, h.time, h.base, fun c => ?_⟩
  obtain ⟨P, p⟩ := h.plans (hv c)
  exact ⟨P, p.starts, p.cored, p.shaped, p.ledger⟩

/-! ## What running jobs hold -/

/-- Picks out the job's record among the held ones, which lists each job once. -/
theorem held_split {s : Sched} (ids : s.heldIds.Nodup) {job : Nat} {h : Held}
    (found : s.held.find? (·.job == job) = some h) :
    ∃ A B, s.held = A ++ h :: B ∧ h.job = job ∧ (∀ x ∈ A, x.job ≠ job) ∧ ∀ x ∈ B, x.job ≠ job := by
  obtain ⟨p, A, B, e, first⟩ := List.find?_eq_some_iff_append.mp found
  have j : h.job = job := by simpa using p
  refine ⟨A, B, e, j, fun x hx => by simpa using first x hx, fun x hx c => ?_⟩
  unfold Sched.heldIds at ids
  rw [e, List.map_append, List.map_cons] at ids
  have := (List.nodup_cons.mp (List.nodup_append.mp ids).2.1).1
  exact this (List.mem_map.mpr ⟨x, hx, c.trans j.symm⟩)

theorem map_replace {A B : List Held} {h new : Held} {job : Nat} (j : h.job = job)
    (a : ∀ x ∈ A, x.job ≠ job) (b : ∀ x ∈ B, x.job ≠ job) {f : Held → Held} (fh : f h = new) :
    (A ++ h :: B).map (fun x => if x.job == job then f x else x) = A ++ new :: B := by
  have same : ∀ l : List Held, (∀ x ∈ l, x.job ≠ job) →
      l.map (fun x => if x.job == job then f x else x) = l := by
    intro l hl
    induction l with
    | nil => rfl
    | cons x l ih =>
      have x_ne : ¬ (x.job == job) = true := by simpa using hl x (by simp)
      rw [List.map_cons, ite_eq_right x_ne, ih fun y hy => hl y (List.mem_cons_of_mem _ hy)]
  rw [List.map_append, List.map_cons, same A a, same B b, ite_eq_left (by simpa using j), fh]

theorem filter_without {A B : List Held} {h : Held} {job : Nat} (j : h.job = job)
    (a : ∀ x ∈ A, x.job ≠ job) (b : ∀ x ∈ B, x.job ≠ job) :
    (A ++ h :: B).filter (·.job != job) = A ++ B := by
  have same : ∀ l : List Held, (∀ x ∈ l, x.job ≠ job) → l.filter (·.job != job) = l :=
    fun l hl => List.filter_eq_self.mpr fun x hx => by simpa using hl x hx
  rw [List.filter_append, List.filter_cons_of_neg (by simpa using j), same A a, same B b]

theorem running_split {A B : List Held} {h : Held} :
    ((A ++ h :: B).flatMap fun h => heldBookings h.nodes h.ends).Perm
      (heldBookings h.nodes h.ends ++
        ((A.flatMap fun h => heldBookings h.nodes h.ends) ++
          B.flatMap fun h => heldBookings h.nodes h.ends)) := by
  rw [List.flatMap_append, List.flatMap_cons, ← List.append_assoc, ← List.append_assoc]
  exact List.Perm.append_right _ List.perm_append_comm

theorem demandOn_heldBookings (l : List (Nat × Vec)) (a b i d : Nat) :
    demandOn (heldBookings l a) i d = demandOn (heldBookings l b) i d := by
  induction l with
  | nil => rfl
  | cons p l ih =>
    unfold heldBookings at ih ⊢
    rw [List.map_cons, List.map_cons, demandOn_cons, demandOn_cons, ih]

theorem demandOn_sublist {a b : List Booking} (h : a.Sublist b) (i d : Nat) :
    demandOn a i d ≤ demandOn b i d := by
  induction h with
  | slnil => exact Nat.le_refl _
  | cons x _ ih => rw [demandOn_cons]; omega
  | cons_cons x _ ih => rw [demandOn_cons, demandOn_cons]; omega

theorem demandOn_mem {bs : List Booking} {b : Booking} (h : b ∈ bs) (d : Nat) :
    amt b.amount d ≤ demandOn bs b.node d := by
  have := demandOn_sublist (List.singleton_sublist.mpr h) b.node d
  rw [demandOn_cons] at this
  simpa using this

/-- Dropping what some jobs hold keeps everything sound. -/
theorem Sound.fewer {s : Sched} (h : Sound s) {held : List Held} {nodes : List NodeState}
    {pass : Pass} {throttles : List (Nat × Nat × Nat)}
    (same : nodes.map (fun n => (n.node, n.usable)) = s.nodes.map fun n => (n.node, n.usable))
    (ids : (held.map (·.job)).Nodup) (sub : (held.map (·.job)).Sublist s.heldIds)
    (ends : ∀ x ∈ held, x.ends ≤ FAR)
    (less : ∀ i d, demandOn (held.flatMap fun h => heldBookings h.nodes h.ends) i d
      ≤ demandOn s.running i d)
    (cored : ∀ b ∈ held.flatMap fun h => heldBookings h.nodes h.ends, 0 < amt b.amount CORES) :
    Sound { s with nodes := nodes, held := held, pass := pass, throttles := throttles } := by
  obtain ⟨ok, node⟩ := ok_of_nodes h same
  have base := h.with_nodes (pass := pass) node ok
  refine { base with
    unheld := fun e he live c => h.unheld e he live (sub.subset c), ids := ids, ends := ends
    fits := fun i n hn d => Nat.le_trans (less i d) (base.fits i n hn d), cored := cored }

theorem Inv.freeNode {s : Sched} {now : Nat} (h : Inv s now) (job node : Nat) :
    Inv (s.freeNode job node now) now := by
  unfold Sched.freeNode
  split
  · exact h
  rename_i hd found
  obtain ⟨A, B, eheld, ejob, noA, noB⟩ := held_split h.sound.ids found
  have hd_mem : hd ∈ s.held := by rw [eheld]; simp
  -- What the other jobs hold.
  generalize eothers : ((A.flatMap fun h => heldBookings h.nodes h.ends) ++
      B.flatMap fun h => heldBookings h.nodes h.ends) = others
  have eperm : s.running.Perm (heldBookings hd.nodes hd.ends ++ others) := by
    rw [← eothers]
    unfold Sched.running
    rw [eheld]
    exact running_split
  -- The record that is left, if anything is.
  have keep : ∀ rest : List (Nat × Vec), rest.Sublist hd.nodes → ∀ nodes pass thenT elseT,
      nodes.map (fun n => (n.node, n.usable)) = s.nodes.map (fun n => (n.node, n.usable)) →
      (∀ i n, nodes[i]? = some n → Ledger n.node.cap n.base
        (heldBookings rest hd.ends ++ others) i now) →
      (pass.valid = true → ∃ P, Planned { s with nodes := nodes, pass := pass } P now ∧
        heldBookings rest hd.ends = heldBookings hd.nodes hd.ends) →
      Inv (if rest.isEmpty then
          { s with nodes := nodes, pass := pass, held := s.held.filter (·.job != job),
                   throttles := thenT }
        else
          { s with nodes := nodes, pass := pass, throttles := elseT,
                   held := s.held.map fun x => if x.job == job then { x with nodes := rest } else x })
        now := by
    intro rest sub nodes pass thenT elseT same ledger planned
    have restSub : (heldBookings rest hd.ends).Sublist (heldBookings hd.nodes hd.ends) :=
      sub.map _
    have bsub : (heldBookings rest hd.ends ++ others).Sublist
        (heldBookings hd.nodes hd.ends ++ others) := restSub.append_right _
    have cored : ∀ b ∈ heldBookings rest hd.ends ++ others, 0 < amt b.amount CORES :=
      fun b hb => h.sound.cored b (eperm.mem_iff.mpr (bsub.subset hb))
    have less : ∀ i d, demandOn (heldBookings rest hd.ends ++ others) i d
        ≤ demandOn s.running i d := fun i d => by
      rw [demandOn_perm eperm]
      exact demandOn_sublist bsub i d
    split
    · rename_i empty
      have rest_nil : rest = [] := by simpa using empty
      have held : s.held.filter (·.job != job) = A ++ B := by
        rw [eheld]
        exact filter_without ejob noA noB
      have running : ((A ++ B).flatMap fun h => heldBookings h.nodes h.ends) = others := by
        rw [← eothers, List.flatMap_append]
      have bk : heldBookings rest hd.ends = [] := by rw [rest_nil]; rfl
      have sub' : ((A ++ B).map (·.job)).Sublist s.heldIds := by
        unfold Sched.heldIds
        rw [eheld]
        exact ((List.sublist_cons_self _ _).append_left _).map _
      rw [held]
      refine ⟨?_, h.time, fun i n hn => ?_, fun v => ?_⟩
      · refine h.sound.fewer same (sub'.nodup h.sound.ids) sub'
          (fun x hx => h.sound.ends x ?_) (fun i d => ?_) fun b hb => ?_
        · rw [eheld]
          exact ((List.sublist_cons_self _ _).append_left _).subset hx
        · rw [running]
          simpa [bk] using less i d
        · rw [running] at hb
          exact cored b (by simp [bk, hb])
      · show Ledger _ _ ((A ++ B).flatMap fun h => heldBookings h.nodes h.ends) i now
        rw [running]
        simpa [bk] using ledger i n hn
      · obtain ⟨P, p, unchanged⟩ := planned v
        refine ⟨P, p.starts, p.cored, p.shaped, fun i n hn => (p.ledger i n hn).congr fun u _ _ d => ?_⟩
        show load (((A ++ B).flatMap fun h => heldBookings h.nodes h.ends) ++ _) i u d
          = load (s.running ++ _) i u d
        rw [running, load_append, load_append, load_perm eperm, load_append, ← unchanged, bk,
          load_nil, Nat.zero_add]
    · have held : (s.held.map fun x => if x.job == job then { x with nodes := rest } else x)
          = A ++ { hd with nodes := rest } :: B := by
        rw [eheld]
        exact map_replace ejob noA noB rfl
      have running : ((A ++ { hd with nodes := rest } :: B).flatMap
          fun h => heldBookings h.nodes h.ends).Perm (heldBookings rest hd.ends ++ others) := by
        rw [← eothers]
        exact running_split
      have ids : (A ++ { hd with nodes := rest } :: B).map (·.job) = s.heldIds := by
        unfold Sched.heldIds
        rw [eheld]
        simp
      rw [held]
      refine ⟨?_, h.time, fun i n hn => ?_, fun v => ?_⟩
      · refine h.sound.fewer same (ids ▸ h.sound.ids) (ids ▸ List.Sublist.refl _)
          (fun x hx => ?_) (fun i d => ?_) fun b hb => cored b (running.mem_iff.mp hb)
        · rcases List.mem_append.mp hx with c | c
          · exact h.sound.ends x (by rw [eheld]; exact List.mem_append_left _ c)
          rcases List.mem_cons.mp c with rfl | c
          · exact h.sound.ends hd hd_mem
          · exact h.sound.ends x (by rw [eheld]; simp [c])
        · rw [demandOn_perm running]
          exact less i d
      · exact (ledger i n hn).congr fun u _ _ d => load_perm running i u d
      · obtain ⟨P, p, unchanged⟩ := planned v
        refine ⟨P, p.starts, p.cored, p.shaped, fun i n hn => (p.ledger i n hn).congr fun u _ _ d => ?_⟩
        show load (((A ++ { hd with nodes := rest } :: B).flatMap
            fun h => heldBookings h.nodes h.ends) ++ _) i u d = load (s.running ++ _) i u d
        rw [load_append, load_append, load_perm running, load_perm eperm, load_append,
          load_append, unchanged]
  cases hfound : hd.nodes.find? (·.1 == node) with
  | none =>
    have rest : hd.nodes.eraseP (·.1 == node) = hd.nodes :=
      List.eraseP_of_forall_not (List.find?_eq_none.mp hfound)
    simp only [rest]
    refine keep hd.nodes (List.Sublist.refl _) s.nodes s.pass _ _ rfl
      (fun i n hn => (h.base i n hn).congr fun u _ _ d => (load_perm eperm i u d).symm)
      fun v => ?_
    obtain ⟨P, p⟩ := h.plans v
    exact ⟨P, ⟨p.starts, p.cored, p.shaped, p.ledger⟩, rfl⟩
  | some p =>
    have pnode : p.1 = node := by simpa using List.find?_some hfound
    obtain ⟨_, C, D, split, first⟩ := List.find?_eq_some_iff_append.mp hfound
    have erased : hd.nodes.eraseP (·.1 == node) = C ++ D := by
      have none_C : (C.any fun q => q.1 == node) = false := by
        refine List.any_eq_false.mpr fun x hx => ?_
        simpa using first x hx
      rw [split, List.eraseP_append, none_C, ite_eq_right (by decide),
        List.eraseP_cons_of_pos (by simpa using pnode)]
    have parts : hd.nodes.Perm (p :: (C ++ D)) := split ▸ List.perm_middle
    have booked : ∀ i u d, load s.running i u d
        = (if p.1 = i ∧ u < hd.ends then amt p.2 d else 0)
          + load (heldBookings (C ++ D) hd.ends ++ others) i u d := by
      intro i u d
      have bk : (heldBookings hd.nodes hd.ends ++ others).Perm
          (⟨p.1, 0, hd.ends, p.2⟩ :: (heldBookings (C ++ D) hd.ends ++ others)) :=
        (parts.map _).append_right _
      rw [load_perm eperm, load_perm bk, load_cons]
      simp [Booking.covers]
    simp only [erased]
    refine keep (C ++ D) ?_ _ _ _ _ (by refine map_modify_of_keeps _ (fun _ => ?_) _ _; rfl)
      (fun i n hn => ?_) fun c => by cases c
    · rw [split]
      exact (List.sublist_cons_self _ _).append_left _
    rw [List.getElem?_modify] at hn
    cases hm : s.nodes[i]? with
    | none => rw [hm] at hn; cases hn
    | some m =>
      rw [hm] at hn
      simp only [Option.map_eq_map, Option.map_some, Option.some.injEq] at hn
      split at hn
      · rename_i c
        subst hn
        refine (h.base i m hm).give (Nat.le_refl _) h.time fun u g _ d => ?_
        rw [booked, Nat.add_comm]
        congr 1
        simp [pnode, c, g]
      · rename_i c
        subst hn
        refine (h.base i m hm).congr fun u _ _ d => ?_
        rw [booked, ite_eq_right (fun e => c (pnode.symm.trans e.1)), Nat.zero_add]

/-! ## A later or earlier end -/

theorem Inv.setEnd {s : Sched} {now : Nat} (h : Inv s now) (job : Nat) {ends : Nat}
    (le : ends ≤ FAR) : Inv (s.setEnd job now ends) now := by
  unfold Sched.setEnd
  split
  · exact h
  rename_i hd found
  split
  · exact h
  rename_i changed
  obtain ⟨A, B, eheld, ejob, noA, noB⟩ := held_split h.sound.ids found
  have hd_mem : hd ∈ s.held := by rw [eheld]; simp
  generalize eothers : ((A.flatMap fun h => heldBookings h.nodes h.ends) ++
      B.flatMap fun h => heldBookings h.nodes h.ends) = others
  have eperm : s.running.Perm (heldBookings hd.nodes hd.ends ++ others) := by
    rw [← eothers]
    unfold Sched.running
    rw [eheld]
    exact running_split
  have old_le : hd.ends ≤ FAR := h.sound.ends hd hd_mem
  have early := h.time
  -- One node of the job after another: `done` have the new end, `todo` still the old one.
  have moved : ∀ (todo done : List (Nat × Vec)) (ns : List NodeState), hd.nodes = done ++ todo →
      ns.map (fun n => (n.node, n.usable)) = s.nodes.map (fun n => (n.node, n.usable)) →
      (∀ i n, ns[i]? = some n → Ledger n.node.cap n.base
        (others ++ (heldBookings done ends ++ heldBookings todo hd.ends)) i now) →
      (todo.foldl (fun ns p => ns.modify p.1 (·.moveEnd now hd.ends ends p.2)) ns).map
          (fun n => (n.node, n.usable)) = s.nodes.map (fun n => (n.node, n.usable)) ∧
      ∀ i n, (todo.foldl (fun ns p => ns.modify p.1 (·.moveEnd now hd.ends ends p.2)) ns)[i]?
          = some n → Ledger n.node.cap n.base (others ++ heldBookings hd.nodes ends) i now := by
    intro todo
    induction todo with
    | nil =>
      intro done ns split same ledger
      refine ⟨same, fun i n hn => ?_⟩
      have : hd.nodes = done := by rw [split, List.append_nil]
      rw [this]
      simpa [heldBookings] using ledger i n hn
    | cons p todo ih =>
      intro done ns split same ledger
      rw [List.foldl_cons]
      refine ih (done ++ [p]) _ (by rw [split, List.append_assoc]; rfl) ?_ fun i n hn => ?_
      · refine Eq.trans ?_ same
        refine map_modify_of_keeps _ (fun _ => ?_) _ _
        rfl
      rw [List.getElem?_modify] at hn
      cases hm : ns[i]? with
      | none => rw [hm] at hn; cases hn
      | some m =>
        rw [hm] at hn
        simp only [Option.map_eq_map, Option.map_some, Option.some.injEq] at hn
        have l := ledger i m hm
        -- Only the booking of `p` changes.
        have loads : ∀ u d,
            load (others ++ (heldBookings (done ++ [p]) ends ++ heldBookings todo hd.ends)) i u d
              + (if p.1 = i ∧ u < hd.ends then amt p.2 d else 0)
            = load (others ++ (heldBookings done ends ++ heldBookings (p :: todo) hd.ends)) i u d
              + (if p.1 = i ∧ u < ends then amt p.2 d else 0) := by
          intro u d
          have booking : ∀ e, load (heldBookings [p] e) i u d
              = if p.1 = i ∧ u < e then amt p.2 d else 0 := by
            intro e
            simp [heldBookings, load_cons, Booking.covers]
          have app : ∀ a b e, heldBookings (a ++ b) e = heldBookings a e ++ heldBookings b e :=
            fun a b e => List.map_append
          have cons : p :: todo = [p] ++ todo := rfl
          rw [cons, app, app]
          simp only [load_append, booking]
          omega
        split at hn
        · rename_i c
          subst hn
          have keep_node : (m.moveEnd now hd.ends ends p.2).node = m.node := rfl
          rw [keep_node]
          unfold NodeState.moveEnd
          simp only
          split
          · rename_i later
            refine l.take (by omega) (fun u a _ g d => ?_) fun u g _ d => ?_
            · -- The job's own booking has run out here, so what it holds is free.
              have sum := l.sum u (by omega) g d
              have cap : demandOn
                  (others ++ (heldBookings done ends ++ heldBookings (p :: todo) hd.ends)) i d
                  ≤ amt m.node.cap d := by
                have : (s.nodes.map fun n => (n.node, n.usable))[i]? = some (m.node, m.usable) := by
                  rw [← same, List.getElem?_map, hm]
                  rfl
                rw [List.getElem?_map] at this
                obtain ⟨m', hm', e⟩ := Option.map_eq_some_iff.mp this
                simp only [Prod.mk.injEq] at e
                rw [← e.1]
                refine Nat.le_trans (Nat.le_of_eq ?_) (h.sound.fits i m' hm' d)
                have app : ∀ a b e, heldBookings (a ++ b) e = heldBookings a e ++ heldBookings b e :=
                  fun a b e => List.map_append
                rw [demandOn_perm eperm, split, app, demandOn_append, demandOn_append,
                  demandOn_append, demandOn_append, demandOn_heldBookings done ends hd.ends]
                omega
              have expired : load
                  (others ++ (heldBookings done ends ++ heldBookings (p :: todo) hd.ends)) i u d
                  + amt p.2 d ≤ demandOn
                  (others ++ (heldBookings done ends ++ heldBookings (p :: todo) hd.ends)) i d := by
                have cons : heldBookings (p :: todo) hd.ends
                    = ⟨p.1, 0, hd.ends, p.2⟩ :: heldBookings todo hd.ends := rfl
                have gone : ¬ (⟨p.1, 0, hd.ends, p.2⟩ : Booking).covers i u = true := by
                  simp only [Booking.covers_iff]
                  omega
                rw [cons]
                simp only [load_append, load_cons, demandOn_append, demandOn_cons, ite_eq_right gone,
                  ite_eq_left c]
                have := load_le_demandOn others i u d
                have := load_le_demandOn (heldBookings done ends) i u d
                have := load_le_demandOn (heldBookings todo hd.ends) i u d
                omega
              omega
            · have := loads u d
              by_cases x : max hd.ends now ≤ u ∧ u < ends
              · rw [ite_eq_left x]
                rw [ite_eq_right (by omega), ite_eq_left ⟨c, x.2⟩] at this
                omega
              · rw [ite_eq_right x]
                by_cases y : u < hd.ends
                · rw [ite_eq_left ⟨c, y⟩, ite_eq_left ⟨c, by omega⟩] at this
                  omega
                · rw [ite_eq_right (by omega), ite_eq_right (by omega)] at this
                  omega
          · rename_i sooner
            refine l.give (by omega) (by omega) fun u g _ d => ?_
            have := loads u d
            by_cases x : max ends now ≤ u ∧ u < hd.ends
            · rw [ite_eq_left x]
              rw [ite_eq_left ⟨c, x.2⟩, ite_eq_right (by omega)] at this
              omega
            · rw [ite_eq_right x]
              by_cases y : u < ends
              · rw [ite_eq_left ⟨c, by omega⟩, ite_eq_left ⟨c, y⟩] at this
                omega
              · rw [ite_eq_right (by omega), ite_eq_right (by omega)] at this
                omega
        · rename_i c
          subst hn
          refine l.congr fun u _ _ d => ?_
          have := loads u d
          rw [ite_eq_right (fun e => c e.1), ite_eq_right (fun e => c e.1)] at this
          omega
  have start : ∀ i n, s.nodes[i]? = some n → Ledger n.node.cap n.base
      (others ++ (heldBookings [] ends ++ heldBookings hd.nodes hd.ends)) i now :=
    fun i n hn => (h.base i n hn).congr fun u _ _ d => by
      rw [show heldBookings [] ends = [] from rfl, List.nil_append, load_perm eperm, load_append,
        load_append]
      omega
  obtain ⟨same, ledger⟩ := moved hd.nodes [] s.nodes rfl rfl start
  have held : (s.held.map fun x => if x.job == job then { x with ends := ends } else x)
      = A ++ { hd with ends := ends } :: B := by
    rw [eheld]
    exact map_replace ejob noA noB rfl
  have running : ((A ++ { hd with ends := ends } :: B).flatMap
      fun h => heldBookings h.nodes h.ends).Perm (others ++ heldBookings hd.nodes ends) := by
    rw [← eothers]
    exact running_split.trans List.perm_append_comm
  have ids : (A ++ { hd with ends := ends } :: B).map (·.job) = s.heldIds := by
    unfold Sched.heldIds
    rw [eheld]
    simp
  rw [held]
  refine ⟨?_, h.time, fun i n hn => ?_, fun c => by cases c⟩
  · refine h.sound.fewer same (ids ▸ h.sound.ids) (ids ▸ List.Sublist.refl _) (fun x hx => ?_)
      (fun i d => ?_) fun b hb => ?_
    · rcases List.mem_append.mp hx with c | c
      · exact h.sound.ends x (by rw [eheld]; exact List.mem_append_left _ c)
      rcases List.mem_cons.mp c with rfl | c
      · exact le
      · exact h.sound.ends x (by rw [eheld]; simp [c])
    · rw [demandOn_perm running, demandOn_perm eperm, demandOn_append, demandOn_append,
        demandOn_heldBookings hd.nodes ends hd.ends]
      omega
    · rcases List.mem_append.mp (running.mem_iff.mp hb) with c | c
      · exact h.sound.cored b (eperm.mem_iff.mpr (List.mem_append_right _ c))
      · obtain ⟨p, hp, rfl⟩ := List.mem_map.mp c
        exact h.sound.cored ⟨p.1, 0, hd.ends, p.2⟩ (eperm.mem_iff.mpr
          (List.mem_append_left _ (List.mem_map.mpr ⟨p, hp, rfl⟩)))
  · exact (ledger i n hn).congr fun u _ _ d => load_perm running i u d

/-! ## Queueing a job -/

theorem insertIdx_takeWhile {α : Type} (p : α → Bool) (a : α) (l : List α) :
    l.insertIdx (l.takeWhile p).length a = l.takeWhile p ++ a :: l.dropWhile p := by
  induction l with
  | nil => rfl
  | cons x l ih =>
    by_cases h : p x = true
    · rw [List.takeWhile_cons_of_pos h, List.dropWhile_cons_of_pos h, List.length_cons,
        List.insertIdx_succ_cons, ih, List.cons_append]
    · rw [List.takeWhile_cons_of_neg h, List.dropWhile_cons_of_neg h]
      rfl

theorem of_mem_takeWhile {α : Type} {p : α → Bool} {l : List α} {x : α}
    (h : x ∈ l.takeWhile p) : p x = true := by
  induction l with
  | nil => cases h
  | cons a l ih =>
    by_cases c : p a = true
    · rw [List.takeWhile_cons_of_pos c] at h
      rcases List.mem_cons.mp h with rfl | h
      · exact c
      · exact ih h
    · rw [List.takeWhile_cons_of_neg c] at h
      cases h

theorem dropWhile_head {α : Type} {p : α → Bool} {l r : List α} {x : α}
    (h : l.dropWhile p = x :: r) : p x = false := by
  induction l with
  | nil => simp at h
  | cons a l ih =>
    by_cases c : p a = true
    · rw [List.dropWhile_cons_of_pos c] at h
      exact ih h
    · rw [List.dropWhile_cons_of_neg c] at h
      cases h
      simpa using c

theorem Rank.le_trans {a b c : Rank} (h : a.le b = true) (g : b.le c = true) : a.le c = true := by
  unfold Rank.le at *
  simp only [Bool.or_eq_true, decide_eq_true_eq, Bool.and_eq_true, beq_iff_eq] at *
  omega

theorem Rank.le_total (a b : Rank) : a.le b = true ∨ b.le a = true := by
  unfold Rank.le
  simp only [Bool.or_eq_true, decide_eq_true_eq, Bool.and_eq_true, beq_iff_eq]
  omega

theorem sorted_insert {q : List Entry} (e : Entry) (h : Sorted q) :
    Sorted (q.insertIdx (insertPos q e.rank) e) := by
  unfold insertPos
  rw [insertIdx_takeWhile]
  have whole : q.takeWhile (fun x => x.rank.le e.rank) ++ q.dropWhile (fun x => x.rank.le e.rank)
      = q := List.takeWhile_append_dropWhile
  unfold Sorted at h ⊢
  rw [← whole, List.pairwise_append] at h
  obtain ⟨front, back, across⟩ := h
  -- Everything from the first later entry on is not ahead of `e`.
  have after : ∀ b ∈ q.dropWhile (fun x => x.rank.le e.rank), e.rank.le b.rank = true := by
    intro b hb
    cases rest : q.dropWhile (fun x => x.rank.le e.rank) with
    | nil => rw [rest] at hb; cases hb
    | cons x r =>
      have later : e.rank.le x.rank = true := by
        have := dropWhile_head rest
        rcases Rank.le_total x.rank e.rank with c | c
        · rw [c] at this
          cases this
        · exact c
      rw [rest] at hb back
      rcases List.mem_cons.mp hb with rfl | hb
      · exact later
      · exact Rank.le_trans later ((List.pairwise_cons.mp back).1 b hb)
  refine List.pairwise_append.mpr ⟨front, List.pairwise_cons.mpr ⟨after, back⟩, fun a ha b hb => ?_⟩
  rcases List.mem_cons.mp hb with rfl | hb
  · have := of_mem_takeWhile ha
    exact this
  · exact across a ha b hb

theorem liveCount_insert (q : List Entry) (e : Entry) (live : e.dead = false) (r : Rank) :
    liveCount (q.insertIdx (insertPos q e.rank) e) r
      = liveCount q r + if e.rank = r then 1 else 0 := by
  unfold insertPos
  rw [insertIdx_takeWhile]
  have whole : liveCount q r
      = liveCount (q.takeWhile fun x => x.rank.le e.rank) r
        + liveCount (q.dropWhile fun x => x.rank.le e.rank) r := by
    unfold liveCount
    rw [← List.countP_append, List.takeWhile_append_dropWhile]
  rw [whole]
  simp only [liveCount, List.countP_append, List.countP_cons, live, Bool.not_false, Bool.and_true,
    beq_iff_eq]
  omega

theorem mem_insert {q : List Entry} {e x : Entry} {n : Nat} (h : x ∈ q.insertIdx n e) :
    x = e ∨ x ∈ q := by
  obtain ⟨i, hi⟩ := List.mem_iff_getElem?.mp h
  rw [List.getElem?_insertIdx] at hi
  split at hi
  · exact Or.inr (List.mem_of_getElem? hi)
  split at hi
  · split at hi
    · exact Or.inl (Option.some.inj hi).symm
    · cases hi
  · exact Or.inr (List.mem_of_getElem? hi)

/-- The state `enqueue` would leave if it stopped here. -/
def Sched.withRanks (s : Sched) (job : Nat) (acc : List Rank) : Sched :=
  { s with ranks := s.ranks.filter (·.1 != job) ++ [(job, acc)] }

theorem ranksOf_withRanks (s : Sched) (job j : Nat) (acc : List Rank) :
    (s.withRanks job acc).ranksOf j = if j = job then acc else s.ranksOf j := by
  have old := ranksOf_without s.ranks job j
  unfold Sched.withRanks Sched.ranksOf
  simp only [List.find?_append]
  by_cases c : j = job
  · rw [ite_eq_left c] at old
    have none_ : (s.ranks.filter (·.1 != job)).find? (·.1 == j) = none := by
      refine List.find?_eq_none.mpr fun a ha e => ?_
      have := (List.mem_filter.mp ha).2
      simp only [bne_iff_ne, ne_eq] at this
      exact this ((by simpa using e : a.1 = j).trans c)
    rw [ite_eq_left c, none_]
    simp [c]
  · rw [ite_eq_right c] at old ⊢
    have other : List.find? (·.1 == j) [(job, acc)] = none := by
      simp [Ne.symm c]
    rw [other, Option.or_none]
    exact old

theorem Sched.intern_spec (s : Sched) (sh : Shape) :
    ∃ shapes, (s.intern sh).1 = { s with shapes := shapes } ∧ (s.intern sh).2 < shapes.length ∧
      s.shapes.length ≤ shapes.length ∧ (∀ i < s.shapes.length, shapes[i]? = s.shapes[i]?) ∧
      shapes[(s.intern sh).2]? = some sh ∧ ∀ x ∈ shapes, x ∈ s.shapes ∨ x = sh := by
  unfold Sched.intern
  split
  · rename_i i hi
    obtain ⟨lt, here, _⟩ := List.findIdx?_eq_some_iff_getElem.mp hi
    refine ⟨s.shapes, rfl, lt, Nat.le_refl _, fun _ _ => rfl, ?_, fun x hx => Or.inl hx⟩
    rw [List.getElem?_eq_getElem lt]
    simpa using here
  · refine ⟨s.shapes ++ [sh], rfl, by simp, by simp, fun i hi => List.getElem?_append_left hi,
      by simp, fun x hx => ?_⟩
    rcases List.mem_append.mp hx with c | c
    · exact Or.inl c
    · exact Or.inr (List.mem_singleton.mp c)

theorem Inv.enqueueIn {s : Sched} {now job priority limit : Nat} {res : Request}
    {oneClient : Bool} {throttle : Option (Nat × Nat)} {gres nodeName : String → Option Nat}
    (input : ShapeInput s.parts res) (new : job ∉ s.heldIds) (acc : List Rank) (part : Nat)
    (h : Inv (s.withRanks job acc) now) :
    let r := Sched.enqueueIn job priority res limit oneClient throttle gres nodeName (s, acc) part
    Inv (r.1.withRanks job r.2) now ∧ r.1.parts = s.parts ∧ r.1.heldIds = s.heldIds := by
  unfold Sched.enqueueIn
  simp only
  split
  · exact ⟨h, rfl, rfl⟩
  rename_i sh e
  obtain ⟨shapeOk, fit, _⟩ := shape_ok input e
  obtain ⟨shapes, interned, small, grown, grown_get, _, among⟩ := s.intern_spec sh
  rw [interned]
  generalize eid : (s.intern sh).2 = sid at small
  generalize erank : Rank.new (((s.parts.getD part none).map (·.priorityTier)).getD 1) priority job
    = rank
  have rjob : rank.job = job := by rw [← erank]; rfl
  generalize eentry : (⟨rank, job, sid, throttle.map (·.1), .none, false⟩ : Entry) = entry
  have erank' : entry.rank = rank := by rw [← eentry]
  have ejob : entry.job = job := by rw [← eentry]
  have eshape : entry.shape = sid := by rw [← eentry]
  have elive : entry.dead = false := by rw [← eentry]
  generalize eat : insertPos s.queue rank = at_
  have eq' : s.queue.insertIdx at_ entry
      = s.queue.insertIdx (insertPos s.queue entry.rank) entry := by rw [erank', eat]
  -- The new state, whether or not the pass stays valid.
  let F : Pass → Sched := fun pass =>
    { s with shapes := shapes, queue := s.queue.insertIdx at_ entry, pass := pass }
  have inv : ∀ pass : Pass, (pass.valid = true → s.pass.valid = true) → pass.starts = s.pass.starts →
      Inv ((F pass).withRanks job (acc ++ [rank])) now := by
    intro pass valid starts
    have ranksOf : ∀ j, ((F pass).withRanks job (acc ++ [rank])).ranksOf j
        = if j = job then acc ++ [rank] else s.ranksOf j := fun j =>
      ranksOf_withRanks (F pass) job j _
    have old : ∀ j, (s.withRanks job acc).ranksOf j = if j = job then acc else s.ranksOf j :=
      fun j => ranksOf_withRanks s job j acc
    refine ⟨?_, h.time, h.base, fun v => ?_⟩
    · refine { h.sound with
        shapes := fun x hx => ?_, entries := fun x hx => ?_, sorted := ?_, ranked := fun r => ?_,
        ranks_jobs := fun p hp r hr => ?_, unheld := fun x hx live => ?_ }
      · rcases among x hx with c | c
        · exact h.sound.shapes x c
        · exact c ▸ ⟨shapeOk, fit⟩
      · rcases mem_insert hx with c | c
        · subst c
          rw [eshape, erank', ejob, rjob]
          exact ⟨small, rfl⟩
        · exact ⟨Nat.lt_of_lt_of_le (h.sound.entries x c).1 grown, (h.sound.entries x c).2⟩
      · show Sorted (s.queue.insertIdx at_ entry)
        rw [eq']
        exact sorted_insert entry h.sound.sorted
      · rw [ranksOf]
        show liveCount (s.queue.insertIdx at_ entry) r ≤ _
        rw [eq', liveCount_insert _ _ elive, erank']
        have before : liveCount s.queue r ≤ ((s.withRanks job acc).ranksOf r.job).count r :=
          h.sound.ranked r
        rw [old] at before
        by_cases c : rank = r
        · have : r.job = job := by rw [← c]; exact rjob
          rw [ite_eq_left this] at before ⊢
          rw [ite_eq_left c, List.count_append, c, List.count_singleton_self]
          omega
        · rw [ite_eq_right c]
          split
          · rename_i d
            rw [ite_eq_left d] at before
            rw [List.count_append]
            omega
          · rename_i d
            rw [ite_eq_right d] at before
            omega
      · rcases List.mem_append.mp hp with c | c
        · exact h.sound.ranks_jobs p (List.mem_append_left _ c) r hr
        · rw [List.mem_singleton.mp c] at hr ⊢
          rcases List.mem_append.mp hr with d | d
          · exact h.sound.ranks_jobs (job, acc) (List.mem_append_right _ (List.mem_singleton_self _)) r d
          · rw [List.mem_singleton.mp d]
            exact rjob
      · rcases mem_insert hx with c | c
        · rw [c, ejob]
          exact new
        · exact h.sound.unheld x c live
    · obtain ⟨P, p⟩ := h.plans (valid v)
      have subset : ∀ x ∈ s.shapes, x ∈ shapes := fun x hx => by
        obtain ⟨i, hi⟩ := List.mem_iff_getElem?.mp hx
        have lt := (List.getElem?_eq_some_iff.mp hi).1
        exact List.mem_of_getElem? ((grown_get i lt).trans hi)
      exact ⟨P, starts.trans p.starts, p.cored,
        fun q hq => let ⟨x, hx, e⟩ := p.shaped q hq; ⟨x, subset x hx, e⟩, p.ledger⟩
  split
  · exact ⟨inv _ (fun c => by cases c) rfl, rfl, rfl⟩
  · exact ⟨inv _ id rfl, rfl, rfl⟩

/-- A job without entries may be given an empty list of ranks. -/
theorem Inv.unrank {s : Sched} {now job : Nat} (h : Inv s now)
    (unqueued : ∀ e ∈ s.queue, e.job = job → e.dead = true) : Inv (s.withRanks job []) now := by
  have ranks : ∀ j, (s.withRanks job []).ranksOf j = if j = job then [] else s.ranksOf j :=
    fun j => ranksOf_withRanks s job j []
  refine ⟨?_, h.time, h.base, fun v => ?_⟩
  · refine { h.sound with ranked := fun r => ?_, ranks_jobs := fun p hp r hr => ?_ }
    · rw [ranks]
      split
      · rename_i c
        have : liveCount s.queue r = 0 := by
          refine List.countP_eq_zero.mpr fun e he x => ?_
          simp only [Bool.and_eq_true, beq_iff_eq, Bool.not_eq_true'] at x
          have : e.job = job := by rw [← (h.sound.entries e he).2, x.1]; exact c
          rw [unqueued e he this] at x
          exact Bool.noConfusion x.2
        show liveCount s.queue r ≤ _
        omega
      · exact h.sound.ranked r
    · rcases List.mem_append.mp hp with c | c
      · exact h.sound.ranks_jobs p (List.mem_filter.mp c).1 r hr
      · rw [List.mem_singleton.mp c] at hr
        cases hr
  · obtain ⟨P, p⟩ := h.plans v
    exact ⟨P, p.starts, p.cored, p.shaped, p.ledger⟩

/-- Queueing a job that is neither running nor queued, as the controller does: it dequeues a
job before it queues it anew. -/
theorem Inv.enqueue {s : Sched} {now : Nat} (h : Inv s now) (job priority : Nat) (parts : List Nat)
    (res : Request) (limit : Nat) (oneClient : Bool) (throttle : Option (Nat × Nat))
    (gres nodeName : String → Option Nat) (input : ShapeInput s.parts res) (new : job ∉ s.heldIds)
    (unqueued : ∀ e ∈ s.queue, e.job = job → e.dead = true) :
    Inv (s.enqueue job priority parts res limit oneClient throttle gres nodeName) now := by
  unfold Sched.enqueue
  simp only
  have only : ∃ throttles, s.limitArray throttle = { s with throttles := throttles } := by
    unfold Sched.limitArray
    split
    · split
      · exact ⟨_, rfl⟩
      · exact ⟨_, rfl⟩
    · exact ⟨s.throttles, rfl⟩
  obtain ⟨throttles, e0⟩ := only
  rw [e0]
  generalize es0 : ({ s with throttles := throttles } : Sched) = s0
  have h0 : Inv s0 now := by
    rw [← es0]
    exact h.irrelevant (remembered := s.remembered) rfl id rfl
  have go : ∀ (l : List Nat) (p : Sched × List Rank), Inv (p.1.withRanks job p.2) now →
      p.1.parts = s.parts → p.1.heldIds = s.heldIds →
      let r := l.foldl (Sched.enqueueIn job priority res limit oneClient throttle gres nodeName) p
      Inv (r.1.withRanks job r.2) now := by
    intro l
    induction l with
    | nil => intro p inv _ _; exact inv
    | cons x l ih =>
      intro p inv parts held
      have step := Inv.enqueueIn (s := p.1) (priority := priority) (limit := limit)
        (oneClient := oneClient) (throttle := throttle) (gres := gres) (nodeName := nodeName)
        (parts ▸ input) (held ▸ new) p.2 x inv
      exact ih _ step.1 (step.2.1.trans parts) (step.2.2.trans held)
  refine go parts (s0, []) (h0.unrank ?_) (by rw [← es0]) (by rw [← es0]; rfl)
  rw [← es0]
  exact unqueued
/-! ## Rebuilding after a restart -/

/-- What `hold` books for an allocation. -/
def Sched.allocBookings (s : Sched) (alloc : List NodeAlloc) (ends : Nat) : List Booking :=
  alloc.filterMap fun a => (s.nodes[a.node]?).map fun n => ⟨a.node, 0, ends, n.node.amountOf a⟩

/-- `hold` keeps the invariant if the nodes still have everything their jobs hold, which is
what `Core::is_settled` checks before the controller calls it. -/
theorem Inv.hold {s : Sched} {now : Nat} (h : Inv s now) (job : Nat) (alloc : List NodeAlloc)
    {ends : Nat} (le : ends ≤ FAR) (throttle : Option (Nat × Nat))
    (stale : s.pass.valid = false) (new : job ∉ s.heldIds)
    (unqueued : ∀ e ∈ s.queue, e.job = job → e.dead = true)
    (fits : ∀ i n, s.nodes[i]? = some n → ∀ d,
      demandOn (s.running ++ s.allocBookings alloc ends) i d ≤ amt n.node.cap d)
    (cored : ∀ b ∈ s.allocBookings alloc ends, 0 < amt b.amount CORES) :
    Inv (s.hold job alloc now ends throttle) now := by
  unfold Sched.hold
  simp only
  have early := h.time
  have go : ∀ (rest : List NodeAlloc) (p : Sched × List (Nat × Vec)),
      p.1 = { s with nodes := p.1.nodes } →
      p.1.nodes.map (fun n => (n.node, n.usable)) = s.nodes.map (fun n => (n.node, n.usable)) →
      (∀ i n, p.1.nodes[i]? = some n → Ledger n.node.cap n.base
        (s.running ++ heldBookings p.2 ends) i now) →
      heldBookings p.2 ends ++ s.allocBookings rest ends = s.allocBookings alloc ends →
      let r := rest.foldl (holdStep now ends) p
      r.1 = { s with nodes := r.1.nodes } ∧
        r.1.nodes.map (fun n => (n.node, n.usable)) = s.nodes.map (fun n => (n.node, n.usable)) ∧
        (∀ i n, r.1.nodes[i]? = some n → Ledger n.node.cap n.base
          (s.running ++ heldBookings r.2 ends) i now) ∧
        heldBookings r.2 ends = s.allocBookings alloc ends := by
    intro rest
    induction rest with
    | nil =>
      intro p whole same ledger sum
      refine ⟨whole, same, ledger, ?_⟩
      simpa [Sched.allocBookings] using sum
    | cons a rest ih =>
      intro p whole same ledger sum
      rw [List.foldl_cons]
      have node : ∀ i : Nat, (p.1.nodes[i]?).map (fun n : NodeState => (n.node, n.usable))
          = (s.nodes[i]?).map fun n : NodeState => (n.node, n.usable) := fun i => by
        rw [← List.getElem?_map, ← List.getElem?_map, same]
      unfold holdStep
      cases hn : p.1.nodes[a.node]? with
      | none =>
        have : s.nodes[a.node]? = none := by
          have := node a.node
          rw [hn] at this
          cases c : s.nodes[a.node]? with
          | none => rfl
          | some x => rw [c] at this; cases this
        refine ih p whole same ledger ?_
        rw [← sum]
        simp [Sched.allocBookings, this]
      | some n =>
        have : ∃ m, s.nodes[a.node]? = some m ∧ m.node = n.node := by
          have := node a.node
          rw [hn] at this
          cases c : s.nodes[a.node]? with
          | none => rw [c] at this; cases this
          | some x =>
            rw [c] at this
            simp only [Option.map_some, Option.some.injEq, Prod.mk.injEq] at this
            exact ⟨x, rfl, this.1.symm⟩
        obtain ⟨m, hm, same_node⟩ := this
        have booked : heldBookings (p.2 ++ [(a.node, n.node.amountOf a)]) ends
            = heldBookings p.2 ends ++ [⟨a.node, 0, ends, n.node.amountOf a⟩] := by
          simp [heldBookings]
        have rest_eq : s.allocBookings (a :: rest) ends
            = ⟨a.node, 0, ends, n.node.amountOf a⟩ :: s.allocBookings rest ends := by
          simp [Sched.allocBookings, hm, same_node]
        have keeps : (p.1.nodes.modify a.node (·.start now ends (n.node.amountOf a))).map
            (fun n => (n.node, n.usable)) = p.1.nodes.map fun n => (n.node, n.usable) := by
          refine map_modify_of_keeps _ (fun _ => ?_) _ _
          rfl
        refine ih _ (by rw [whole]) (keeps.trans same) (fun i k hk => ?_) ?_
        · show Ledger k.node.cap k.base (s.running ++ heldBookings (p.2 ++ [_]) ends) i now
          change (p.1.nodes.modify a.node _)[i]? = some k at hk
          rw [List.getElem?_modify] at hk
          cases hj : p.1.nodes[i]? with
          | none => rw [hj] at hk; cases hk
          | some j =>
            rw [hj] at hk
            simp only [Option.map_eq_map, Option.map_some, Option.some.injEq] at hk
            have l := ledger i j hj
            split at hk
            · rename_i c
              subst hk
              have j_eq : j = n := by
                rw [← c, hn] at hj
                exact (Option.some.inj hj).symm
              refine l.advancedTake early (fun u _ _ g d => ?_) fun u g _ d => ?_
              · have sum' := l.sum u (by omega) g d
                have cap : demandOn (s.running ++ heldBookings p.2 ends) i d
                    + amt (n.node.amountOf a) d ≤ amt j.node.cap d := by
                  have := fits i m (c ▸ hm) d
                  rw [same_node, ← j_eq] at this
                  rw [← sum, rest_eq] at this
                  simp only [demandOn_append, demandOn_cons] at this ⊢
                  rw [ite_eq_left c, j_eq] at this
                  rw [j_eq]
                  omega
                have := load_le_demandOn (s.running ++ heldBookings p.2 ends) i u d
                omega
              · rw [booked, ← List.append_assoc, load_append, load_cons, load_nil, Nat.add_zero]
                congr 1
                simp [Booking.covers, c, g]
            · rename_i c
              subst hk
              refine l.congr fun u _ _ d => ?_
              rw [booked, ← List.append_assoc, load_append, load_cons, load_nil]
              simp [Booking.covers, c]
        · show heldBookings (p.2 ++ [_]) ends ++ _ = _
          rw [booked, List.append_assoc, ← sum, rest_eq]
          rfl
  obtain ⟨whole, same, ledger, all⟩ := go alloc (s, []) rfl rfl
    (fun i n hn => by simpa [heldBookings] using h.base i n hn) (by simp [heldBookings])
  generalize alloc.foldl (holdStep now ends) (s, []) = r at whole same ledger all ⊢
  unfold Sched.track
  rw [whole]
  simp only
  have held : s.held.filter (·.job != job) = s.held :=
    List.filter_eq_self.mpr fun x hx => by
      simp only [bne_iff_ne, ne_eq]
      exact fun c => new (List.mem_map.mpr ⟨x, hx, c⟩)
  rw [held]
  have running : ((s.held ++ [(⟨job, ends, r.2, throttle.map (·.1)⟩ : Held)]).flatMap
      fun x : Held => heldBookings x.nodes x.ends) = s.running ++ heldBookings r.2 ends := by
    simp [Sched.running]
  refine ⟨?_, h.time, fun i n hn => ?_, fun c => ?_⟩
  · obtain ⟨ok, nodes⟩ := ok_of_nodes h.sound same
    have base := h.sound.with_nodes (pass := s.pass) nodes ok
    refine { base with
      unheld := fun e he live c => ?_, ids := ?_, ends := fun x hx => ?_,
      fits := fun i n hn d => ?_, cored := fun b hb => ?_ }
    · unfold Sched.heldIds at c
      rw [List.map_append] at c
      rcases List.mem_append.mp c with c | c
      · exact h.sound.unheld e he live c
      · simp only [List.map_cons, List.map_nil, List.mem_singleton] at c
        rw [unqueued e he c] at live
        cases live
    · show (List.map _ _).Nodup
      rw [List.map_append]
      refine List.nodup_append.mpr ⟨h.sound.ids, List.pairwise_singleton _ _, fun a ha b hb => ?_⟩
      simp only [List.map_cons, List.map_nil, List.mem_singleton] at hb
      rw [hb]
      exact fun c => new (c ▸ ha)
    · rcases List.mem_append.mp hx with c | c
      · exact h.sound.ends x c
      · rw [List.mem_singleton.mp c]
        exact le
    · show demandOn (List.flatMap _ _) i d ≤ _
      rw [running, all]
      have nodes' : (s.nodes.map NodeState.node)[i]? = some n.node := by
        rw [← nodes, List.getElem?_map]
        exact congrArg (Option.map NodeState.node) hn
      rw [List.getElem?_map] at nodes'
      obtain ⟨m, hm, e⟩ := Option.map_eq_some_iff.mp nodes'
      exact e ▸ fits i m hm d
    · change b ∈ List.flatMap _ _ at hb
      rw [running, all] at hb
      rcases List.mem_append.mp hb with c | c
      · exact h.sound.cored b c
      · exact cored b c
  · show Ledger _ _ (List.flatMap _ _) i now
    rw [running]
    exact ledger i n hn
  · change s.pass.valid = true at c
    rw [stale] at c
    cases c

/-! ## Beginning a pass -/

theorem Sched.setEnd_keeps (s : Sched) (job now ends : Nat) :
    (s.setEnd job now ends).queue = s.queue ∧ (s.setEnd job now ends).shapes = s.shapes ∧
      (s.setEnd job now ends).reserveDepth = s.reserveDepth ∧
      (s.setEnd job now ends).compareAbove = s.compareAbove ∧
      (s.setEnd job now ends).plain = s.plain ∧ (s.setEnd job now ends).ranks = s.ranks ∧
      (s.setEnd job now ends).throttles = s.throttles := by
  unfold Sched.setEnd
  split
  · exact ⟨rfl, rfl, rfl, rfl, rfl, rfl, rfl⟩
  split
  · exact ⟨rfl, rfl, rfl, rfl, rfl, rfl, rfl⟩
  · exact ⟨rfl, rfl, rfl, rfl, rfl, rfl, rfl⟩

theorem Sched.setEnd_held (s : Sched) (ids : s.heldIds.Nodup) (job now ends : Nat) :
    (s.setEnd job now ends).held
      = s.held.map fun x => if x.job == job then { x with ends := ends } else x := by
  unfold Sched.setEnd
  split
  · rename_i none_
    have no := List.find?_eq_none.mp none_
    conv => lhs; rw [← List.map_id s.held]
    refine List.map_congr_left fun x hx => ?_
    rw [ite_eq_right (no x hx)]
    rfl
  rename_i hd found
  split
  · rename_i same
    obtain ⟨A, B, eheld, ejob, noA, noB⟩ := held_split ids found
    rw [eheld]
    exact (map_replace ejob noA noB (by rw [← same])).symm
  · rfl

theorem Inv.setEnds {now ends : Nat} (le : ends ≤ FAR) (L : List Held) {s : Sched}
    (h : Inv s now) :
    let t := L.foldl (fun s h => s.setEnd h.job now ends) s
    Inv t now ∧
      t.held = s.held.map (fun x => if x.job ∈ L.map (·.job) then { x with ends := ends } else x) ∧
      t.queue = s.queue ∧ t.shapes = s.shapes ∧ t.reserveDepth = s.reserveDepth ∧
      t.compareAbove = s.compareAbove ∧ t.plain = s.plain ∧ t.ranks = s.ranks ∧
      t.throttles = s.throttles := by
  induction L generalizing s with
  | nil =>
    refine ⟨h, ?_, rfl, rfl, rfl, rfl, rfl, rfl, rfl⟩
    simp
  | cons x L ih =>
    obtain ⟨inv, held, q, sh, d, c, p, r, th⟩ := ih (h.setEnd x.job le)
    obtain ⟨q', sh', d', c', p', r', th'⟩ := s.setEnd_keeps x.job now ends
    refine ⟨inv, ?_, q.trans q', sh.trans sh', d.trans d', c.trans c', p.trans p', r.trans r',
      th.trans th'⟩
    rw [List.foldl_cons, held, s.setEnd_held h.sound.ids, List.map_map]
    refine List.map_congr_left fun y _ => ?_
    simp only [Function.comp, List.map_cons, List.mem_cons]
    by_cases a : y.job = x.job
    · have e : (y.job == x.job) = true := by simpa using a
      rw [ite_eq_left e, ite_eq_left (Or.inl a)]
      split <;> rfl
    · have e : ¬ (y.job == x.job) = true := by simpa using a
      rw [ite_eq_right e]
      by_cases b : y.job ∈ L.map (·.job)
      · rw [ite_eq_left b, ite_eq_left (Or.inr b)]
      · rw [ite_eq_right b, ite_eq_right (fun c => c.elim a b)]

theorem mem_overdue {s : Sched} {now : Nat} {h : Held} :
    h ∈ s.overdue now ↔ h ∈ s.held ∧ h.ends ≤ now := by
  unfold Sched.overdue
  rw [List.mem_mergeSort, List.mem_filter, decide_eq_true_eq]

theorem compact_eq (q : List Entry) : compact q = q ∨ compact q = q.filter (!·.dead) := by
  unfold compact
  simp only
  split
  · exact Or.inr rfl
  · exact Or.inl rfl

theorem compact_sublist (q : List Entry) : (compact q).Sublist q := by
  rcases compact_eq q with e | e <;> rw [e]
  · exact List.Sublist.refl _
  · exact List.filter_sublist

theorem liveCount_compact (q : List Entry) (r : Rank) : liveCount (compact q) r = liveCount q r := by
  rcases compact_eq q with e | e <;> rw [e]
  unfold liveCount
  rw [List.countP_filter]
  refine List.countP_congr fun x _ => ?_
  cases x.dead <;> simp

theorem Sched.beginPass_eq (s : Sched) (now : Nat) :
    s.beginPass now =
      let t := (s.overdue now).foldl (fun s h => s.setEnd h.job now (plus now 1)) s
      { t with nodes := t.nodes.map (·.reset now), room := roomOf (t.nodes.map (·.reset now)),
               queue := compact t.queue, pass := Pass.fresh } :=
  rfl

/-- After `begin_pass` the invariant holds, the pass is fresh and no job is past its
expected end: those that were are expected back one instant from now. -/
theorem Inv.beginPass {s : Sched} {now : Nat} (h : Inv s now) :
    Inv (s.beginPass now) now ∧ (s.beginPass now).pass = Pass.fresh ∧
      NotOverdue (s.beginPass now) now ∧
      (s.beginPass now).held = s.held.map (fun x =>
        if x.ends ≤ now then { x with ends := plus now 1 } else x) ∧
      (s.beginPass now).queue = compact s.queue ∧ (s.beginPass now).shapes = s.shapes ∧
      (s.beginPass now).reserveDepth = s.reserveDepth ∧ (s.beginPass now).plain = s.plain ∧
      (s.beginPass now).compareAbove = s.compareAbove := by
  have early := h.time
  have le : plus now 1 ≤ FAR := plus_le_far _ _
  have later : now < plus now 1 := lt_plus early (by omega)
  obtain ⟨inv, held, q, sh, d, c, p, _, _⟩ := Inv.setEnds le (s.overdue now) h
  generalize et : (s.overdue now).foldl (fun s h => s.setEnd h.job now (plus now 1)) s = t
    at inv held q sh d c p
  have ebegin : s.beginPass now
      = { t with nodes := t.nodes.map (·.reset now), room := roomOf (t.nodes.map (·.reset now)),
                 queue := compact t.queue, pass := Pass.fresh } := by
    rw [s.beginPass_eq, ← et]
  -- The jobs whose ends were moved are exactly those that were past them.
  have which : ∀ x ∈ s.held, x.job ∈ (s.overdue now).map (·.job) ↔ x.ends ≤ now := by
    intro x hx
    constructor
    · intro m
      obtain ⟨y, hy, e⟩ := List.mem_map.mp m
      obtain ⟨hy, past⟩ := mem_overdue.mp hy
      have : s.held.find? (·.job == x.job) = some y := by
        cases c : s.held.find? (·.job == x.job) with
        | none => exact absurd (List.find?_eq_none.mp c y hy) (by simp [e])
        | some z =>
          have zj : z.job = x.job := by simpa using List.find?_some c
          have zm := List.mem_of_find?_eq_some c
          have : z = y := by
            obtain ⟨A, B, eh, _, na, nb⟩ := held_split h.sound.ids c
            rw [eh] at hy
            rcases List.mem_append.mp hy with a | a
            · exact absurd e (zj ▸ na y a)
            rcases List.mem_cons.mp a with rfl | a
            · rfl
            · exact absurd e (zj ▸ nb y a)
          rw [this]
      have xx : s.held.find? (·.job == x.job) = some x := by
        cases c : s.held.find? (·.job == x.job) with
        | none => exact absurd (List.find?_eq_none.mp c x hx) (by simp)
        | some z =>
          obtain ⟨A, B, eh, zj, na, nb⟩ := held_split h.sound.ids c
          rw [eh] at hx
          rcases List.mem_append.mp hx with a | a
          · exact absurd rfl (na x a)
          rcases List.mem_cons.mp a with rfl | a
          · rfl
          · exact absurd rfl (nb x a)
      rw [this] at xx
      rw [← Option.some.inj xx]
      exact past
    · intro past
      exact List.mem_map.mpr ⟨x, mem_overdue.mpr ⟨hx, past⟩, rfl⟩
  have held' : t.held = s.held.map fun x =>
      if x.ends ≤ now then { x with ends := plus now 1 } else x := by
    rw [held]
    refine List.map_congr_left fun x hx => ?_
    by_cases a : x.ends ≤ now
    · rw [ite_eq_left a, ite_eq_left ((which x hx).mpr a)]
    · rw [ite_eq_right a, ite_eq_right (fun m => a ((which x hx).mp m))]
  have fresh : NotOverdue t now := by
    intro x hx
    rw [held'] at hx
    obtain ⟨y, _, e⟩ := List.mem_map.mp hx
    rw [← e]
    split
    · exact later
    · rename_i a
      omega
  rw [ebegin]
  refine ⟨?_, rfl, fresh, held', by rw [← q], sh, d, p, c⟩
  have nodes : (t.nodes.map (·.reset now)).map (fun n => (n.node, n.usable))
      = t.nodes.map fun n => (n.node, n.usable) := by
    simp [Function.comp_def, NodeState.reset]
  have base : ∀ i n, (t.nodes.map (·.reset now))[i]? = some n →
      Ledger n.node.cap n.base t.running i now := by
    intro i n hn
    rw [List.getElem?_map] at hn
    obtain ⟨m, hm, rfl⟩ := Option.map_eq_some_iff.mp hn
    exact (inv.base i m hm).advance (Nat.le_refl _) early
  obtain ⟨ok, node⟩ := ok_of_nodes inv.sound nodes
  have sound := inv.sound.with_nodes (pass := Pass.fresh) node ok
  refine ⟨?_, early, base, fun _ => ⟨[], rfl, (fun _ h => by cases h), (fun _ h => by cases h), fun i n hn => ?_⟩⟩
  · refine { sound with
      entries := fun e he => sound.entries e ((compact_sublist _).subset he)
      sorted := sound.sorted.sublist (compact_sublist _)
      ranked := fun r => by
        rw [show liveCount (compact t.queue) r = liveCount t.queue r from liveCount_compact _ _]
        exact sound.ranked r
      unheld := fun e he live => sound.unheld e ((compact_sublist _).subset he) live }
  · have sky : n.sky = n.base ∧ Ledger n.node.cap n.base t.running i now := by
      refine ⟨?_, base i n hn⟩
      rw [List.getElem?_map] at hn
      obtain ⟨m, _, rfl⟩ := Option.map_eq_some_iff.mp hn
      rfl
    show Ledger n.node.cap n.sky (t.running ++ ([] : List Plan).flatMap Plan.bookings) i now
    rw [sky.1, List.flatMap_nil, List.append_nil]
    exact sky.2

end Purr
