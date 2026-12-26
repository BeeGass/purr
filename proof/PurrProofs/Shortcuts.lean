import PurrProofs.Order

/-!
# Shortcuts

The pass does not look at a shape again once it has not fitted (`failed_in`); with many
candidate nodes it does not look at a shape that `at_least_as_hard_as` counts as at least
as hard as one that has not fitted; and it does not place a shape that asks more of every
node than any had free when the pass began (`beyond_room`). This file shows that none of
this changes any decision.

* `Fails.shrunk`: a shape that cannot start now still cannot after resources were taken or
  reserved.
* `Fails.harder`: with a sound comparison, a shape at least as hard as one that cannot
  start cannot start either. `hardSound_atLeastAsHard` shows the code's comparison sound.
* `Fails.later`: **time alone starts nothing**. While no job is past its end, what cannot
  start now cannot start later, so a failure remembered at one instant holds at the next.
* `beyondRoom_fails`: what asks more than any node has free has no place.
* `Reachable.run_plain`: in every state a controller can reach, the pass gives the same
  starts, reasons and state as the pass that takes none of these shortcuts.
-/

namespace Purr

/-! ## What cannot start -/

/-- No assignment of nodes can start the shape at `now`. -/
def Fails (v : View) (sh : Shape) (now : Nat) : Prop := ∀ P, ¬ Valid v sh now P

theorem fails_iff_place {v : View} {now : Nat} (ok : ViewOk v now) {sh : Shape}
    (shok : ShapeOk v sh) : Fails v sh now ↔ place v sh now (plus now sh.limit) = none := by
  constructor
  · intro f
    cases h : place v sh now (plus now sh.limit) with
    | none => rfl
    | some P => exact absurd (place_valid ok shok (Nat.le_refl _) ok.early h) (f P)
  · intro h P valid
    have := place_complete ok shok ok.early valid
    rw [h] at this
    cases this

/-- `v'` shows no more free than `v` from `t` on, on the same nodes. -/
def Shrunk (t : Nat) (v v' : View) : Prop :=
  ∀ (i : Nat) (n' : Seen), v'[i]? = some n' → ∃ n : Seen, v[i]? = some n ∧ n.node = n'.node ∧
    (n'.usable = true → n.usable = true) ∧ ∀ u, t ≤ u → VLe (n'.sky.value u) (n.sky.value u)

theorem Shrunk.refl (t : Nat) (v : View) : Shrunk t v v :=
  fun _ n h => ⟨n, h, rfl, id, fun _ _ => VLe.refl _⟩

theorem Shrunk.trans {t : Nat} {a b c : View} (h : Shrunk t a b) (g : Shrunk t b c) :
    Shrunk t a c := by
  intro i n hn
  obtain ⟨m, hm, node, usable, free⟩ := g i n hn
  obtain ⟨l, hl, node', usable', free'⟩ := h i m hm
  exact ⟨l, hl, node'.trans node, fun x => usable' (usable x),
    fun u g => (free u g).trans (free' u g)⟩

theorem Valid.shrunk {t : Nat} {v v' : View} (wf : ∀ n ∈ v, n.sky.WF)
    (wf' : ∀ n ∈ v', n.sky.WF) (h : Shrunk t v v') {sh : Shape} (hl : 0 < sh.limit) {s : Nat}
    (ts : t ≤ s) (hs : s < FAR) {P : Places} (valid : Valid v' sh s P) : Valid v sh s P := by
  refine { valid with each := fun p hp => ?_ }
  obtain ⟨n', hn', usable, fits, room, cores⟩ := valid.each p hp
  obtain ⟨n, hn, node, usable', free⟩ := h p.1 n' hn'
  refine ⟨n, hn, usable' usable, node ▸ fits, ?_, cores⟩
  refine Sky.le_windowMin (wf n (List.mem_of_getElem? hn)) (lt_plus hs hl) fun u a b => ?_
  exact (room.trans (Sky.windowMin_le (wf' n' (List.mem_of_getElem? hn')) a (Or.inl b))).trans
    (free u (Nat.le_trans ts a))

/-- **A shape that did not fit does not fit after more was taken.** -/
theorem Fails.shrunk {v v' : View} (wf : ∀ n ∈ v, n.sky.WF) (wf' : ∀ n ∈ v', n.sky.WF)
    {now : Nat} (h : Shrunk now v v') {sh : Shape} (hl : 0 < sh.limit) (early : now < FAR)
    (f : Fails v sh now) : Fails v' sh now :=
  fun P valid => f P (valid.shrunk wf wf' h hl (Nat.le_refl _) early)

/-- **A shape at least as hard as one that does not fit does not fit either**, for any sound
way of comparing shapes. -/
theorem Fails.harder {hard : Shape → Shape → Bool} (sound : HardSound hard) {v : View}
    {now : Nat} (ok : ViewOk v now) {x y : Shape} (okx : ShapeOk v x) (oky : ShapeOk v y)
    (fit : CandidatesFit v y) (h : hard x y = true) (f : Fails v y now) : Fails v x now :=
  fun P valid =>
    let ⟨Q, q⟩ := sound v now x y ok okx oky fit h now P (Nat.le_refl _) ok.early valid
    f Q q

/-! ## Skylines only shrink during a pass -/

theorem Sky.value_take_le {k : Sky} (h : k.WF) {a : Nat} (ha : a < FAR) (b : Nat) (x : Vec)
    (u : Nat) : VLe ((k.take a b x).value u) (k.value u) := by
  have later : ∀ u, k.origin ≤ u → VLe ((k.take a b x).value u) (k.value u) := by
    intro u hu
    rw [Sky.value_take h ha hu]
    split
    · intro d
      rw [amt_vsub]
      omega
    · exact VLe.refl _
  by_cases c : k.origin ≤ u
  · exact later u c
  · rw [Sky.value_before h (by omega), Sky.value_before (Sky.wf_take h ha x)
      (by rw [Sky.origin_take]; omega), Sky.origin_take]
    exact later _ (Nat.le_refl _)

/-- What placement sees of a list of nodes. -/
def viewOf (nodes : List NodeState) : View := nodes.map fun n => ⟨n.node, n.usable, n.sky⟩

/-- A change to some nodes that leaves each with no more free from `t` on, for nodes that are
in order in the sense of `Good`. -/
theorem shrunk_places (places : Places) (t : Nat) (f : Demand → NodeState → NodeState)
    (Good : NodeState → Prop)
    (hf : ∀ d n, Good n → Good (f d n) ∧ (f d n).node = n.node ∧ (f d n).usable = n.usable ∧
      ∀ u, t ≤ u → VLe ((f d n).sky.value u) (n.sky.value u))
    (nodes : List NodeState) (good : ∀ n ∈ nodes, Good n) :
    Shrunk t (viewOf nodes) (viewOf (places.foldl (fun ns p => ns.modify p.1 (f p.2)) nodes)) ∧
      ∀ n ∈ places.foldl (fun ns p => ns.modify p.1 (f p.2)) nodes, Good n := by
  induction places generalizing nodes with
  | nil => exact ⟨Shrunk.refl _ _, good⟩
  | cons p places ih =>
    have good' : ∀ n ∈ nodes.modify p.1 (f p.2), Good n := by
      intro n hn
      obtain ⟨i, hi⟩ := List.mem_iff_getElem?.mp hn
      rw [List.getElem?_modify] at hi
      obtain ⟨m, hm, e⟩ := Option.map_eq_some_iff.mp hi
      have old := good m (List.mem_of_getElem? hm)
      split at e
      · exact e ▸ (hf p.2 m old).1
      · exact e ▸ old
    have one : Shrunk t (viewOf nodes) (viewOf (nodes.modify p.1 (f p.2))) := by
      intro i n' hn
      unfold viewOf at hn ⊢
      rw [List.getElem?_map, List.getElem?_modify] at hn
      rw [List.getElem?_map]
      cases hm : nodes[i]? with
      | none => rw [hm] at hn; cases hn
      | some m =>
        rw [hm] at hn
        refine ⟨_, rfl, ?_⟩
        have old := good m (List.mem_of_getElem? hm)
        simp only [Option.map_eq_map, Option.map_some, Option.some.injEq] at hn
        subst hn
        split
        · obtain ⟨_, node, usable, less⟩ := hf p.2 m old
          exact ⟨node.symm, fun x => usable.symm.trans x, less⟩
        · exact ⟨rfl, id, fun _ _ => VLe.refl _⟩
    obtain ⟨rest, all⟩ := ih _ good'
    exact ⟨one.trans rest, all⟩

/-- What a node needs for `start` to take from it what one would expect. -/
def Startable (now : Nat) (n : NodeState) : Prop := n.sky.WF ∧ n.base.WF ∧ n.base.origin ≤ now

theorem Startable.start {n : NodeState} {now ends : Nat} (early : now < FAR) (x : Vec)
    (h : Startable now n) :
    Startable now (n.start now ends x) ∧
      ∀ u, now ≤ u → VLe ((n.start now ends x).sky.value u) (n.sky.value u) := by
  obtain ⟨sky, base, past⟩ := h
  have moved := Sky.wf_advance base early
  have taken := Sky.wf_take moved (b := ends) early x
  refine ⟨⟨?_, taken, ?_⟩, fun u g => ?_⟩
  · unfold NodeState.start NodeState.sky
    cases c : n.plan with
    | none => exact taken
    | some p =>
      unfold NodeState.sky at sky
      rw [c] at sky
      exact Sky.wf_take sky early x
  · show ((n.base.advance now).take now ends x).origin ≤ now
    rw [Sky.origin_take, Sky.origin_advance_le base past]
    exact Nat.le_refl _
  · rw [NodeState.value_start base past early g]
    exact Sky.value_take_le sky early _ _ _

/-! ## The past of a plan -/

/-- No plan starts before some job that holds something is due to end. -/
def PlansAfter (s : Sched) : Prop :=
  ∀ p ∈ s.pass.starts, ∃ x ∈ s.held, x.nodes ≠ [] ∧ x.ends ≤ p.2

/-- No job that holds anything is past its expected end. -/
def Quiet (s : Sched) (now : Nat) : Prop := ∀ x ∈ s.held, x.nodes ≠ [] → now < x.ends

theorem NotOverdue.quiet {s : Sched} {now : Nat} (h : NotOverdue s now) : Quiet s now :=
  fun x hx _ => h x hx

/-- With no end of a job between `now` and `a` there is no start of a plan either, so from
`now` to `a` nothing is taken or given back. -/
theorem free_until {s : Sched} {now : Nat} (plans : ∃ P, Planned s P now)
    (after : PlansAfter s) {a : Nat} (ha : a < FAR) (quiet : Quiet s a) :
    ∀ n ∈ s.view, ∀ u, now ≤ u → u ≤ a → VLe (n.sky.value a) (n.sky.value u) := by
  intro n hn u g g'
  obtain ⟨m, hm, rfl⟩ := List.mem_map.mp hn
  obtain ⟨i, hi⟩ := List.mem_iff_getElem?.mp hm
  obtain ⟨P, planned⟩ := plans
  have l := planned.ledger i m hi
  -- Every running job's booking covers both instants, and no plan covers the first.
  have running : ∀ t, t ≤ a → ∀ d, load s.running i t d = demandOn s.running i d := by
    intro t ht d
    refine load_eq_demandOn (fun b hb _ => ?_) d
    obtain ⟨x, hx, hb⟩ := List.mem_flatMap.mp hb
    have holds : x.nodes ≠ [] := fun c => by rw [c] at hb; cases hb
    obtain ⟨q, _, rfl⟩ := List.mem_map.mp hb
    exact ⟨Nat.zero_le _, Nat.lt_of_le_of_lt ht (quiet x hx holds)⟩
  have unplanned : ∀ d, load (P.flatMap Plan.bookings) i u d = 0 := by
    intro d
    have : (P.flatMap Plan.bookings).filter (fun b => b.covers i u) = [] := by
      refine List.filter_eq_nil_iff.mpr fun b hb c => ?_
      obtain ⟨p, hp, hb⟩ := List.mem_flatMap.mp hb
      obtain ⟨q, _, rfl⟩ := List.mem_map.mp hb
      have start : (p.job, p.at_) ∈ s.pass.starts := by
        rw [planned.starts]
        exact List.mem_map.mpr ⟨p, hp, rfl⟩
      obtain ⟨x, hx, holds, ends⟩ := after _ start
      have := quiet x hx holds
      have c := ((Booking.covers_iff _ _ _).mp c).2.1
      simp only at c ends
      omega
    simp [load, this]
  intro d
  have x := l.sum u g (by omega) d
  have y := l.sum a (by omega) ha d
  rw [load_append, unplanned, running u g'] at x
  rw [load_append, running a (Nat.le_refl _)] at y
  show amt (m.sky.value a) d ≤ amt (m.sky.value u) d
  omega

/-- A job that could start later, with nothing changing until then, could start now. -/
theorem Valid.earlier {v : View} (wf : ∀ n ∈ v, n.sky.WF) {sh : Shape} (hl : 0 < sh.limit)
    {now a : Nat} (le : now ≤ a) (ha : a < FAR)
    (flat : ∀ n ∈ v, ∀ u, now ≤ u → u ≤ a → VLe (n.sky.value a) (n.sky.value u)) {P : Places}
    (valid : Valid v sh a P) : Valid v sh now P := by
  refine { valid with each := fun p hp => ?_ }
  obtain ⟨n, hn, usable, fits, room, cores⟩ := valid.each p hp
  have mem := List.mem_of_getElem? hn
  refine ⟨n, hn, usable, fits, ?_, cores⟩
  have now_lt : now < FAR := Nat.lt_of_le_of_lt le ha
  refine Sky.le_windowMin (wf n mem) (lt_plus now_lt hl) fun u g b => ?_
  by_cases c : u < a
  · exact (room.trans (Sky.windowMin_le (wf n mem) (Nat.le_refl a) (Or.inl (lt_plus ha hl)))).trans
      (flat n mem u g (by omega))
  · exact room.trans (Sky.windowMin_le (wf n mem) (by omega)
      (Or.inl (Nat.lt_of_lt_of_le b (plus_mono le (Nat.le_refl _)))))

/-- **Time alone starts nothing.** While no job is past its end, what cannot start now
cannot start later either. -/
theorem Fails.later {s : Sched} {now now' : Nat} (h : Inv s now) (plans : ∃ P, Planned s P now)
    (after : PlansAfter s) (g : now ≤ now') (early : now' < FAR) (quiet : Quiet s now')
    {sh : Shape} (hl : 0 < sh.limit) (f : Fails s.view sh now) : Fails s.view sh now' := by
  intro P v
  have ok := h.viewOfPlans plans
  exact f P (v.earlier ok.sky hl g early (free_until plans after early quiet))

/-! ## The most that is free on any node

`beyond_room`: at the start of a pass the most free cores and the most free memory of any
node in service are noted, and a shape that asks more of every node than that is not placed.
-/

/-- No node in service has more cores or memory free at `now` than the pass noted. -/
def Roomy (s : Sched) (now : Nat) : Prop :=
  ∀ m ∈ s.view, m.usable = true →
    amt (m.sky.value now) CORES ≤ s.room.1 ∧ amt (m.sky.value now) MEM ≤ s.room.2

theorem Sky.value_origin {k : Sky} (h : k.WF) : k.value k.origin = k.first := by
  unfold Sky.value
  have i := h.incr
  cases c : k.rest with
  | nil => rfl
  | cons p r =>
    rw [c] at i
    obtain ⟨a, b⟩ := p
    simp only [valueFrom]
    rw [ite_eq_right (Nat.not_le.mpr i.1)]


theorem le_roomOf {nodes : List NodeState} {n : NodeState} (h : n ∈ nodes) (u : n.usable = true) :
    amt n.base.current CORES ≤ (roomOf nodes).1 ∧ amt n.base.current MEM ≤ (roomOf nodes).2 := by
  have both : ∀ (l : List NodeState) (a : Nat × Nat),
      (l.foldl (fun r n => (max r.1 (amt n.base.current CORES), max r.2 (amt n.base.current MEM))) a)
        = (l.foldl (fun m n => max m (amt n.base.current CORES)) a.1,
            l.foldl (fun m n => max m (amt n.base.current MEM)) a.2) := by
    intro l
    induction l with
    | nil => intro a; rfl
    | cons x l ih => intro a; rw [List.foldl_cons, ih, List.foldl_cons, List.foldl_cons]
  have mem : n ∈ nodes.filter (·.usable) := List.mem_filter.mpr ⟨h, u⟩
  unfold roomOf
  rw [both]
  exact ⟨(le_foldl_max (fun n : NodeState => amt n.base.current CORES) _ 0).2 n mem,
    (le_foldl_max (fun n : NodeState => amt n.base.current MEM) _ 0).2 n mem⟩

/-- A pass that begins notes the room there is. -/
theorem Roomy.beginPass {s : Sched} {now : Nat} (h : Inv s now) : Roomy (s.beginPass now) now := by
  intro m hm usable
  have nodes : (s.beginPass now).nodes
      = ((s.overdue now).foldl (fun s h => s.setEnd h.job now (plus now 1)) s).nodes.map
          (·.reset now) := by rw [s.beginPass_eq]
  have room : (s.beginPass now).room = roomOf (s.beginPass now).nodes := by rw [s.beginPass_eq]
  unfold Sched.view at hm
  obtain ⟨n, hn, rfl⟩ := List.mem_map.mp hm
  rw [room]
  have current : n.sky.value now = n.base.current := by
    rw [nodes] at hn
    obtain ⟨o, ho, rfl⟩ := List.mem_map.mp hn
    obtain ⟨moved, _⟩ := Inv.setEnds (plus_le_far now 1) (s.overdue now) h
    obtain ⟨i, hi⟩ := List.mem_iff_getElem?.mp ho
    have old := moved.base i o hi
    have wf := Sky.wf_advance old.wf h.time
    have origin := Sky.origin_advance_le old.wf old.past
    show (o.base.advance now).value now = (o.base.advance now).current
    have := Sky.value_origin wf
    rw [origin] at this
    exact this
  change amt (n.sky.value now) CORES ≤ _ ∧ amt (n.sky.value now) MEM ≤ _
  rw [current]
  exact le_roomOf hn usable

theorem Roomy.shrunk {s t : Sched} {now : Nat} (r : Roomy s now) (h : Shrunk now s.view t.view)
    (room : t.room = s.room) : Roomy t now := by
  intro m hm usable
  obtain ⟨i, hi⟩ := List.mem_iff_getElem?.mp hm
  obtain ⟨n, hn, _, keeps, less⟩ := h i m hi
  have old := r n (List.mem_of_getElem? hn) (keeps usable)
  have now_ := less now (Nat.le_refl _)
  rw [room]
  exact ⟨Nat.le_trans (now_ CORES) old.1, Nat.le_trans (now_ MEM) old.2⟩

theorem le_mul_divCeil {a b : Nat} (h : 0 < b) : a ≤ divCeil a b * b := by
  have d := Nat.div_add_mod (a + b - 1) b
  have m := Nat.mod_lt (a + b - 1) h
  unfold divCeil
  rw [Nat.mul_comm]
  omega

theorem divCeil_le {a c k : Nat} (h : 0 < c) (g : a ≤ k * c) : divCeil a c ≤ k := by
  unfold divCeil
  refine Nat.le_of_lt_succ ((Nat.div_lt_iff_lt_mul h).mpr ?_)
  rw [Nat.succ_mul]
  omega

/-- More threads to a core never need more cores. -/
theorem divCeil_anti {a b c : Nat} (h : 0 < b) (g : b ≤ c) : divCeil a c ≤ divCeil a b :=
  divCeil_le (Nat.lt_of_lt_of_le h g)
    (Nat.le_trans (le_mul_divCeil h) (Nat.mul_le_mul_left _ g))

/-- **Asking more than any node has is not placed.** -/
theorem beyondRoom_fails {s : Sched} {now : Nat} (ok : ViewOk s.view now) (room : Roomy s now)
    {sh : Shape} (shok : ShapeOk s.view sh) (h : s.beyondRoom sh = true) : Fails s.view sh now := by
  intro P valid
  unfold Sched.beyondRoom at h
  simp only [Bool.or_eq_true, decide_eq_true_eq] at h
  -- Some node is used, by at least the tasks that the least demand assumes.
  have used : ∃ p, p ∈ P := by
    cases single : sh.isSingle with
    | true =>
      obtain ⟨i, d, rfl, _, _⟩ := valid.single single
      exact ⟨(i, d), by simp⟩
    | false =>
      obtain ⟨_, _, least, _, _⟩ := valid.multi single
      exact List.exists_mem_of_length_pos (Nat.lt_of_lt_of_le shok.min_pos least)
  obtain ⟨p, hp⟩ := used
  have tasks := valid.floor_le shok hp
  obtain ⟨m, hm, usable, fits, free, cored⟩ := valid.each p hp
  have mem := List.mem_of_getElem? hm
  have bounds := room m mem usable
  have window := free.trans (Sky.windowMin_le (ok.sky m mem) (Nat.le_refl now)
    (Or.inl (lt_plus ok.early shok.limit_pos)))
  obtain ⟨fc, fm, _, _⟩ := Node.fits_iff.mp fits
  have cores_free := window CORES
  have memory_free := window MEM
  have threads : m.node.threads ≤ s.threadsMost := by
    unfold Sched.view at mem
    obtain ⟨n, hn, e⟩ := List.mem_map.mp mem
    rw [← e]
    exact (le_foldl_max (fun n : NodeState => n.node.threads) s.nodes 1).2 n hn
  have positive := (ok.node m mem).threads_pos
  have cpus : satMul sh.floor sh.cpusPerTask ≤ satMul p.2.tasks sh.cpusPerTask :=
    satMul_mono tasks (Nat.le_refl _)
  -- The node takes at least as many cores as the least demand.
  have needed : (if sh.oneThread then satMul sh.floor sh.cpusPerTask
        else divCeil (satMul sh.floor sh.cpusPerTask) s.threadsMost)
      ≤ m.node.coresFor sh p.2.tasks := by
    unfold Node.coresFor
    refine Nat.le_trans ?_ (Nat.le_max_left _ _)
    split
    · exact cpus
    · exact Nat.le_trans (divCeil_anti positive threads) (divCeil_mono _ cpus)
  have least_cores : (sh.least s.threadsMost).1 ≤ amt p.2.amount CORES :=
    Nat.max_le.mpr ⟨Nat.le_trans needed fc, cored⟩
  have least_memory : (sh.least s.threadsMost).2 ≤ amt p.2.amount MEM := by
    refine Nat.le_trans ?_ (Nat.le_trans fm (Nat.min_le_left _ _))
    show (match sh.mem with
        | .perNode x => x
        | .perCpu x => satMul x (satMul sh.floor sh.cpusPerTask)
        | _ => 0)
      ≤ m.node.memFor sh p.2.tasks (m.node.coresFor sh p.2.tasks)
    unfold Node.memFor
    cases sh.mem with
    | none => exact Nat.le_refl _
    | perNode x => exact Nat.le_refl _
    | perGpu x => exact Nat.zero_le _
    | whole => exact Nat.zero_le _
    | perCpu x =>
      dsimp only
      refine satMul_mono (Nat.le_refl _) (Nat.le_trans cpus ?_)
      -- Every CPU asked for comes with the cores.
      have enough : satMul p.2.tasks sh.cpusPerTask
          ≤ m.node.coresFor sh p.2.tasks * m.node.threads := by
        unfold Node.coresFor
        refine Nat.le_trans ?_ (Nat.mul_le_mul_right _ (Nat.le_max_left _ _))
        split
        · exact Nat.le_mul_of_pos_right _ positive
        · exact le_mul_divCeil positive
      have capped : satMul p.2.tasks sh.cpusPerTask ≤ U32 := by unfold satMul; omega
      show satMul p.2.tasks sh.cpusPerTask ≤ satMul _ m.node.threads
      unfold satMul at enough capped ⊢
      omega
  have c := cores_free
  have d := memory_free
  have e := bounds.1
  have f := bounds.2
  omega

/-! ## What a pass remembers -/

/-- What is remembered as failed does not fit, and no plan starts before a job ends. -/
structure Memo (s : Sched) (now : Nat) : Prop where
  failed : ∀ id, id ∈ s.pass.failedIn ∨ id ∈ s.pass.failed →
    id < s.shapes.length ∧ Fails s.view (s.shapes.getD id default) now
  after : PlansAfter s
  room : Roomy s now

theorem shape_of_lt {s : Sched} {now : Nat} (h : Inv s now) {id : Nat} (lt : id < s.shapes.length) :
    s.shapes.getD id default ∈ s.shapes ∧ ShapeOk s.view (s.shapes.getD id default) ∧
      CandidatesFit s.view (s.shapes.getD id default) := by
  have mem : s.shapes.getD id default ∈ s.shapes := by
    rw [List.getD_eq_getElem?_getD, List.getElem?_eq_getElem lt]
    exact List.getElem_mem lt
  exact ⟨mem, h.sound.shapes _ mem⟩

theorem Memo.later {s : Sched} {now now' : Nat} (h : Inv s now) (plans : ∃ P, Planned s P now)
    (m : Memo s now) (g : now ≤ now') (early : now' < FAR) (quiet : Quiet s now') :
    Memo s now' := by
  refine ⟨fun id hid => ?_, m.after, fun n hn usable => ?_⟩
  · obtain ⟨lt, f⟩ := m.failed id hid
    obtain ⟨_, ok, _⟩ := shape_of_lt h lt
    exact ⟨lt, f.later h plans m.after g early quiet ok.limit_pos⟩
  · -- Nothing has become free since.
    have less := free_until plans m.after early quiet n hn now (Nat.le_refl _) g
    have old := m.room n hn usable
    exact ⟨Nat.le_trans (less CORES) old.1, Nat.le_trans (less MEM) old.2⟩

/-- A change of the memory that keeps only true things. -/
theorem Memo.noted {s : Sched} {now : Nat} (m : Memo s now) {failedIn failed : List Nat}
    (h : ∀ id, id ∈ failedIn ∨ id ∈ failed →
      (id ∈ s.pass.failedIn ∨ id ∈ s.pass.failed) ∨
        id < s.shapes.length ∧ Fails s.view (s.shapes.getD id default) now)
    (blocked : List Nat) (remembered : Nat) :
    Memo { s with remembered := remembered,
                  pass := { s.pass with failedIn := failedIn, failed := failed,
                                        blockedParts := blocked } } now := by
  refine ⟨fun id hid => ?_, m.after, m.room⟩
  rcases h id hid with c | c
  · exact m.failed id c
  · exact c

theorem Memo.wait {s : Sched} {now : Nat} (m : Memo s now) (sh : Shape) :
    Memo (s.wait sh).1 now := by
  obtain ⟨blocked, eq⟩ := s.waitingReason_eq sh
  show Memo (s.waitingReason sh).1 now
  rw [eq]
  exact m.noted (fun _ h => Or.inl h) blocked s.remembered

theorem knownToFail_spec {hard : Shape → Shape → Bool} (sound : HardSound hard) {s : Sched}
    {now : Nat} (w : Walking s now) (m : Memo s now) {id : Nat} (lt : id < s.shapes.length) :
    Memo (s.knownToFail hard id).1 now ∧
      ((s.knownToFail hard id).2 = true → Fails s.view (s.shapes.getD id default) now) := by
  have ok := w.viewOk
  unfold Sched.knownToFail
  split
  · rename_i c
    exact ⟨m, fun _ => (m.failed id (Or.inl (by simpa using c))).2⟩
  dsimp only
  split
  · exact ⟨m, fun c => by cases c⟩
  -- A shape at least as hard as one that failed.
  have harder : (s.pass.failed.any fun f => hard (s.shapes.getD id default) (s.shapes.getD f default))
      = true → Fails s.view (s.shapes.getD id default) now := by
    intro known
    obtain ⟨f, hf, h⟩ := List.any_eq_true.mp known
    obtain ⟨lt', fails⟩ := m.failed f (Or.inr hf)
    obtain ⟨_, okx, _⟩ := shape_of_lt w.inv lt
    obtain ⟨_, oky, fit⟩ := shape_of_lt w.inv lt'
    exact fails.harder sound ok okx oky fit h
  refine ⟨?_, harder⟩
  dsimp only
  split
  · rename_i known
    refine m.noted (failedIn := id :: s.pass.failedIn) (failed := s.pass.failed)
      (fun x hx => ?_) s.pass.blockedParts s.remembered
    rcases hx with c | c
    · rcases List.mem_cons.mp c with rfl | c
      · exact Or.inr ⟨lt, harder known⟩
      · exact Or.inl (Or.inl c)
    · exact Or.inl (Or.inr c)
  · exact m

theorem Memo.settle {s : Sched} {now : Nat} (w : Walking s now) (m : Memo s now) {e : Entry}
    (he : e ∈ s.queue) (live : e.dead = false) {sh : Shape}
    (eq : s.shapes.getD e.shape default = sh) (mayPlan hopeless : Bool)
    (known : hopeless = true → Fails s.view sh now) :
    Memo (s.settle e sh now mayPlan hopeless).1 now := by
  have lt : e.shape < s.shapes.length := (w.inv.sound.entries e he).1
  have shape := shape_of_lt w.inv lt
  rw [eq] at shape
  obtain ⟨member, ok, _⟩ := shape
  have view := w.viewOk
  have counted : Memo { s with remembered := s.remembered + 1 } now := ⟨m.failed, m.after, m.room⟩
  unfold Sched.settle
  split
  · exact counted.wait _
  split
  · -- Started: resources were taken, and a job more is held.
    rename_i places found
    have valid := place_valid view ok (Nat.le_refl _) w.inv.time (Sched.found_some found)
    have after := w.start e he live ok.limit_pos valid
    obtain ⟨P, planned⟩ := w.plans
    have good : ∀ n ∈ s.nodes, Startable now n := by
      intro n hn
      obtain ⟨i, hi⟩ := List.mem_iff_getElem?.mp hn
      have base := w.inv.base i n hi
      exact ⟨(planned.ledger i n hi).wf, base.wf, base.past⟩
    have shrunk := (shrunk_places places now
      (fun d n => n.start now (plus now sh.limit) d.amount) (Startable now)
      (fun d n h => ⟨(h.start w.inv.time d.amount).1, rfl, rfl, (h.start w.inv.time d.amount).2⟩)
      s.nodes good).1
    have wf' := after.viewOk.sky
    have new : e.job ∉ s.heldIds := w.inv.sound.unheld e he live
    have held : ∀ x ∈ s.held, x ∈ (s.start e sh places now).1.held := by
      intro x hx
      refine List.mem_append_left _ (List.mem_filter.mpr ⟨hx, ?_⟩)
      simp only [bne_iff_ne, ne_eq]
      exact fun c => new (List.mem_map.mpr ⟨x, hx, c⟩)
    refine ⟨fun id hid => ?_, fun p hp => ?_, m.room.shrunk shrunk rfl⟩
    · obtain ⟨lt', f⟩ := m.failed id hid
      obtain ⟨_, okf, _⟩ := shape_of_lt w.inv lt'
      exact ⟨lt', f.shrunk view.sky wf' shrunk okf.limit_pos w.inv.time⟩
    · obtain ⟨x, hx, holds, ends⟩ := m.after p hp
      exact ⟨x, held x hx, holds, ends⟩
  · rename_i nothing
    have fails : Fails s.view sh now := by
      cases hopeless with
      | true => exact known rfl
      | false =>
        unfold Sched.found at nothing
        split at nothing
        · rename_i c
          simp only [Bool.false_or, Bool.and_eq_true] at c
          exact beyondRoom_fails view m.room ok c.2
        · exact (fails_iff_place view ok).mpr nothing
    have remembered : Memo (if hopeless then s else s.remember e.shape sh) now ∧
        Walking (if hopeless then s else s.remember e.shape sh) now ∧
        (if hopeless then s else s.remember e.shape sh).view = s.view ∧
        (if hopeless then s else s.remember e.shape sh).shapes = s.shapes := by
      split
      · exact ⟨m, w, rfl, rfl⟩
      obtain ⟨failed, req⟩ := s.remember_eq e.shape sh
      have new : ∀ id, id ∈ (s.remember e.shape sh).pass.failed →
          id ∈ s.pass.failed ∨ id = e.shape := by
        intro id h
        unfold Sched.remember at h
        dsimp only at h
        split at h
        · rcases List.mem_append.mp h with c | c
          · exact Or.inl c
          · exact Or.inr (List.mem_singleton.mp c)
        · exact Or.inl h
      rw [req] at new ⊢
      refine ⟨?_, w.irrelevant (remembered := s.remembered) rfl id rfl, rfl, rfl⟩
      refine m.noted (fun x hx => ?_) s.pass.blockedParts s.remembered
      have this_one : x = e.shape → x < s.shapes.length ∧
          Fails s.view (s.shapes.getD x default) now := fun c => by
        rw [c, eq]
        exact ⟨lt, fails⟩
      rcases hx with c | c
      · rcases List.mem_cons.mp c with c | c
        · exact Or.inr (this_one c)
        · exact Or.inl (Or.inl c)
      · rcases new x c with d | d
        · exact Or.inl (Or.inr d)
        · exact Or.inr (this_one d)
    generalize (if hopeless then s else s.remember e.shape sh) = t at remembered ⊢
    obtain ⟨mt, wt, tview, tshapes⟩ := remembered
    refine Memo.wait ?_ _
    cases mayPlan with
    | false => simpa using mt
    | true =>
    simp only [ite_true]
    unfold Sched.planFor
    cases found : earliest t.view sh now with
    | none => exact mt
    | some p =>
    obtain ⟨a, places⟩ := p
    rw [tview] at found
    obtain ⟨g, g', valid⟩ := earliest_valid view ok found
    have reserved := wt.reserve e.job (tshapes ▸ member) (tview ▸ valid) g'
    obtain ⟨P, planned⟩ := wt.plans
    have good : ∀ n ∈ t.nodes, n.sky.WF := by
      intro n hn
      obtain ⟨i, hi⟩ := List.mem_iff_getElem?.mp hn
      exact (planned.ledger i n hi).wf
    have shrunk := (shrunk_places places now
      (fun d n => n.reserve a (plus a sh.limit) d.amount) (fun n => n.sky.WF)
      (fun d n h => ⟨Sky.wf_take h g' _, rfl, rfl, fun u _ => Sky.value_take_le h g' _ _ u⟩)
      t.nodes good).1
    refine ⟨fun id hid => ?_, fun p hp => ?_, mt.room.shrunk shrunk rfl⟩
    · obtain ⟨lt', f⟩ := mt.failed id hid
      obtain ⟨_, okf, _⟩ := shape_of_lt wt.inv lt'
      exact ⟨lt', f.shrunk wt.viewOk.sky reserved.viewOk.sky shrunk okf.limit_pos wt.inv.time⟩
    · rcases List.mem_append.mp hp with c | c
      · exact mt.after p c
      rw [List.mem_singleton.mp c]
      -- Were every job's end after the planned start, the job could start now.
      show ∃ x ∈ t.held, x.nodes ≠ [] ∧ x.ends ≤ a
      apply Classical.byContradiction
      intro no
      have quiet : Quiet t a := fun x hx holds =>
        Nat.lt_of_not_le fun c => no ⟨x, hx, holds, c⟩
      have flat := free_until wt.plans mt.after g' quiet
      rw [tview] at flat
      exact fails places (valid.earlier view.sky ok.limit_pos g g' flat)

theorem Memo.consider {hard : Shape → Shape → Bool} (sound : HardSound hard) {s : Sched}
    {now : Nat} (w : Walking s now) (m : Memo s now) {e : Entry} (he : e ∈ s.queue)
    (live : e.dead = false) : Memo (s.consider hard e now).1 now := by
  have lt : e.shape < s.shapes.length := (w.inv.sound.entries e he).1
  unfold Sched.consider
  dsimp only
  split
  · exact m
  split
  · exact m
  have asked : ∃ k, k = (if s.plain then (s, false) else s.knownToFail hard e.shape) := ⟨_, rfl⟩
  obtain ⟨k, ek⟩ := asked
  rw [← ek]
  have facts : Memo k.1 now ∧ Walking k.1 now ∧ k.1.view = s.view ∧ k.1.shapes = s.shapes ∧
      k.1.queue = s.queue ∧ (k.2 = true → Fails s.view (s.shapes.getD e.shape default) now) := by
    rw [ek]
    split
    · exact ⟨m, w, rfl, rfl, rfl, fun c => by cases c⟩
    obtain ⟨memo, spec⟩ := knownToFail_spec sound w m lt
    obtain ⟨failedIn, eq⟩ := s.knownToFail_eq hard e.shape
    refine ⟨memo, ?_, ?_, ?_, ?_, spec⟩
    · rw [eq]
      exact w.irrelevant (remembered := s.remembered) rfl id rfl
    all_goals rw [eq] <;> rfl
  obtain ⟨mk, wk, view, shapes, queue, spec⟩ := facts
  refine Memo.settle wk mk (queue ▸ he) live (by rw [shapes]) _ _ fun c => ?_
  rw [view]
  exact spec c

theorem Memo.visit {hard : Shape → Shape → Bool} (sound : HardSound hard) {s : Sched} {now : Nat}
    (w : Walking s now) (m : Memo s now) (r : Report) : Memo (s.visit hard now r).1 now := by
  unfold Sched.visit
  dsimp only
  have w1 : Walking { s with pass := { s.pass with next := s.pass.next + 1 } } now :=
    w.irrelevant (remembered := s.remembered) rfl id rfl
  have m1 : Memo { s with pass := { s.pass with next := s.pass.next + 1 } } now :=
    ⟨m.failed, m.after, m.room⟩
  split
  · exact m1
  rename_i e found
  split
  · exact m1
  rename_i live
  have considered := Memo.consider sound w1 m1 (e := e) (List.mem_of_getElem? found)
    (by simpa using live)
  split
  · exact considered
  split
  · exact considered
  · exact ⟨considered.failed, considered.after, considered.room⟩

theorem Memo.walk {hard : Shape → Shape → Bool} (sound : HardSound hard) (now maxStarts : Nat) :
    ∀ fuel s r, Walking s now → Memo s now →
      Memo (Sched.walk hard now maxStarts fuel s r).1 now := by
  intro fuel
  induction fuel with
  | zero => intro s r _ m; exact m
  | succ n ih =>
    intro s r w m
    by_cases c : s.pass.valid = true ∧ s.pass.next < s.queue.length ∧ r.starts.length < maxStarts
    · rw [walk_step c]
      exact ih _ _ (w.visit hard r) (Memo.visit sound w m r)
    · rw [walk_stops c]
      exact m

/-- A pass that begins anew remembers nothing. -/
theorem Memo.fresh {s : Sched} {now : Nat} (h : s.pass = Pass.fresh) (room : Roomy s now) :
    Memo s now := by
  refine ⟨fun id hid => ?_, fun p hp => ?_, room⟩
  · rw [h] at hid
    rcases hid with c | c <;> cases c
  · rw [h] at hp
    cases hp

theorem Memo.run {hard : Shape → Shape → Bool} (sound : HardSound hard) {s : Sched} {now : Nat}
    (h : Inv s now) (m : s.pass.valid = true → Quiet s now → Memo s now) (maxStarts : Nat) :
    Memo (s.run hard now maxStarts).1 now := by
  unfold Sched.run
  dsimp only
  split
  · obtain ⟨inv, fresh, over, _⟩ := h.beginPass
    exact Memo.walk sound _ _ _ _ _ ⟨inv, inv.plans (by rw [fresh]; rfl), over⟩
      (Memo.fresh fresh (Roomy.beginPass h))
  · rename_i c
    simp only [Bool.or_eq_true, Bool.not_eq_eq_eq_not, Bool.not_true, List.any_eq_true,
      decide_eq_true_eq, not_or, not_exists, not_and, Bool.not_eq_false] at c
    have over : NotOverdue s now := fun x hx => Nat.lt_of_not_le (c.2 x hx)
    exact Memo.walk sound _ _ _ _ _ ⟨h, h.plans c.1, over⟩ (m c.1 over.quiet)

/-! ## Between passes -/

/-- What an operation between passes leaves of what the memory depends on. -/
structure Untouched (s t : Sched) : Prop where
  view : t.view = s.view
  held : t.held = s.held
  failedIn : t.pass.failedIn = s.pass.failedIn
  failed : t.pass.failed = s.pass.failed
  starts : t.pass.starts = s.pass.starts
  shapes : ∃ extra, t.shapes = s.shapes ++ extra
  valid : t.pass.valid = true → s.pass.valid = true
  room : t.room = s.room

theorem Untouched.memo {s t : Sched} {now : Nat} (h : Untouched s t) (m : Memo s now) :
    Memo t now := by
  refine ⟨fun id hid => ?_, fun p hp => ?_, fun n hn u => by
    rw [h.room]
    exact m.room n (h.view ▸ hn) u⟩
  · rw [h.failedIn, h.failed] at hid
    obtain ⟨lt, f⟩ := m.failed id hid
    obtain ⟨extra, e⟩ := h.shapes
    have get : t.shapes.getD id default = s.shapes.getD id default := by rw [e, extend_getD lt]
    refine ⟨by rw [e, List.length_append]; omega, ?_⟩
    rw [h.view, get]
    exact f
  · rw [h.starts] at hp
    obtain ⟨x, hx, c⟩ := m.after p hp
    exact ⟨x, h.held ▸ hx, c⟩

theorem Untouched.enqueueIn (job priority : Nat) (res : Request) (limit : Nat) (oneClient : Bool)
    (throttle : Option (Nat × Nat)) (gres nodeName : String → Option Nat) (p : Sched × List Rank)
    (part : Nat) :
    Untouched p.1 (Sched.enqueueIn job priority res limit oneClient throttle gres nodeName p part).1 := by
  have same : ∀ t : Sched, Untouched t t := fun t =>
    ⟨rfl, rfl, rfl, rfl, rfl, ⟨[], (List.append_nil _).symm⟩, id, rfl⟩
  unfold Sched.enqueueIn
  split
  · exact same _
  rename_i sh _
  obtain ⟨shapes, interned, _, _, _, _, _⟩ := p.1.intern_spec sh
  have prefix_ : ∃ extra, (p.1.intern sh).1.shapes = p.1.shapes ++ extra := by
    unfold Sched.intern
    split
    · exact ⟨[], (List.append_nil _).symm⟩
    · exact ⟨[sh], rfl⟩
  rw [interned] at prefix_
  dsimp only
  rw [interned]
  split
  · exact ⟨rfl, rfl, rfl, rfl, rfl, prefix_, fun c => (by cases c), rfl⟩
  · exact ⟨rfl, rfl, rfl, rfl, rfl, prefix_, id, rfl⟩

theorem Untouched.trans {a b c : Sched} (h : Untouched a b) (g : Untouched b c) : Untouched a c := by
  obtain ⟨x, hx⟩ := h.shapes
  obtain ⟨y, hy⟩ := g.shapes
  exact ⟨g.view.trans h.view, g.held.trans h.held, g.failedIn.trans h.failedIn,
    g.failed.trans h.failed, g.starts.trans h.starts, ⟨x ++ y, by rw [hy, hx, List.append_assoc]⟩,
    fun v => h.valid (g.valid v), g.room.trans h.room⟩

theorem Untouched.enqueue (s : Sched) (job priority : Nat) (parts : List Nat) (res : Request)
    (limit : Nat) (oneClient : Bool) (throttle : Option (Nat × Nat))
    (gres nodeName : String → Option Nat) :
    Untouched s (s.enqueue job priority parts res limit oneClient throttle gres nodeName) := by
  have start : Untouched s (s.limitArray throttle) := by
    have : ∃ t, s.limitArray throttle = { s with throttles := t } := by
      unfold Sched.limitArray
      split
      · split <;> exact ⟨_, rfl⟩
      · exact ⟨s.throttles, rfl⟩
    obtain ⟨t, e⟩ := this
    rw [e]
    exact ⟨rfl, rfl, rfl, rfl, rfl, ⟨[], (List.append_nil _).symm⟩, id, rfl⟩
  have fold : ∀ (l : List Nat) (p : Sched × List Rank),
      Untouched p.1 (l.foldl (Sched.enqueueIn job priority res limit oneClient throttle gres
        nodeName) p).1 := by
    intro l
    induction l with
    | nil => intro p; exact ⟨rfl, rfl, rfl, rfl, rfl, ⟨[], (List.append_nil _).symm⟩, id, rfl⟩
    | cons x l ih =>
      intro p
      exact (Untouched.enqueueIn job priority res limit oneClient throttle gres nodeName p x).trans
        (ih _)
  have all := start.trans (fold parts (s.limitArray throttle, []))
  exact ⟨all.view, all.held, all.failedIn, all.failed, all.starts, all.shapes, all.valid, all.room⟩

/-- What the memory says is true, as long as the pass may still be continued. -/
def Recalls (s : Sched) (now : Nat) : Prop := s.pass.valid = true → Quiet s now → Memo s now

theorem Recalls.enqueue {s : Sched} {now : Nat} (r : Recalls s now) (job priority : Nat)
    (parts : List Nat) (res : Request) (limit : Nat) (oneClient : Bool)
    (throttle : Option (Nat × Nat)) (gres nodeName : String → Option Nat) :
    Recalls (s.enqueue job priority parts res limit oneClient throttle gres nodeName) now := by
  intro valid quiet
  have u := Untouched.enqueue s job priority parts res limit oneClient throttle gres nodeName
  exact u.memo (r (u.valid valid) fun x hx => quiet x (u.held.symm ▸ hx))

theorem Recalls.dequeue {s : Sched} {now : Nat} (r : Recalls s now) (job : Nat) :
    Recalls (s.dequeue job).1 now := by
  intro valid quiet
  have u : Untouched s (s.dequeue job).1 := by
    have same : ∀ t : Sched, Untouched t t := fun t =>
      ⟨rfl, rfl, rfl, rfl, rfl, ⟨[], (List.append_nil _).symm⟩, id, rfl⟩
    unfold Sched.dequeue
    split
    · exact same _
    rename_i ranks _
    obtain ⟨v, hv, e⟩ := Sched.dequeue_folds job ranks
      { s with ranks := s.ranks.filter (·.1 != job) }
    dsimp only
    rw [e]
    exact ⟨rfl, rfl, rfl, rfl, rfl, ⟨[], (List.append_nil _).symm⟩, hv, rfl⟩
  exact u.memo (r (u.valid valid) fun x hx => quiet x (u.held.symm ▸ hx))

theorem Recalls.free {s : Sched} {now : Nat} (r : Recalls s now) (ids : s.heldIds.Nodup)
    (job node : Nat) : Recalls (s.freeNode job node now) now := by
  intro valid quiet
  unfold Sched.freeNode at valid quiet ⊢
  cases found : s.held.find? (·.job == job) with
  | none =>
    rw [found] at valid quiet
    exact r valid quiet
  | some hd =>
    rw [found] at valid quiet
    dsimp only at valid quiet ⊢
    cases here : hd.nodes.find? (·.1 == node) with
    | some p =>
      rw [here] at valid
      dsimp only at valid
      split at valid <;> cases valid
    | none =>
      rw [here] at valid quiet
      dsimp only at valid quiet ⊢
      have rest : hd.nodes.eraseP (·.1 == node) = hd.nodes :=
        List.eraseP_of_forall_not (List.find?_eq_none.mp here)
      rw [rest] at valid quiet ⊢
      obtain ⟨A, B, eheld, ejob, noA, noB⟩ := held_split ids found
      split at valid
      · rename_i empty
        rw [ite_eq_left empty] at quiet ⊢
        have nil : hd.nodes = [] := by simpa using empty
        have held : s.held.filter (·.job != job) = A ++ B := by
          rw [eheld]
          exact filter_without ejob noA noB
        have quiet' : Quiet s now := by
          intro x hx holds
          refine quiet x ?_ holds
          show x ∈ s.held.filter (·.job != job)
          rw [held]
          rw [eheld] at hx
          rcases List.mem_append.mp hx with c | c
          · exact List.mem_append_left _ c
          rcases List.mem_cons.mp c with c | c
          · exact absurd (c ▸ nil) holds
          · exact List.mem_append_right _ c
        have m := r valid quiet'
        refine ⟨m.failed, fun p hp => ?_, m.room⟩
        obtain ⟨x, hx, holds, ends⟩ := m.after p hp
        refine ⟨x, ?_, holds, ends⟩
        show x ∈ s.held.filter (·.job != job)
        rw [held]
        rw [eheld] at hx
        rcases List.mem_append.mp hx with c | c
        · exact List.mem_append_left _ c
        rcases List.mem_cons.mp c with c | c
        · exact absurd (c ▸ nil) holds
        · exact List.mem_append_right _ c
      · rename_i nonempty
        rw [ite_eq_right nonempty] at quiet ⊢
        have held : (s.held.map fun x => if x.job == job then { x with nodes := hd.nodes } else x)
            = s.held := by
          rw [eheld]
          exact map_replace ejob noA noB rfl
        have quiet' : Quiet s now := fun x hx holds => quiet x (held.symm ▸ hx) holds
        have m := r valid quiet'
        exact ⟨m.failed, fun p hp => let ⟨x, hx, c⟩ := m.after p hp
          ⟨x, held.symm ▸ hx, c⟩, m.room⟩

theorem Recalls.setEnd {s : Sched} {now : Nat} (r : Recalls s now) (job ends : Nat) :
    Recalls (s.setEnd job now ends) now := by
  intro valid quiet
  unfold Sched.setEnd at valid quiet ⊢
  cases found : s.held.find? (·.job == job) with
  | none =>
    rw [found] at valid quiet
    exact r valid quiet
  | some hd =>
    rw [found] at valid quiet
    dsimp only at valid quiet ⊢
    split at valid
    · rename_i same
      rw [ite_eq_left same] at quiet ⊢
      exact r valid quiet
    · cases valid

theorem Recalls.setUsable {s : Sched} {now : Nat} (r : Recalls s now) (node : Nat) (usable : Bool) :
    Recalls (s.setUsable node usable) now := by
  intro valid quiet
  unfold Sched.setUsable at valid quiet ⊢
  cases found : s.nodes[node]? with
  | none =>
    rw [found] at valid quiet
    exact r valid quiet
  | some n =>
    rw [found] at valid quiet
    dsimp only at valid quiet ⊢
    split at valid
    · rename_i same
      rw [ite_eq_left same] at quiet ⊢
      exact r valid quiet
    · cases valid

theorem Recalls.setThrottle {s : Sched} {now : Nat} (r : Recalls s now) (array limit : Nat) :
    Recalls (s.setThrottle array limit) now := by
  intro valid quiet
  unfold Sched.setThrottle at valid quiet ⊢
  split at valid
  · cases valid
  · rename_i c
    rw [ite_eq_right c] at quiet ⊢
    exact r valid quiet

/-- In every state a controller can reach, what the memory says is true, as long as the pass
may still be continued. -/
theorem Reachable.memo {hard : Shape → Shape → Bool} (sound : HardSound hard) {s : Sched}
    {now : Nat} (h : Reachable hard s now) : Recalls s now := by
  induction h with
  | new => intro c; cases c
  | @step s now s' now' before st ih =>
    have inv := before.inv
    cases st with
    | wait later early =>
      intro valid quiet
      have quiet' : Quiet _ _ := fun x hx holds => Nat.lt_of_le_of_lt later (quiet x hx holds)
      exact (ih valid quiet').later inv (inv.plans valid) later early quiet
    | enqueue => exact ih.enqueue _ _ _ _ _ _ _ _ _
    | dequeue => exact ih.dequeue _
    | free => exact ih.free inv.sound.ids _ _
    | setEnd => exact ih.setEnd _ _
    | setUsable => exact ih.setUsable _ _
    | setThrottle => exact ih.setThrottle _ _
    | @hold job alloc ends throttle le stale new unqueued fits cored =>
      intro valid
      have go : ∀ (l : List NodeAlloc) (now ends : Nat) (p : Sched × List (Nat × Vec)),
          (l.foldl (holdStep now ends) p).1.pass = p.1.pass := by
        intro l now ends
        induction l with
        | nil => intro p; rfl
        | cons a l ih =>
          intro p
          rw [List.foldl_cons, ih]
          unfold holdStep
          split <;> rfl
      have : (s.hold job alloc now ends throttle).pass.valid = false := by
        unfold Sched.hold Sched.track
        dsimp only
        rw [go]
        exact stale
      rw [this] at valid
      cases valid
    | @run maxStarts =>
      intro _ _
      exact Memo.run sound inv ih _

/-! ## Remembering nothing -/

/-- The state with its memory of failures dropped and remembering switched off. -/
def Sched.forget (s : Sched) : Sched :=
  { s with plain := true, remembered := 0,
           pass := { s.pass with failedIn := [], failed := [] } }

theorem wait_forget (s : Sched) (sh : Shape) :
    s.forget.wait sh = ((s.wait sh).1.forget, (s.wait sh).2) := by
  have view : s.forget.view = s.view := rfl
  have blocked : s.forget.pass.blockedParts = s.pass.blockedParts := rfl
  unfold Sched.wait Sched.waitingReason
  rw [view, blocked]
  dsimp only
  split
  · rfl
  split <;> rfl

theorem planFor_forget (s : Sched) (job : Nat) (sh : Shape) (now : Nat) :
    s.forget.planFor job sh now = (s.planFor job sh now).forget := by
  have view : s.forget.view = s.view := rfl
  unfold Sched.planFor
  rw [view]
  cases earliest s.view sh now <;> rfl

theorem settle_forget (s : Sched) (e : Entry) (sh : Shape) (now : Nat) (mayPlan hopeless : Bool)
    (room : s.plain = false → s.beyondRoom sh = true →
      place s.view sh now (plus now sh.limit) = none) :
    (s.forget.settle e sh now mayPlan hopeless).2 = (s.settle e sh now mayPlan hopeless).2 ∧
      (s.forget.settle e sh now mayPlan hopeless).1.forget
        = (s.settle e sh now mayPlan hopeless).1.forget := by
  have found : s.forget.found sh now hopeless = s.found sh now hopeless := by
    unfold Sched.found
    rw [show s.forget.plain = true from rfl, show s.forget.view = s.view from rfl,
      show s.forget.beyondRoom sh = s.beyondRoom sh from rfl]
    cases hopeless with
    | true => rfl
    | false =>
      simp only [Bool.false_or, Bool.not_true, Bool.false_and, Bool.false_eq_true, ite_false]
      split
      · rename_i c
        simp only [Bool.and_eq_true, Bool.not_eq_true'] at c
        exact room c.1 c.2
      · rfl
  have counted : ({ s.forget with remembered := s.forget.remembered + 1 } : Sched).forget
      = ({ s with remembered := s.remembered + 1 } : Sched).forget := rfl
  have waited : ∀ t u : Sched, t.forget = u.forget → ∀ x,
      (t.wait x).2 = (u.wait x).2 ∧ (t.wait x).1.forget = (u.wait x).1.forget := by
    intro t u h x
    have a := wait_forget t x
    have b := wait_forget u x
    rw [h] at a
    have := a.symm.trans b
    simp only [Prod.mk.injEq] at this
    exact ⟨this.2, this.1⟩
  unfold Sched.settle
  rw [found]
  split
  · exact waited _ _ counted _
  cases s.found sh now hopeless with
  | some places => exact ⟨rfl, rfl⟩
  | none =>
    dsimp only
    refine waited _ _ ?_ _
    have noted : (if hopeless = true then s.forget else s.forget.remember e.shape sh).forget
        = (if hopeless = true then s else s.remember e.shape sh).forget := by
      split <;> rfl
    split
    · rw [← planFor_forget, ← planFor_forget, noted]
    · exact noted

theorem consider_forget (hard : Shape → Shape → Bool) (s : Sched) (e : Entry) (now : Nat)
    (plain : s.plain = true) :
    (s.forget.consider hard e now).2 = (s.consider hard e now).2 ∧
      (s.forget.consider hard e now).1.forget = (s.consider hard e now).1.forget := by
  unfold Sched.consider
  dsimp only
  rw [show s.forget.shapes = s.shapes from rfl, show s.forget.throttled e = s.throttled e from rfl,
    show s.forget.plain = true from rfl, show s.forget.pass.plans = s.pass.plans from rfl,
    show s.forget.reserveDepth = s.reserveDepth from rfl, plain]
  split
  · exact ⟨rfl, rfl⟩
  split
  · exact ⟨rfl, rfl⟩
  try simp only [ite_true]
  exact settle_forget _ _ _ _ _ _ fun c => by rw [plain] at c; cases c

/-- A pass that takes shortcuts decides like one that does not, one entry at a time. -/
theorem consider_alike {hard : Shape → Shape → Bool} (sound : HardSound hard) {s : Sched}
    {now : Nat} (w : Walking s now) (m : Memo s now) {e : Entry} (he : e ∈ s.queue) :
    (s.forget.consider hard e now).2 = (s.consider hard e now).2 ∧
      (s.forget.consider hard e now).1.forget = (s.consider hard e now).1.forget := by
  have lt : e.shape < s.shapes.length := (w.inv.sound.entries e he).1
  obtain ⟨member, ok, _⟩ := shape_of_lt w.inv lt
  have view := w.viewOk
  unfold Sched.consider
  dsimp only
  rw [show s.forget.shapes = s.shapes from rfl, show s.forget.throttled e = s.throttled e from rfl,
    show s.forget.plain = true from rfl, show s.forget.pass.plans = s.pass.plans from rfl,
    show s.forget.reserveDepth = s.reserveDepth from rfl]
  split
  · exact ⟨rfl, rfl⟩
  split
  · exact ⟨rfl, rfl⟩
  try simp only [ite_true]
  have asked : ∃ k, k = (if s.plain then (s, false) else s.knownToFail hard e.shape) := ⟨_, rfl⟩
  obtain ⟨k, ek⟩ := asked
  rw [← ek]
  have facts : k.1.forget = s.forget ∧ (k.2 = true →
      Fails s.view (s.shapes.getD e.shape default) now) := by
    rw [ek]
    split
    · exact ⟨rfl, fun c => by cases c⟩
    obtain ⟨_, spec⟩ := knownToFail_spec sound w m lt
    obtain ⟨failedIn, eq⟩ := s.knownToFail_eq hard e.shape
    refine ⟨?_, spec⟩
    rw [eq]
    rfl
  obtain ⟨forgets, known⟩ := facts
  have through : ∀ hopeless,
      (s.forget.settle e (s.shapes.getD e.shape default) now
          (decide (s.pass.plans < s.reserveDepth)) hopeless).2
        = (k.1.settle e (s.shapes.getD e.shape default) now
            (decide (s.pass.plans < s.reserveDepth)) hopeless).2 ∧
      (s.forget.settle e (s.shapes.getD e.shape default) now
          (decide (s.pass.plans < s.reserveDepth)) hopeless).1.forget
        = (k.1.settle e (s.shapes.getD e.shape default) now
            (decide (s.pass.plans < s.reserveDepth)) hopeless).1.forget := by
    intro hopeless
    rw [← forgets]
    refine settle_forget _ _ _ _ _ _ fun _ b => ?_
    have beyond : s.beyondRoom (s.shapes.getD e.shape default) = true := by
      have : k.1.forget.beyondRoom (s.shapes.getD e.shape default)
          = s.forget.beyondRoom (s.shapes.getD e.shape default) := by rw [forgets]
      exact this ▸ b
    have same : k.1.view = s.view := by
      have : k.1.forget.view = s.forget.view := by rw [forgets]
      exact this
    rw [same]
    exact (fails_iff_place view ok).mp (beyondRoom_fails view m.room ok beyond)
  cases hopeless : k.2 with
  | false => exact through false
  | true =>
    -- The shape is known not to fit: looking again finds the same.
    have fails := known hopeless
    have none_ := (fails_iff_place view ok).mp fails
    have same : (s.forget.settle e (s.shapes.getD e.shape default) now
          (decide (s.pass.plans < s.reserveDepth)) false).2
        = (s.forget.settle e (s.shapes.getD e.shape default) now
            (decide (s.pass.plans < s.reserveDepth)) true).2 ∧
        (s.forget.settle e (s.shapes.getD e.shape default) now
          (decide (s.pass.plans < s.reserveDepth)) false).1.forget
        = (s.forget.settle e (s.shapes.getD e.shape default) now
            (decide (s.pass.plans < s.reserveDepth)) true).1.forget := by
      have looked : ∀ hopeless,
          s.forget.found (s.shapes.getD e.shape default) now hopeless = none := by
        intro hopeless
        unfold Sched.found
        rw [show s.forget.plain = true from rfl]
        simp only [Bool.not_true, Bool.false_and, Bool.or_false]
        split
        · rfl
        · exact none_
      have waited : ∀ t u : Sched, t.forget = u.forget → ∀ x,
          (t.wait x).2 = (u.wait x).2 ∧ (t.wait x).1.forget = (u.wait x).1.forget := by
        intro t u h x
        have a := wait_forget t x
        have b := wait_forget u x
        rw [h] at a
        have := a.symm.trans b
        simp only [Prod.mk.injEq] at this
        exact ⟨this.2, this.1⟩
      unfold Sched.settle
      cases decide (s.pass.plans < s.reserveDepth) with
      | false =>
        simp only [Bool.false_and, Bool.not_false, Bool.and_self, Bool.false_eq_true, ite_false,
          ite_true, looked]
        exact waited (s.forget.remember e.shape (s.shapes.getD e.shape default))
          { s.forget with remembered := s.forget.remembered + 1 } rfl _
      | true =>
        simp only [Bool.not_true, Bool.and_false, Bool.false_eq_true, ite_false, ite_true, looked]
        refine waited _ _ ?_ _
        rw [← planFor_forget, ← planFor_forget]
        rfl
    have other := through true
    exact ⟨same.1.trans other.1, same.2.trans other.2⟩

theorem consider_plain (hard : Shape → Shape → Bool) (s : Sched) (e : Entry) (now : Nat) :
    (s.consider hard e now).1.plain = s.plain := by
  have wait : ∀ (t : Sched) x, (t.wait x).1.plain = t.plain := by
    intro t x
    unfold Sched.wait Sched.waitingReason
    dsimp only
    split
    · rfl
    split <;> rfl
  have planFor : ∀ (t : Sched) job sh, (t.planFor job sh now).plain = t.plain := by
    intro t job sh
    unfold Sched.planFor
    split <;> rfl
  have settle : ∀ (t : Sched) sh mayPlan hopeless,
      (t.settle e sh now mayPlan hopeless).1.plain = t.plain := by
    intro t sh mayPlan hopeless
    unfold Sched.settle
    split
    · rw [wait]
    split
    · rfl
    · rw [wait]
      split
      · rw [planFor]
        split <;> rfl
      · split <;> rfl
  unfold Sched.consider
  dsimp only
  split
  · rfl
  split
  · rfl
  rw [settle]
  split
  · rfl
  obtain ⟨_, eq⟩ := s.knownToFail_eq hard e.shape
  rw [eq]

/-- A plain state that differs from `s` only in memory. -/
structure Plain (s t : Sched) : Prop where
  plain : t.plain = true
  same : t.forget = s.forget

theorem Plain.consider {hard : Shape → Shape → Bool} (sound : HardSound hard) {s t : Sched}
    {now : Nat} (h : Plain s t) (w : Walking s now) (m : Memo s now) {e : Entry}
    (he : e ∈ s.queue) :
    (t.consider hard e now).2 = (s.consider hard e now).2 ∧
      Plain (s.consider hard e now).1 (t.consider hard e now).1 := by
  obtain ⟨a, b⟩ := consider_forget hard t e now h.plain
  obtain ⟨c, d⟩ := consider_alike sound w m he
  rw [h.same] at a b
  exact ⟨a.symm.trans c, ⟨(consider_plain _ _ _ _).trans h.plain, b.symm.trans d⟩⟩

theorem Plain.visit {hard : Shape → Shape → Bool} (sound : HardSound hard) {s t : Sched}
    {now : Nat} (h : Plain s t) (w : Walking s now) (m : Memo s now) (r : Report) :
    (t.visit hard now r).2 = (s.visit hard now r).2 ∧
      Plain (s.visit hard now r).1 (t.visit hard now r).1 := by
  have queue : t.queue = s.queue := by
    have := congrArg Sched.queue h.same
    exact this
  have next : t.pass.next = s.pass.next := by
    have := congrArg (fun x : Sched => x.pass.next) h.same
    exact this
  have w1 : Walking { s with pass := { s.pass with next := s.pass.next + 1 } } now :=
    w.irrelevant (remembered := s.remembered) rfl id rfl
  have m1 : Memo { s with pass := { s.pass with next := s.pass.next + 1 } } now :=
    ⟨m.failed, m.after, m.room⟩
  have h1 : Plain { s with pass := { s.pass with next := s.pass.next + 1 } }
      { t with pass := { t.pass with next := t.pass.next + 1 } } := by
    refine ⟨h.plain, ?_⟩
    have := congrArg (fun x : Sched => { x with pass := { x.pass with next := s.pass.next + 1 } })
      h.same
    rw [next]
    exact this
  unfold Sched.visit
  dsimp only
  rw [queue, next]
  rw [next, queue] at h1
  cases found : s.queue[s.pass.next]? with
  | none =>
    dsimp only
    exact ⟨rfl, h1⟩
  | some e =>
    dsimp only
    cases dead : e.dead with
    | true =>
      simp only [ite_true]
      exact ⟨by trivial, h1⟩
    | false =>
    simp only [Bool.false_eq_true, ite_false]
    obtain ⟨answer, after⟩ := h1.consider sound w1 m1 (e := e) (List.mem_of_getElem? found)
    rw [answer]
    cases a : (({ s with pass := { s.pass with next := s.pass.next + 1 } } : Sched).consider hard e
        now).2 with
    | started start => exact ⟨rfl, after⟩
    | waits reason =>
      dsimp only
      split
      · exact ⟨rfl, after⟩
      · refine ⟨rfl, ⟨after.plain, ?_⟩⟩
        have := congrArg (fun x : Sched => { x with queue := x.queue.modify s.pass.next (fun y => { y with reason := reason }) }) after.same
        exact this

theorem Plain.walk {hard : Shape → Shape → Bool} (sound : HardSound hard) (now maxStarts : Nat) :
    ∀ fuel s t r, Plain s t → Walking s now → Memo s now →
      (Sched.walk hard now maxStarts fuel t r).2 = (Sched.walk hard now maxStarts fuel s r).2 ∧
        Plain (Sched.walk hard now maxStarts fuel s r).1
          (Sched.walk hard now maxStarts fuel t r).1 := by
  intro fuel
  induction fuel with
  | zero => intro s t r h _ _; exact ⟨rfl, h⟩
  | succ n ih =>
    intro s t r h w m
    have queue : t.queue = s.queue := by
      have := congrArg Sched.queue h.same
      exact this
    have next : t.pass.next = s.pass.next := by
      have := congrArg (fun x : Sched => x.pass.next) h.same
      exact this
    have valid : t.pass.valid = s.pass.valid := by
      have := congrArg (fun x : Sched => x.pass.valid) h.same
      exact this
    by_cases c : s.pass.valid = true ∧ s.pass.next < s.queue.length ∧ r.starts.length < maxStarts
    · have c' : t.pass.valid = true ∧ t.pass.next < t.queue.length ∧ r.starts.length < maxStarts := by
        rw [valid, queue, next]
        exact c
      obtain ⟨report, after⟩ := h.visit sound w m r
      rw [walk_step c, walk_step c', report]
      exact ih _ _ _ after (w.visit hard r) (Memo.visit sound w m r)
    · have c' : ¬ (t.pass.valid = true ∧ t.pass.next < t.queue.length ∧ r.starts.length < maxStarts) := by
        rw [valid, queue, next]
        exact c
      rw [walk_stops c, walk_stops c']
      exact ⟨rfl, h⟩

theorem setEnd_forget (s : Sched) (job now ends : Nat) :
    s.forget.setEnd job now ends = (s.setEnd job now ends).forget := by
  unfold Sched.setEnd
  rw [show s.forget.held = s.held from rfl]
  split
  · rfl
  split <;> rfl

theorem beginPass_forget (s : Sched) (now : Nat) :
    (s.forget.beginPass now).forget = (s.beginPass now).forget := by
  have fold : ∀ (l : List Held) (t : Sched),
      l.foldl (fun s h => s.setEnd h.job now (plus now 1)) t.forget
        = (l.foldl (fun s h => s.setEnd h.job now (plus now 1)) t).forget := by
    intro l
    induction l with
    | nil => intro t; rfl
    | cons x l ih =>
      intro t
      rw [List.foldl_cons, List.foldl_cons, setEnd_forget, ih]
  have overdue : s.forget.overdue now = s.overdue now := rfl
  rw [s.beginPass_eq, s.forget.beginPass_eq, overdue, fold]
  rfl

/-- **Remembering failures changes no decision.** In every state a controller can reach, a
pass gives the same starts and reasons as the same pass with remembering switched off, and
leaves the same state but for the memory. -/
theorem Reachable.run_plain {hard : Shape → Shape → Bool} (sound : HardSound hard) {s t : Sched}
    {now : Nat} (h : Reachable hard s now) (plain : Plain s t) (maxStarts : Nat) :
    (t.run hard now maxStarts).2 = (s.run hard now maxStarts).2 ∧
      Plain (s.run hard now maxStarts).1 (t.run hard now maxStarts).1 := by
  have inv := h.inv
  have valid : t.pass.valid = s.pass.valid := by
    have := congrArg (fun x : Sched => x.pass.valid) plain.same
    exact this
  have held : t.held = s.held := by
    have := congrArg Sched.held plain.same
    exact this
  unfold Sched.run
  dsimp only
  rw [valid, held]
  split
  · obtain ⟨inv', fresh, over, _⟩ := inv.beginPass
    have w : Walking (s.beginPass now) now := ⟨inv', inv'.plans (by rw [fresh]; rfl), over⟩
    have p : Plain (s.beginPass now) (t.beginPass now) := by
      have kept : ∀ x : Sched, (x.beginPass now).plain = x.plain :=
        fun x => by
          have fold : ∀ (l : List Held) (y : Sched),
              (l.foldl (fun s h => s.setEnd h.job now (plus now 1)) y).plain = y.plain := by
            intro l
            induction l with
            | nil => intro y; rfl
            | cons a l ih =>
              intro y
              rw [List.foldl_cons, ih, (y.setEnd_keeps _ _ _).2.2.2.2.1]
          rw [x.beginPass_eq]
          exact fold _ _
      refine ⟨(kept t).trans plain.plain, ?_⟩
      rw [← beginPass_forget, plain.same, beginPass_forget]
    have length : ((t.beginPass now).queue.length - (t.beginPass now).pass.next)
        = (s.beginPass now).queue.length - (s.beginPass now).pass.next := by
      rw [show (t.beginPass now).queue = (s.beginPass now).queue from (by have := congrArg Sched.queue p.same; exact this),
        show (t.beginPass now).pass.next = (s.beginPass now).pass.next from
          (by have := congrArg (fun x : Sched => x.pass.next) p.same; exact this)]
    rw [length]
    exact Plain.walk sound now maxStarts _ _ _ _ p w (Memo.fresh fresh (Roomy.beginPass inv))
  · rename_i c
    simp only [Bool.or_eq_true, Bool.not_eq_eq_eq_not, Bool.not_true, List.any_eq_true,
      decide_eq_true_eq, not_or, not_exists, not_and, Bool.not_eq_false] at c
    have over : NotOverdue s now := fun x hx => Nat.lt_of_not_le (c.2 x hx)
    have w : Walking s now := ⟨inv, inv.plans c.1, over⟩
    have length : (t.queue.length - t.pass.next) = s.queue.length - s.pass.next := by
      rw [show t.queue = s.queue from (by have := congrArg Sched.queue plain.same; exact this),
        show t.pass.next = s.pass.next from (by have := congrArg (fun x : Sched => x.pass.next) plain.same; exact this)]
    rw [length]
    exact Plain.walk sound now maxStarts _ _ _ _ plain w (h.memo sound c.1 over.quiet)

/-- With the comparison of the code. -/
theorem Reachable.run_forget {s : Sched} {now : Nat} (h : Reachable atLeastAsHard s now)
    (maxStarts : Nat) :
    (s.forget.run atLeastAsHard now maxStarts).2 = (s.run atLeastAsHard now maxStarts).2 :=
  (h.run_plain hardSound_atLeastAsHard (t := s.forget) ⟨rfl, rfl⟩ maxStarts).1

end Purr
