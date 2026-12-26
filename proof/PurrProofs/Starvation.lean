import PurrProofs.Shortcuts

/-!
# No starvation

The first job that waits for resources starts no later than it was first planned.

`Waits s now job shape B` says that `job` is at the head of the queue in state `s` with the
promise `B`: the running jobs leave room for it from `B` on, and if the pass may still be
continued it is planned at `B` or earlier and that room is kept from the jobs behind it.

* `first_plan`: how a promise arises, and the bound on the wait. A pass begun anew starts
  the job at the head or plans it. If the job fits the empty machine, it is planned no later
  than `E`, where `E` is any instant after now by which all running jobs are expected to
  have ended.
* `Waits.run`: a later pass starts the job or keeps the promise, which then lies ahead. The
  promise moves only if some job is past its expected end when the pass begins, and then
  to the next instant at most.
* `Waits.event` and `Waits.events`: the same over any history of the events in `Event`:
  time passing, running jobs ending or being given an earlier end, jobs queued behind it,
  other jobs dequeued, nodes entering service, array limits, and passes.
* `Waits.starts` and `no_starvation`: a pass at `B` or later, with no job past its expected
  end, starts it, however long the history before.

The assumptions are the ones `Event` leaves out: nothing is queued ahead of the job, no
node leaves service, no running job is given a later end, and the job is not held back by
an array limit. A job that outlives its limit is not an event; it shows as overdue.
-/

namespace Purr

/-! ## Room in the running jobs' skylines -/

/-- The running jobs leave room for the shape from `u` on. -/
def Room (s : Sched) (sh : Shape) (u : Nat) : Prop := ∃ Q, Valid s.baseView sh u Q

theorem load_from_zero_anti {bs : List Booking} (zero : ∀ b ∈ bs, b.start = 0) {i u u' d : Nat}
    (h : u ≤ u') : load bs i u' d ≤ load bs i u d := by
  induction bs with
  | nil => exact Nat.le_refl _
  | cons b bs ih =>
    rw [load_cons, load_cons]
    have := ih fun x hx => zero x (List.mem_cons_of_mem _ hx)
    split
    · rename_i c
      rw [Booking.covers_iff] at c
      rw [ite_eq_left ((b.covers_iff i u).mpr ⟨c.1, by rw [zero b (by simp)]; exact Nat.zero_le _,
        Nat.lt_of_le_of_lt h c.2.2⟩)]
      omega
    · omega

theorem running_from_zero (s : Sched) : ∀ b ∈ s.running, b.start = 0 := by
  intro b hb
  obtain ⟨x, _, hb⟩ := List.mem_flatMap.mp hb
  obtain ⟨p, _, rfl⟩ := List.mem_map.mp hb
  rfl

/-- Running jobs only end, so the free resources in their skylines only grow. -/
theorem base_grows {s : Sched} {now : Nat} (h : Inv s now) {i : Nat} {n : NodeState}
    (hn : s.nodes[i]? = some n) {u u' : Nat} (g : now ≤ u) (g' : u ≤ u') (small : u' < FAR) :
    VLe (n.base.value u) (n.base.value u') := fun d => by
  have l := h.base i n hn
  have a := l.sum u g (by omega) d
  have b := l.sum u' (by omega) small d
  have := load_from_zero_anti (running_from_zero s) (i := i) (d := d) g'
  omega

theorem base_get {s : Sched} {i : Nat} {m : Seen} (h : s.baseView[i]? = some m) :
    ∃ n, s.nodes[i]? = some n ∧ m = ⟨n.node, n.usable, n.base⟩ := by
  unfold Sched.baseView at h
  rw [List.getElem?_map] at h
  obtain ⟨n, hn, e⟩ := Option.map_eq_some_iff.mp h
  exact ⟨n, hn, e.symm⟩

/-- Room from `u` is room from any later instant. -/
theorem Room.later {s : Sched} {now : Nat} (h : Inv s now) {sh : Shape} (hl : 0 < sh.limit)
    {u u' : Nat} (g : now ≤ u) (g' : u ≤ u') (small : u' < FAR) (room : Room s sh u) :
    Room s sh u' := by
  obtain ⟨Q, valid⟩ := room
  refine ⟨Q, { valid with each := fun p hp => ?_ }⟩
  obtain ⟨m, hm, usable, fits, free, cores⟩ := valid.each p hp
  obtain ⟨n, hn, rfl⟩ := base_get hm
  refine ⟨_, hm, usable, fits, ?_, cores⟩
  have wf := (h.base p.1 n hn).wf
  have small_u : u < FAR := Nat.lt_of_le_of_lt g' small
  refine Sky.le_windowMin wf (lt_plus small hl) fun v a b => ?_
  have v_small : v < FAR := Nat.lt_of_lt_of_le b (plus_le_far _ _)
  refine VLe.trans ?_ (base_grows h hn g (Nat.le_trans g' a) v_small)
  exact VLe.trans free (Sky.windowMin_le wf (Nat.le_refl u) (Or.inl (lt_plus small_u hl)))

/-- Room stays when the running jobs hold no more than before from then on, and no node
leaves service. -/
theorem Room.mono {s t : Sched} {now : Nat} (h : Inv s now) (h' : Inv t now)
    (nodes : ∀ (i : Nat) (n : NodeState), s.nodes[i]? = some n →
      ∃ m : NodeState, t.nodes[i]? = some m ∧ m.node = n.node ∧ (n.usable = true → m.usable = true))
    {sh : Shape} (hl : 0 < sh.limit) {u : Nat} (g : now ≤ u) (small : u < FAR)
    (less : ∀ i v d, u ≤ v → v < FAR → load t.running i v d ≤ load s.running i v d)
    (room : Room s sh u) : Room t sh u := by
  obtain ⟨Q, valid⟩ := room
  refine ⟨Q, { valid with each := fun p hp => ?_ }⟩
  obtain ⟨m, hm, usable, fits, free, cores⟩ := valid.each p hp
  obtain ⟨n, hn, rfl⟩ := base_get hm
  obtain ⟨n', hn', node, use⟩ := nodes p.1 n hn
  have get : t.baseView[p.1]? = some ⟨n'.node, n'.usable, n'.base⟩ := by
    unfold Sched.baseView
    rw [List.getElem?_map, hn']
    rfl
  refine ⟨_, get, use usable, node ▸ fits, ?_, cores⟩
  have old := h.base p.1 n hn
  have new := h'.base p.1 n' hn'
  refine Sky.le_windowMin new.wf (lt_plus small hl) fun v a b d => ?_
  have early : v < FAR := Nat.lt_of_lt_of_le b (plus_le_far _ _)
  have f := (free.trans (Sky.windowMin_le old.wf a (Or.inl b))) d
  have x := old.sum v (Nat.le_trans g a) early d
  have y := new.sum v (Nat.le_trans g a) early d
  have z := less p.1 v d a early
  rw [node] at y
  change amt p.2.amount d ≤ amt (n'.base.value v) d
  change amt p.2.amount d ≤ amt (n.base.value v) d at f
  omega

/-! ## The head of the queue -/

/-- The entry of `job` at position `k` is the first that its partition lets start. -/
structure Heads (s : Sched) (k job shape : Nat) : Prop where
  here : ∃ x, s.queue[k]? = some x ∧ x.dead = false ∧ x.job = job ∧ x.shape = shape ∧
    x.throttle = none
  ahead : ∀ i < k, ∀ x, s.queue[i]? = some x →
    x.dead = true ∨ (s.shapes.getD x.shape default).blocked.isSome = true
  open_ : (s.shapes.getD shape default).blocked = none

/-- A reservation for the shape from `a` on that no plan of the pass counts on: there is
room for it between what the pass may still use and what the running jobs leave. -/
structure Reserved (s : Sched) (sh : Shape) (a : Nat) (Q : Places) : Prop where
  early : a < FAR
  valid : Valid s.baseView sh a Q
  apart : ∀ p ∈ Q, ∀ n, s.nodes[p.1]? = some n → ∀ u, a ≤ u → u < plus a sh.limit →
    VLe (vadd (n.sky.value u) p.2.amount) (n.base.value u)

structure Waits (s : Sched) (now job shape B : Nat) : Prop where
  inv : Inv s now
  memo : s.pass.valid = true → Quiet s now → Memo s now
  head : ∃ k, Heads s k job shape ∧ (s.pass.valid = true → k < s.pass.next)
  room : Room s (s.shapes.getD shape default) (max B now)
  planned : s.pass.valid = true → ∃ a Q, a ≤ B ∧ (job, a) ∈ s.pass.starts ∧
    Reserved s (s.shapes.getD shape default) a Q
  early : B < FAR

theorem Waits.shape {s : Sched} {now job shape B : Nat} (w : Waits s now job shape B) :
    shape < s.shapes.length ∧ s.shapes.getD shape default ∈ s.shapes ∧
      ShapeOk s.view (s.shapes.getD shape default) := by
  obtain ⟨k, head, _⟩ := w.head
  obtain ⟨x, here, _, _, sh, _⟩ := head.here
  have lt : shape < s.shapes.length :=
    sh ▸ (w.inv.sound.entries x (List.mem_of_getElem? here)).1
  obtain ⟨member, ok, _⟩ := shape_of_lt w.inv lt
  exact ⟨lt, member, ok⟩

/-! ## A pass leaves a reservation alone -/

/-- What the loop of a pass must not disturb. -/
structure Protected (s : Sched) (sh : Shape) (now job a : Nat) (Q : Places) : Prop where
  planned : (job, a) ∈ s.pass.starts
  reserved : Reserved s sh a Q
  ahead_of_now : now ≤ a

theorem Reserved.memory {s : Sched} {sh : Shape} {a : Nat} {Q : Places} (h : Reserved s sh a Q)
    {pass : Pass} {queue : List Entry} {remembered : Nat} :
    Reserved { s with pass := pass, queue := queue, remembered := remembered } sh a Q :=
  ⟨h.early, h.valid, h.apart⟩

theorem Reserved.start {s : Sched} {sh : Shape} {now a : Nat} {Q : Places} (w : Walking s now)
    (ha : now ≤ a) (ok : ShapeOk s.view sh) (h : Reserved s sh a Q) (e : Entry)
    (he : e ∈ s.queue) (live : e.dead = false) {x : Shape} (xl : 0 < x.limit) {places : Places}
    (v : Valid s.view x now places) :
    Reserved (s.start e x places now).1 sh a Q := by
  have after := w.start e he live xl v
  have inv := w.inv
  have nodes : (s.start e x places now).1.nodes
      = places.foldl (fun ns p => ns.modify p.1 (·.start now (plus now x.limit) p.2.amount))
          s.nodes := rfl
  obtain ⟨P, planned⟩ := w.plans
  have distinct := v.distinct
  -- On every node the pass and the running jobs both gave up the same, which was free.
  have apart : ∀ p ∈ Q, ∀ n', (s.start e x places now).1.nodes[p.1]? = some n' →
      ∀ u, a ≤ u → u < plus a sh.limit →
        VLe (vadd (n'.sky.value u) p.2.amount) (n'.base.value u) := by
    intro p hp n' hn u g b
    rw [nodes] at hn
    obtain ⟨n, hm, q⟩ := get_after_places distinct
      (fun d n => n.start now (plus now x.limit) d.amount) s.nodes p.1 n' hn
    have old := h.apart p hp n hm u g b
    rcases q with ⟨r, hr, ri, found, rfl⟩ | ⟨_, rfl⟩
    rotate_left
    · exact old
    have small : u < FAR := Nat.lt_of_lt_of_le b (plus_le_far _ _)
    have sky_wf := (planned.ledger p.1 n hm).wf
    have base_wf := (inv.base p.1 n hm).wf
    have past : n.sky.origin ≤ u := by
      have := (planned.ledger p.1 n hm).past
      omega
    have base_past := (inv.base p.1 n hm).past
    have room := (Valid.place planned v hr (ri ▸ hm)).2
    rw [NodeState.value_start base_wf base_past inv.time (by omega)]
    show VLe (vadd ((n.sky.take now (plus now x.limit) r.2.amount).value u) p.2.amount)
      (((n.base.advance now).take now (plus now x.limit) r.2.amount).value u)
    have moved := Sky.wf_advance base_wf inv.time
    have origin : (n.base.advance now).origin ≤ u := by
      rw [Sky.origin_advance_le base_wf base_past]
      omega
    rw [Sky.value_take sky_wf inv.time past, Sky.value_take moved inv.time origin,
      Sky.value_advance base_wf (by omega : now ≤ u)]
    split
    · rename_i inside
      have fits := room u (by omega) (by omega)
      intro d
      have := old d
      have := fits d
      simp only [amt_vadd, amt_vsub] at *
      omega
    · exact old
  refine ⟨h.early, { h.valid with each := fun p hp => ?_ }, apart⟩
  obtain ⟨m, hm, usable, fits, _, cores⟩ := h.valid.each p hp
  obtain ⟨n, hn, rfl⟩ := base_get hm
  -- The same node, after the start.
  have same : (s.start e x places now).1.nodes.map (fun n => (n.node, n.usable))
      = s.nodes.map fun n => (n.node, n.usable) := by
    rw [nodes]
    exact map_foldl_modify_of_keeps Prod.fst (fun (p : Nat × Demand) (n : NodeState) => n.start now (plus now x.limit) p.2.amount)
      (fun n : NodeState => (n.node, n.usable)) (fun _ _ => rfl) places s.nodes
  obtain ⟨n', hn', node, use⟩ : ∃ n', (s.start e x places now).1.nodes[p.1]? = some n' ∧
      n'.node = n.node ∧ n'.usable = n.usable := by
    have := congrArg (fun l => l[p.1]?) same
    simp only [List.getElem?_map, hn, Option.map_some] at this
    obtain ⟨n', hn', e⟩ := Option.map_eq_some_iff.mp this
    simp only [Prod.mk.injEq] at e
    exact ⟨n', hn', e.1, e.2⟩
  have get : (s.start e x places now).1.baseView[p.1]? = some ⟨n'.node, n'.usable, n'.base⟩ := by
    unfold Sched.baseView
    rw [List.getElem?_map, hn']
    rfl
  refine ⟨_, get, use ▸ usable, node ▸ fits, ?_, cores⟩
  have wf := (after.inv.base p.1 n' hn').wf
  have small : a < FAR := h.early
  refine Sky.le_windowMin wf (lt_plus small ok.limit_pos) fun u g b => ?_
  have := apart p hp n' hn' u g b
  intro d
  have := this d
  simp only [amt_vadd] at this
  omega

theorem Reserved.reserve {s : Sched} {sh : Shape} {now a : Nat} {Q : Places} (w : Walking s now)
    (h : Reserved s sh a Q) (job : Nat) {x : Shape} {at_ : Nat} {places : Places}
    (v : Valid s.view x at_ places) (small : at_ < FAR) :
    Reserved (s.reserve job at_ (plus at_ x.limit) places) sh a Q := by
  have inv := w.inv
  obtain ⟨P, planned⟩ := w.plans
  have distinct := v.distinct
  have nodes : (s.reserve job at_ (plus at_ x.limit) places).nodes
      = places.foldl (fun ns p => ns.modify p.1 (·.reserve at_ (plus at_ x.limit) p.2.amount))
          s.nodes := rfl
  have base : (s.reserve job at_ (plus at_ x.limit) places).baseView = s.baseView := by
    unfold Sched.baseView
    rw [nodes]
    exact map_foldl_modify_of_keeps Prod.fst
      (fun (p : Nat × Demand) (n : NodeState) => n.reserve at_ (plus at_ x.limit) p.2.amount)
      (fun n : NodeState => (⟨n.node, n.usable, n.base⟩ : Seen)) (fun _ _ => rfl) places s.nodes
  refine ⟨h.early, base ▸ h.valid, fun p hp n' hn u g b => ?_⟩
  rw [nodes] at hn
  obtain ⟨n, hm, q⟩ := get_after_places distinct
    (fun d n => n.reserve at_ (plus at_ x.limit) d.amount) s.nodes p.1 n' hn
  have old := h.apart p hp n hm u g b
  rcases q with ⟨r, _, _, _, rfl⟩ | ⟨_, rfl⟩
  rotate_left
  · exact old
  have less := Sky.value_take_le (planned.ledger p.1 n hm).wf small (plus at_ x.limit) r.2.amount u
  intro d
  have := old d
  have := less d
  show amt (vadd ((n.sky.take at_ (plus at_ x.limit) r.2.amount).value u) p.2.amount) d
    ≤ amt (n.base.value u) d
  simp only [amt_vadd] at *
  omega

theorem Protected.settle {s : Sched} {sh : Shape} {now job a : Nat} {Q : Places}
    (w : Walking s now) (ok : ShapeOk s.view sh) (h : Protected s sh now job a Q) (e : Entry)
    (he : e ∈ s.queue) (live : e.dead = false) {x : Shape} (member : x ∈ s.shapes)
    (mayPlan hopeless : Bool) :
    Protected (s.settle e x now mayPlan hopeless).1 sh now job a Q := by
  have okx := (w.inv.sound.shapes x member).1
  have wait : ∀ t : Sched, Protected t sh now job a Q → ∀ y,
      Protected (t.wait y).1 sh now job a Q := by
    intro t ht y
    obtain ⟨blocked, eq⟩ := t.waitingReason_eq y
    show Protected (t.waitingReason y).1 sh now job a Q
    rw [eq]
    exact ⟨ht.planned, ht.reserved.memory (queue := t.queue) (remembered := t.remembered),
      ht.ahead_of_now⟩
  unfold Sched.settle
  split
  · exact wait { s with remembered := s.remembered + 1 } ⟨h.planned, h.reserved.memory (remembered := s.remembered + 1),
      h.ahead_of_now⟩ _
  split
  · rename_i places found
    have valid := place_valid w.viewOk okx (Nat.le_refl _) w.inv.time (Sched.found_some found)
    exact ⟨h.planned, h.reserved.start w h.ahead_of_now ok e he live okx.limit_pos valid,
      h.ahead_of_now⟩
  have noted : Protected (if hopeless then s else s.remember e.shape x) sh now job a Q ∧
      Walking (if hopeless then s else s.remember e.shape x) now ∧
      (if hopeless then s else s.remember e.shape x).view = s.view := by
    split
    · exact ⟨h, w, rfl⟩
    obtain ⟨failed, eq⟩ := s.remember_eq e.shape x
    rw [eq]
    exact ⟨⟨h.planned, h.reserved.memory (queue := s.queue) (remembered := s.remembered),
      h.ahead_of_now⟩, w.irrelevant (remembered := s.remembered) rfl id rfl, rfl⟩
  generalize (if hopeless then s else s.remember e.shape x) = t at noted ⊢
  obtain ⟨ht, wt, view⟩ := noted
  refine wait _ ?_ _
  split
  rotate_left
  · exact ht
  unfold Sched.planFor
  cases found : earliest t.view x now with
  | none => exact ht
  | some p =>
    obtain ⟨at_, places⟩ := p
    rw [view] at found
    obtain ⟨_, small, valid⟩ := earliest_valid (w.viewOk) okx found
    exact ⟨List.mem_append_left _ ht.planned,
      ht.reserved.reserve wt e.job (view ▸ valid) small, ht.ahead_of_now⟩

theorem Protected.consider {hard : Shape → Shape → Bool} {s : Sched} {sh : Shape}
    {now job a : Nat} {Q : Places} (w : Walking s now) (ok : ShapeOk s.view sh)
    (h : Protected s sh now job a Q) (e : Entry) (he : e ∈ s.queue) (live : e.dead = false) :
    Protected (s.consider hard e now).1 sh now job a Q := by
  have member := Sched.shape_member w.inv he
  unfold Sched.consider
  dsimp only
  generalize s.shapes.getD e.shape default = x at member ⊢
  split
  · exact h
  split
  · exact h
  obtain ⟨failedIn, known⟩ : ∃ failedIn,
      (if s.plain then (s, false) else s.knownToFail hard e.shape).1
        = { s with pass := { s.pass with failedIn := failedIn } } := by
    split
    · exact ⟨_, rfl⟩
    · exact s.knownToFail_eq hard e.shape
  rw [known]
  have w1 : Walking { s with pass := { s.pass with failedIn := failedIn } } now :=
    w.irrelevant (remembered := s.remembered) rfl id rfl
  have h1 : Protected { s with pass := { s.pass with failedIn := failedIn } } sh now job a Q :=
    ⟨h.planned, h.reserved.memory (queue := s.queue) (remembered := s.remembered),
      h.ahead_of_now⟩
  exact h1.settle w1 ok e he live member _ _

theorem Protected.visit {hard : Shape → Shape → Bool} {s : Sched} {sh : Shape} {now job a : Nat}
    {Q : Places} (w : Walking s now) (ok : ShapeOk s.view sh) (h : Protected s sh now job a Q)
    (r : Report) : Protected (s.visit hard now r).1 sh now job a Q := by
  unfold Sched.visit
  dsimp only
  have w1 : Walking { s with pass := { s.pass with next := s.pass.next + 1 } } now :=
    w.irrelevant (remembered := s.remembered) rfl id rfl
  have h1 : Protected { s with pass := { s.pass with next := s.pass.next + 1 } } sh now job a Q :=
    ⟨h.planned, h.reserved.memory (queue := s.queue) (remembered := s.remembered),
      h.ahead_of_now⟩
  split
  · exact h1
  rename_i e found
  split
  · exact h1
  rename_i live
  have considered := h1.consider (hard := hard) w1 ok e (List.mem_of_getElem? found)
    (by simpa using live)
  split
  · exact considered
  split
  · exact considered
  · exact ⟨considered.planned, considered.reserved.memory (pass := _)
      (remembered := _), considered.ahead_of_now⟩

/-! ## The head entry survives, or its job starts -/

theorem removeRank_get (q : List Entry) (r : Rank) (k : Nat) (x : Entry) (h : q[k]? = some x) :
    (removeRank q r)[k]? = some x ∨
      x.rank = r ∧ (removeRank q r)[k]? = some { x with dead := true } := by
  unfold removeRank
  cases c : q.findIdx? fun e => e.rank == r && !e.dead with
  | none => exact Or.inl h
  | some i =>
    simp only
    rw [List.getElem?_modify, h]
    by_cases d : i = k
    · obtain ⟨lt, here, _⟩ := List.findIdx?_eq_some_iff_getElem.mp c
      have xq : q[i] = x := by
        rw [List.getElem?_eq_some_iff] at h
        obtain ⟨_, e⟩ := h
        subst d
        exact e
      simp only [xq, Bool.and_eq_true, beq_iff_eq] at here
      refine Or.inr ⟨here.1, ?_⟩
      simp [d]
    · exact Or.inl (by simp [d])

theorem foldl_removeRank_get (rs : List Rank) (q : List Entry) (k : Nat) (x : Entry)
    (h : q[k]? = some x) :
    (rs.foldl removeRank q)[k]? = some x ∨
      x.rank ∈ rs ∧ (rs.foldl removeRank q)[k]? = some { x with dead := true } := by
  induction rs generalizing q x with
  | nil => exact Or.inl h
  | cons r rs ih =>
    rw [List.foldl_cons]
    rcases removeRank_get q r k x h with c | ⟨xr, c⟩
    · rcases ih _ _ c with d | ⟨m, d⟩
      · exact Or.inl d
      · exact Or.inr ⟨List.mem_cons_of_mem _ m, d⟩
    · refine Or.inr ⟨xr ▸ List.mem_cons_self, ?_⟩
      rcases ih _ _ c with d | ⟨_, d⟩ <;> exact d

/-- Looking at an entry leaves the entry at `k` as it is, unless it starts that job. -/
theorem consider_entry (hard : Shape → Shape → Bool) {s : Sched} {now : Nat} (w : Walking s now)
    (e : Entry) (k : Nat) (x : Entry) (h : s.queue[k]? = some x) :
    (s.consider hard e now).1.queue[k]? = some x ∨
      ∃ st, (s.consider hard e now).2 = .started st ∧ st.job = x.job := by
  have wait : ∀ (t : Sched) x, (t.wait x).1.queue = t.queue := by
    intro t x
    unfold Sched.wait Sched.waitingReason
    dsimp only
    split
    · rfl
    split <;> rfl
  have planFor : ∀ (t : Sched) job sh, (t.planFor job sh now).queue = t.queue := by
    intro t job sh
    unfold Sched.planFor
    split <;> rfl
  have mem := List.mem_of_getElem? h
  have settle : ∀ t : Sched, t.queue = s.queue → t.ranks = s.ranks → ∀ sh mayPlan hopeless,
      (t.settle e sh now mayPlan hopeless).1.queue[k]? = some x ∨
        ∃ st, (t.settle e sh now mayPlan hopeless).2 = .started st ∧ st.job = x.job := by
    intro t queue ranks sh mayPlan hopeless
    unfold Sched.settle
    split
    · exact Or.inl (by rw [wait]; exact queue ▸ h)
    split
    rotate_left
    · refine Or.inl ?_
      rw [wait]
      split
      · rw [planFor]
        split
        · exact queue ▸ h
        · exact queue ▸ h
      · split
        · exact queue ▸ h
        · exact queue ▸ h
    rename_i places _
    have after : (t.start e sh places now).1.queue = (s.ranksOf e.job).foldl removeRank s.queue := by
      show (((t.ranks.find? (·.1 == e.job)).map (·.2)).getD []).foldl removeRank t.queue = _
      rw [ranks, queue]
      rfl
    rcases foldl_removeRank_get (s.ranksOf e.job) s.queue k x h with c | ⟨removed, _⟩
    · refine Or.inl ?_
      show (t.start e sh places now).1.queue[k]? = some x
      rw [after]
      exact c
    · refine Or.inr ⟨⟨e.job, sh.part, places⟩, rfl, ?_⟩
      obtain ⟨p, hp, pj, rp⟩ := ranksOf_mem removed
      rw [← (w.inv.sound.entries x mem).2, w.inv.sound.ranks_jobs p hp x.rank rp, pj]
  unfold Sched.consider
  dsimp only
  split
  · exact Or.inl h
  split
  · exact Or.inl h
  obtain ⟨failedIn, known⟩ : ∃ failedIn,
      (if s.plain then (s, false) else s.knownToFail hard e.shape).1
        = { s with pass := { s.pass with failedIn := failedIn } } := by
    split
    · exact ⟨_, rfl⟩
    · exact s.knownToFail_eq hard e.shape
  rw [known]
  exact settle { s with pass := { s.pass with failedIn := failedIn } } rfl rfl _ _ _

/-- The starts a report gains by one visit are those of the report after it. -/
theorem visit_report (hard : Shape → Shape → Bool) (s : Sched) (now : Nat) (r : Report) :
    ∃ more, (s.visit hard now r).2.starts = r.starts ++ more := by
  unfold Sched.visit
  dsimp only
  split
  · exact ⟨[], (List.append_nil _).symm⟩
  split
  · exact ⟨[], (List.append_nil _).symm⟩
  split
  · exact ⟨_, rfl⟩
  split
  · exact ⟨[], (List.append_nil _).symm⟩
  · exact ⟨[], (List.append_nil _).symm⟩

theorem walk_report (hard : Shape → Shape → Bool) (now maxStarts : Nat) :
    ∀ fuel s r, ∃ more, (Sched.walk hard now maxStarts fuel s r).2.starts = r.starts ++ more := by
  intro fuel
  induction fuel with
  | zero => intro s r; exact ⟨[], (List.append_nil _).symm⟩
  | succ n ih =>
    intro s r
    by_cases c : s.pass.valid = true ∧ s.pass.next < s.queue.length ∧ r.starts.length < maxStarts
    · rw [walk_step c]
      obtain ⟨a, e⟩ := visit_report hard s now r
      obtain ⟨b, f⟩ := ih (s.visit hard now r).1 (s.visit hard now r).2
      exact ⟨a ++ b, by rw [f, e, List.append_assoc]⟩
    · rw [walk_stops c]
      exact ⟨[], (List.append_nil _).symm⟩

theorem visit_entry (hard : Shape → Shape → Bool) {s : Sched} {now : Nat} (w : Walking s now)
    (r : Report) (k : Nat) (x : Entry) (h : s.queue[k]? = some x) :
    (∃ y : Entry, (s.visit hard now r).1.queue[k]? = some y ∧ y.key = x.key ∧
        y.throttle = x.throttle) ∨
      x.job ∈ (s.visit hard now r).2.starts.map (·.job) := by
  have w1 : Walking { s with pass := { s.pass with next := s.pass.next + 1 } } now :=
    w.irrelevant (remembered := s.remembered) rfl id rfl
  unfold Sched.visit
  dsimp only
  split
  · exact Or.inl ⟨x, h, rfl, rfl⟩
  rename_i e found
  split
  · exact Or.inl ⟨x, h, rfl, rfl⟩
  have entry := consider_entry hard w1 e k x h
  split
  · rename_i started eq
    rcases entry with c | ⟨st, a, b⟩
    · exact Or.inl ⟨x, c, rfl, rfl⟩
    · rw [eq] at a
      cases a
      exact Or.inr (List.mem_map.mpr ⟨started, List.mem_append_right _ (List.mem_singleton_self _), b⟩)
  · rename_i reason eq
    have kept : (({ s with pass := { s.pass with next := s.pass.next + 1 } } : Sched).consider hard
        e now).1.queue[k]? = some x := by
      rcases entry with c | ⟨st, a, _⟩
      · exact c
      · rw [eq] at a
        cases a
    split
    · exact Or.inl ⟨x, kept, rfl, rfl⟩
    by_cases c : s.pass.next = k
    · refine Or.inl ⟨{ x with reason := reason }, ?_, rfl, rfl⟩
      show (List.modify _ s.pass.next _)[k]? = _
      rw [List.getElem?_modify, kept]
      simp [c]
    · refine Or.inl ⟨x, ?_, rfl, rfl⟩
      show (List.modify _ s.pass.next _)[k]? = _
      rw [List.getElem?_modify, kept]
      simp [c]

theorem walk_entry (hard : Shape → Shape → Bool) (now maxStarts : Nat) :
    ∀ fuel s r, Walking s now → ∀ (k : Nat) (x : Entry), s.queue[k]? = some x → x.dead = false →
      (∃ y : Entry, (Sched.walk hard now maxStarts fuel s r).1.queue[k]? = some y ∧ y.key = x.key ∧
          y.throttle = x.throttle) ∨
        x.job ∈ (Sched.walk hard now maxStarts fuel s r).2.starts.map (·.job) := by
  intro fuel
  induction fuel with
  | zero => intro s r _ k x h _; exact Or.inl ⟨x, h, rfl, rfl⟩
  | succ n ih =>
    intro s r w k x h alive
    by_cases c : s.pass.valid = true ∧ s.pass.next < s.queue.length ∧ r.starts.length < maxStarts
    · rw [walk_step c]
      rcases visit_entry hard w r k x h with ⟨y, hy, key, thr⟩ | started
      · simp only [Entry.key, Prod.mk.injEq] at key
        have alive_y : y.dead = false := key.2.2.2 ▸ alive
        rcases ih _ _ (w.visit hard r) k y hy alive_y with ⟨z, hz, key', thr'⟩ | later
        · refine Or.inl ⟨z, hz, key'.trans ?_, thr'.trans thr⟩
          simp only [Entry.key, Prod.mk.injEq]
          exact key
        · exact Or.inr (key.2.1 ▸ later)
      · obtain ⟨more, e⟩ := walk_report hard now maxStarts n (s.visit hard now r).1
          (s.visit hard now r).2
        refine Or.inr ?_
        rw [e, List.map_append]
        exact List.mem_append_left _ started
    · rw [walk_stops c]
      exact Or.inl ⟨x, h, rfl, rfl⟩

/-! ## What a pass does to the queue -/

/-- Entries are only marked removed and given new reasons: none moves, comes back or
changes its shape. -/
def Fades (q q' : List Entry) : Prop :=
  ∀ (i : Nat) (x : Entry), q[i]? = some x →
    ∃ y : Entry, q'[i]? = some y ∧ y.shape = x.shape ∧ (x.dead = true → y.dead = true)

theorem Fades.refl (q : List Entry) : Fades q q := fun _ x h => ⟨x, h, rfl, id⟩

theorem Fades.trans {a b c : List Entry} (h : Fades a b) (g : Fades b c) : Fades a c := by
  intro i x hx
  obtain ⟨y, hy, s1, d1⟩ := h i x hx
  obtain ⟨z, hz, s2, d2⟩ := g i y hy
  exact ⟨z, hz, s2.trans s1, fun d => d2 (d1 d)⟩

theorem fades_removeRanks (rs : List Rank) (q : List Entry) : Fades q (rs.foldl removeRank q) := by
  intro i x h
  rcases foldl_removeRank_get rs q i x h with c | ⟨_, c⟩
  · exact ⟨x, c, rfl, id⟩
  · exact ⟨_, c, rfl, fun _ => rfl⟩

theorem fades_reason (q : List Entry) (k : Nat) (reason : Reason) :
    Fades q (q.modify k fun x => { x with reason }) := by
  intro i x h
  rw [List.getElem?_modify, h]
  simp only [Option.map_eq_map, Option.map_some]
  split <;> exact ⟨_, rfl, rfl, id⟩

theorem settle_queue (s : Sched) (e : Entry) (sh : Shape) (now : Nat) (mayPlan hopeless : Bool) :
    ∃ rs : List Rank, (s.settle e sh now mayPlan hopeless).1.queue = rs.foldl removeRank s.queue := by
  have wait : ∀ (t : Sched) x, (t.wait x).1.queue = t.queue := by
    intro t x
    unfold Sched.wait Sched.waitingReason
    dsimp only
    split
    · rfl
    split <;> rfl
  have planFor : ∀ (t : Sched) job sh, (t.planFor job sh now).queue = t.queue := by
    intro t job sh
    unfold Sched.planFor
    split <;> rfl
  unfold Sched.settle
  split
  · exact ⟨[], wait _ _⟩
  split
  · exact ⟨_, rfl⟩
  · refine ⟨[], ?_⟩
    rw [wait]
    split
    · rw [planFor]
      split <;> rfl
    · split <;> rfl

theorem consider_queue (hard : Shape → Shape → Bool) (s : Sched) (e : Entry) (now : Nat) :
    ∃ rs : List Rank, (s.consider hard e now).1.queue = rs.foldl removeRank s.queue := by
  unfold Sched.consider
  dsimp only
  split
  · exact ⟨[], rfl⟩
  split
  · exact ⟨[], rfl⟩
  obtain ⟨failedIn, known⟩ : ∃ failedIn,
      (if s.plain then (s, false) else s.knownToFail hard e.shape).1
        = { s with pass := { s.pass with failedIn := failedIn } } := by
    split
    · exact ⟨_, rfl⟩
    · exact s.knownToFail_eq hard e.shape
  rw [known]
  exact settle_queue _ _ _ _ _ _

theorem visit_fades (hard : Shape → Shape → Bool) (s : Sched) (now : Nat) (r : Report) :
    Fades s.queue (s.visit hard now r).1.queue := by
  unfold Sched.visit
  dsimp only
  split
  · exact Fades.refl _
  rename_i e _
  split
  · exact Fades.refl _
  obtain ⟨rs, eq⟩ := consider_queue hard
    { s with pass := { s.pass with next := s.pass.next + 1 } } e now
  have one : Fades s.queue (({ s with pass := { s.pass with next := s.pass.next + 1 } }
      : Sched).consider hard e now).1.queue := by
    rw [eq]
    exact fades_removeRanks rs s.queue
  split
  · exact one
  split
  · exact one
  · exact one.trans (fades_reason _ _ _)

theorem walk_fades (hard : Shape → Shape → Bool) (now maxStarts : Nat) :
    ∀ fuel s r, Fades s.queue (Sched.walk hard now maxStarts fuel s r).1.queue := by
  intro fuel
  induction fuel with
  | zero => intro s r; exact Fades.refl _
  | succ n ih =>
    intro s r
    by_cases c : s.pass.valid = true ∧ s.pass.next < s.queue.length ∧ r.starts.length < maxStarts
    · rw [walk_step c]
      exact (visit_fades hard s now r).trans (ih _ _)
    · rw [walk_stops c]
      exact Fades.refl _

/-! ## Passing over what is ahead -/

/-- Visiting positions that are removed or blocked changes reasons only. -/
theorem walk_skips (hard : Shape → Shape → Bool) (now maxStarts : Nat) :
    ∀ j s r, s.pass.valid = true → r.starts.length < maxStarts →
      s.pass.next + j ≤ s.queue.length →
      (∀ i, s.pass.next ≤ i → i < s.pass.next + j → ∀ x, s.queue[i]? = some x →
        x.dead = true ∨ (s.shapes.getD x.shape default).blocked.isSome = true) →
      ∃ queue waiting,
        Sched.walk hard now maxStarts j s r
          = ({ s with queue := queue, pass := { s.pass with next := s.pass.next + j } },
              { r with waiting := waiting }) ∧
        queue.map Entry.key = s.queue.map Entry.key ∧
        ∀ i, s.pass.next + j ≤ i → queue[i]? = s.queue[i]? := by
  intro j
  induction j with
  | zero =>
    intro s r _ _ _ _
    exact ⟨s.queue, r.waiting, rfl, rfl, fun _ _ => rfl⟩
  | succ n ih =>
    intro s r valid room le idle
    have c : s.pass.valid = true ∧ s.pass.next < s.queue.length ∧ r.starts.length < maxStarts :=
      ⟨valid, by omega, room⟩
    have here : s.queue[s.pass.next]? = some (s.queue[s.pass.next]'(c.2.1)) :=
      List.getElem?_eq_getElem c.2.1
    -- One position: nothing but the position and perhaps a reason changes.
    have one : ∃ queue waiting, s.visit hard now r
        = ({ s with queue := queue, pass := { s.pass with next := s.pass.next + 1 } },
            { r with waiting := waiting }) ∧
        queue.map Entry.key = s.queue.map Entry.key ∧
        ∀ i, s.pass.next + 1 ≤ i → queue[i]? = s.queue[i]? := by
      generalize s.queue[s.pass.next]'(c.2.1) = x at here
      unfold Sched.visit
      dsimp only
      rw [here]
      dsimp only
      split
      · exact ⟨s.queue, r.waiting, rfl, rfl, fun _ _ => rfl⟩
      rename_i alive
      rcases idle _ (Nat.le_refl _) (by omega) x here with d | blocked
      · exact absurd d alive
      obtain ⟨reason, eq⟩ := Option.isSome_iff_exists.mp blocked
      have consider : ({ s with pass := { s.pass with next := s.pass.next + 1 } } : Sched).consider
          hard x now
          = ({ s with pass := { s.pass with next := s.pass.next + 1 } }, .waits reason) := by
        unfold Sched.consider
        dsimp only
        rw [eq]
      rw [consider]
      dsimp only
      split
      · exact ⟨s.queue, r.waiting, rfl, rfl, fun _ _ => rfl⟩
      refine ⟨_, _, rfl, ?_, fun i hi => ?_⟩
      · refine map_modify_of_keeps Entry.key (fun _ => ?_) _ _
        rfl
      · show (List.modify _ s.pass.next _)[i]? = _
        rw [List.getElem?_modify]
        have : s.pass.next ≠ i := by omega
        cases s.queue[i]? <;> simp [this]
    obtain ⟨queue, waiting, eq, keys, after⟩ := one
    have length : queue.length = s.queue.length := by
      have := congrArg List.length keys
      simpa using this
    have keyed : ∀ (i : Nat) (x : Entry), queue[i]? = some x →
        ∃ y : Entry, s.queue[i]? = some y ∧ y.key = x.key := by
      intro i x hx
      have := congrArg (fun l => l[i]?) keys
      simp only [List.getElem?_map, hx, Option.map_some] at this
      obtain ⟨y, hy, k⟩ := Option.map_eq_some_iff.mp this.symm
      exact ⟨y, hy, k⟩
    obtain ⟨queue', waiting', eq', keys', after'⟩ := ih
      { s with queue := queue, pass := { s.pass with next := s.pass.next + 1 } }
      { r with waiting := waiting } valid room (by
        show s.pass.next + 1 + n ≤ queue.length
        omega) (fun i a b x hx => by
        obtain ⟨y, hy, k⟩ := keyed i x hx
        simp only [Entry.key, Prod.mk.injEq] at k
        have := idle i (by
          change s.pass.next + 1 ≤ i at a
          omega) (by
          change i < s.pass.next + 1 + n at b
          omega) y hy
        rw [k.2.2.2, k.2.2.1] at this
        exact this)
    refine ⟨queue', waiting', ?_, keys'.trans keys, fun i hi => ?_⟩
    · rw [walk_step c, eq]
      dsimp only
      rw [eq']
      simp only [show s.pass.next + 1 + n = s.pass.next + (n + 1) by omega]
    · rw [after' i (by
        show s.pass.next + 1 + n ≤ i
        omega), after i (by omega)]

/-! ## A pass that begins anew -/

/-- In a list without repeated keys a key names one element. -/
theorem eq_of_nodup_map {α β : Type} (f : α → β) {l : List α} (nd : (l.map f).Nodup) {a b : α}
    (ha : a ∈ l) (hb : b ∈ l) (e : f a = f b) : a = b := by
  induction l with
  | nil => cases ha
  | cons y l ih =>
    rw [List.map_cons, List.nodup_cons] at nd
    cases ha with
    | head =>
      cases hb with
      | head => rfl
      | tail _ hb => exact absurd (List.mem_map.mpr ⟨b, hb, e.symm⟩) nd.1
    | tail _ ha =>
      cases hb with
      | head => exact absurd (List.mem_map.mpr ⟨a, ha, e⟩) nd.1
      | tail _ hb => exact ih nd.2 ha hb

theorem visit_started {hard : Shape → Shape → Bool} {s : Sched} {now : Nat} {r : Report} {e : Entry}
    (found : s.queue[s.pass.next]? = some e) (live : e.dead = false) {start : Start}
    (h : (({ s with pass := { s.pass with next := s.pass.next + 1 } } : Sched).consider hard e
      now).2 = .started start) :
    (s.visit hard now r).2.starts = r.starts ++ [start] := by
  unfold Sched.visit
  dsimp only
  rw [found]
  dsimp only
  rw [live]
  simp only [Bool.false_eq_true, ite_false]
  rw [h]

theorem visit_waits {hard : Shape → Shape → Bool} {s : Sched} {now : Nat} {r : Report} {e : Entry}
    (found : s.queue[s.pass.next]? = some e) (live : e.dead = false) {reason : Reason}
    (h : (({ s with pass := { s.pass with next := s.pass.next + 1 } } : Sched).consider hard e
      now).2 = .waits reason) :
    ∃ queue waiting, s.visit hard now r
      = ({ (({ s with pass := { s.pass with next := s.pass.next + 1 } } : Sched).consider hard e
            now).1 with queue := queue }, { r with waiting := waiting }) := by
  unfold Sched.visit
  dsimp only
  rw [found]
  dsimp only
  rw [live]
  simp only [Bool.false_eq_true, ite_false]
  rw [h]
  dsimp only
  split
  · exact ⟨_, r.waiting, rfl⟩
  · exact ⟨_, _, rfl⟩

/-- A plan never reaches into the empty queue: a fresh pass plans against the running jobs. -/
theorem visit_head (hard : Shape → Shape → Bool) {s : Sched} {now k job shape : Nat}
    (w : Walking s now) (fresh : s.pass = { Pass.fresh with next := k })
    (flat : s.view = s.baseView) (head : Heads s k job shape) {u : Nat} (g : now ≤ u)
    (small : u < FAR) (room : Room s (s.shapes.getD shape default) u) (room_now : Roomy s now)
    (r : Report) :
    job ∈ (s.visit hard now r).2.starts.map (·.job) ∨
      ∃ a Q, now < a ∧ a ≤ u ∧
        Protected (s.visit hard now r).1 (s.shapes.getD shape default) now job a Q := by
  obtain ⟨x, here, alive, xjob, xshape, free⟩ := head.here
  have mem := List.mem_of_getElem? here
  have lt : shape < s.shapes.length := xshape ▸ (w.inv.sound.entries x mem).1
  obtain ⟨member, ok, _⟩ := shape_of_lt w.inv lt
  have open_ := head.open_
  generalize esh : s.shapes.getD shape default = sh at member ok open_ room ⊢
  have view := w.viewOk
  have next : s.pass.next = k := by rw [fresh]
  have w1 : Walking { s with pass := { s.pass with next := s.pass.next + 1 } } now :=
    w.irrelevant (remembered := s.remembered) rfl id rfl
  -- Nothing is remembered yet, and a plan may still be made.
  have asked : (({ s with pass := { s.pass with next := s.pass.next + 1 } } : Sched).consider
      hard x now)
      = ({ s with pass := { s.pass with next := s.pass.next + 1 } } : Sched).settle x sh now true
          false := by
    have none_throttled : ({ s with pass := { s.pass with next := s.pass.next + 1 } }
        : Sched).throttled x = false := by
      unfold Sched.throttled
      rw [free]
    have unknown : (({ s with pass := { s.pass with next := s.pass.next + 1 } } : Sched).knownToFail
        hard x.shape) = ({ s with pass := { s.pass with next := s.pass.next + 1 } }, false) := by
      unfold Sched.knownToFail
      rw [show ({ s with pass := { s.pass with next := s.pass.next + 1 } } : Sched).pass.failedIn
          = [] from by rw [fresh]; rfl,
        show ({ s with pass := { s.pass with next := s.pass.next + 1 } } : Sched).pass.failed
          = [] from by rw [fresh]; rfl]
      simp only [List.contains_nil, Bool.false_eq_true, ite_false, List.any_nil, ite_self]
    have may : decide (s.pass.plans < s.reserveDepth) = true := by
      rw [fresh]
      exact decide_eq_true w.inv.sound.depth
    unfold Sched.consider
    dsimp only
    rw [show ({ s with pass := { s.pass with next := s.pass.next + 1 } } : Sched).shapes.getD
        x.shape default = sh from by rw [xshape]; exact esh, open_]
    dsimp only
    rw [none_throttled]
    simp only [Bool.false_eq_true, ite_false]
    have k : (if ({ s with pass := { s.pass with next := s.pass.next + 1 } } : Sched).plain then
          (({ s with pass := { s.pass with next := s.pass.next + 1 } } : Sched), false)
        else ({ s with pass := { s.pass with next := s.pass.next + 1 } } : Sched).knownToFail hard
          x.shape)
        = ({ s with pass := { s.pass with next := s.pass.next + 1 } }, false) := by
      split
      · rfl
      · exact unknown
    rw [k]
    dsimp only
    rw [may]
  have here' : s.queue[s.pass.next]? = some x := by rw [next]; exact here
  have same_view : ({ s with pass := { s.pass with next := s.pass.next + 1 } } : Sched).view
      = s.view := rfl
  -- What is beyond the room noted has no place.
  have looked : ({ s with pass := { s.pass with next := s.pass.next + 1 } } : Sched).found sh now
      false = place s.view sh now (plus now sh.limit) := by
    show (if (false || (!s.plain && s.beyondRoom sh)) = true then none
      else place s.view sh now (plus now sh.limit)) = _
    split
    · rename_i c
      simp only [Bool.false_or, Bool.and_eq_true] at c
      exact ((fails_iff_place view ok).mp (beyondRoom_fails view room_now ok c.2)).symm
    · rfl
  cases placed : place s.view sh now (plus now sh.limit) with
  | some places =>
    refine Or.inl ?_
    have settle : (({ s with pass := { s.pass with next := s.pass.next + 1 } } : Sched).settle x sh
        now true false).2 = .started ⟨x.job, sh.part, places⟩ := by
      unfold Sched.settle
      simp only [Bool.false_and, Bool.false_eq_true, ite_false, looked, placed]
      rfl
    rw [visit_started (r := r) here' alive (by rw [asked]; exact settle)]
    exact List.mem_map.mpr ⟨_, List.mem_append_right _ (List.mem_singleton_self _), xjob⟩
  | none =>
    refine Or.inr ?_
    have cannot : Fails s.view sh now := (fails_iff_place view ok).mpr placed
    -- There is room from `u` on, so an earliest start exists and is no later.
    obtain ⟨Q0, valid0⟩ := room
    rw [← flat] at valid0
    obtain ⟨a, Q, found, le⟩ := earliest_first view ok g small valid0
    obtain ⟨ga, small_a, valid⟩ := earliest_valid view ok found
    have later : now < a := by
      rcases Nat.eq_or_lt_of_le ga with c | c
      · exact absurd (c ▸ valid) (cannot Q)
      · exact c
    have noted : (({ s with pass := { s.pass with next := s.pass.next + 1 } } : Sched).remember
        x.shape sh).view = s.view := rfl
    have settle : (({ s with pass := { s.pass with next := s.pass.next + 1 } } : Sched).settle x sh
        now true false)
        = ((({ s with pass := { s.pass with next := s.pass.next + 1 } } : Sched).remember x.shape
            sh).reserve x.job a (plus a sh.limit) Q).wait sh := by
      unfold Sched.settle
      simp only [Bool.false_and, Bool.false_eq_true, ite_false, ite_true, looked, placed]
      unfold Sched.planFor
      rw [noted, found]
    have w2 : Walking (({ s with pass := { s.pass with next := s.pass.next + 1 } } : Sched).remember
        x.shape sh) now := by
      obtain ⟨failed, eq⟩ := Sched.remember_eq
        ({ s with pass := { s.pass with next := s.pass.next + 1 } } : Sched) x.shape sh
      rw [eq]
      exact w1.irrelevant (remembered := s.remembered) rfl id rfl
    have reserved := w2.reserve x.job (show sh ∈ _ from member) (noted ▸ valid) small_a
    have keeps : Protected ((({ s with pass := { s.pass with next := s.pass.next + 1 } }
        : Sched).remember x.shape sh).reserve x.job a (plus a sh.limit) Q) sh now job a Q := by
      have base : ((({ s with pass := { s.pass with next := s.pass.next + 1 } } : Sched).remember
          x.shape sh).reserve x.job a (plus a sh.limit) Q).baseView = s.baseView := by
        unfold Sched.baseView
        exact map_foldl_modify_of_keeps Prod.fst
          (fun p n => n.reserve a (plus a sh.limit) p.2.amount)
          (fun n => (⟨n.node, n.usable, n.base⟩ : Seen)) (fun _ _ => rfl) Q s.nodes
      refine ⟨List.mem_append_right _ (List.mem_singleton.mpr (by rw [xjob])),
        ⟨small_a, base ▸ flat ▸ valid, fun p hp n' hn v gv bv => ?_⟩, ga⟩
      -- Just planned: the node gave up to the plan exactly what the reservation takes.
      change (Q.foldl (fun ns p => ns.modify p.1 (·.reserve a (plus a sh.limit) p.2.amount))
        s.nodes)[p.1]? = some n' at hn
      obtain ⟨n, hm, q⟩ := get_after_places valid.distinct
        (fun d n => n.reserve a (plus a sh.limit) d.amount) s.nodes p.1 n' hn
      have seen : s.view[p.1]? = some ⟨n.node, n.usable, n.sky⟩ := by
        unfold Sched.view
        rw [List.getElem?_map, hm]
        rfl
      have based : s.baseView[p.1]? = some ⟨n.node, n.usable, n.base⟩ := by
        unfold Sched.baseView
        rw [List.getElem?_map, hm]
        rfl
      have same : n.sky = n.base := by
        have := congrArg (fun l => l[p.1]?) flat
        rw [seen, based] at this
        exact congrArg Seen.sky (Option.some.inj this)
      rcases q with ⟨t, ht, ti, found_t, rfl⟩ | ⟨none_, rfl⟩
      rotate_left
      · exact absurd (List.find?_eq_none.mp none_ p hp) (by simp)
      have tp : t = p := eq_of_nodup_map Prod.fst valid.distinct ht hp ti
      subst tp
      obtain ⟨m, hm', _, _, free_, _⟩ := valid.each t ht
      rw [seen] at hm'
      cases hm'
      have small_v : v < FAR := Nat.lt_of_lt_of_le bv (plus_le_far _ _)
      have wf := (view.sky _ (List.mem_of_getElem? seen))
      have past : n.sky.origin ≤ v := by
        have := view.past _ (List.mem_of_getElem? seen)
        change n.sky.origin ≤ now at this
        omega
      have room_v : VLe t.2.amount (n.sky.value v) :=
        free_.trans (Sky.windowMin_le wf gv (Or.inl bv))
      show VLe (vadd ((n.sky.take a (plus a sh.limit) t.2.amount).value v) t.2.amount)
        (n.base.value v)
      rw [Sky.value_take wf small_a past, ite_eq_left (Or.inl ⟨gv, bv⟩), ← same]
      intro d
      have := room_v d
      simp only [amt_vadd, amt_vsub]
      omega
    have waited : Protected ((((({ s with pass := { s.pass with next := s.pass.next + 1 } }
        : Sched).remember x.shape sh).reserve x.job a (plus a sh.limit) Q).wait sh)).1 sh now
        job a Q := by
      obtain ⟨blocked, eq⟩ := Sched.waitingReason_eq
        ((({ s with pass := { s.pass with next := s.pass.next + 1 } } : Sched).remember x.shape
          sh).reserve x.job a (plus a sh.limit) Q) sh
      show Protected (Sched.waitingReason _ sh).1 sh now job a Q
      rw [eq]
      exact ⟨keeps.planned, keeps.reserved.memory (queue := _) (remembered := _), ga⟩
    have answer : (({ s with pass := { s.pass with next := s.pass.next + 1 } } : Sched).consider
        hard x now).2 = .waits ((((({ s with pass := { s.pass with next := s.pass.next + 1 } }
        : Sched).remember x.shape sh).reserve x.job a (plus a sh.limit) Q).waitingReason
        sh).2) := by
      rw [asked, settle]
      rfl
    obtain ⟨queue, waiting, eq⟩ := visit_waits (r := r) here' alive answer
    rw [eq]
    refine ⟨a, Q, later, le, ?_⟩
    rw [asked, settle]
    exact ⟨waited.planned, ⟨waited.reserved.early, waited.reserved.valid, waited.reserved.apart⟩, ga⟩

/-! ## One pass -/

/-- The promise after a pass at `now`: it moves only if some job is past its expected end. -/
def Sched.promise (s : Sched) (now B : Nat) : Nat :=
  if s.held.any (fun h => decide (h.ends ≤ now)) then max B (plus now 1) else B

theorem promise_le (s : Sched) (now B : Nat) : s.promise now B ≤ max B (now + 1) := by
  unfold Sched.promise plus
  split <;> omega

theorem keeps_walk (hard : Shape → Shape → Bool) (now maxStarts : Nat) :
    ∀ fuel s r, Keeps s (Sched.walk hard now maxStarts fuel s r).1 ∧
      s.pass.next ≤ (Sched.walk hard now maxStarts fuel s r).1.pass.next := by
  intro fuel
  induction fuel with
  | zero => intro s r; exact ⟨.refl s, Nat.le_refl _⟩
  | succ n ih =>
    intro s r
    by_cases c : s.pass.valid = true ∧ s.pass.next < s.queue.length ∧ r.starts.length < maxStarts
    · rw [walk_step c]
      obtain ⟨keeps, next⟩ := keeps_visit hard s now r
      obtain ⟨keeps', le⟩ := ih (s.visit hard now r).1 (s.visit hard now r).2
      exact ⟨keeps.trans keeps', by omega⟩
    · rw [walk_stops c]
      exact ⟨.refl s, Nat.le_refl _⟩

theorem Protected.walk (hard : Shape → Shape → Bool) (now maxStarts : Nat) {sh : Shape}
    {job a : Nat} {Q : Places} :
    ∀ fuel s r, Walking s now → ShapeOk s.view sh → Protected s sh now job a Q →
      Protected (Sched.walk hard now maxStarts fuel s r).1 sh now job a Q := by
  intro fuel
  induction fuel with
  | zero => intro s r _ _ h; exact h
  | succ n ih =>
    intro s r w ok h
    by_cases c : s.pass.valid = true ∧ s.pass.next < s.queue.length ∧ r.starts.length < maxStarts
    · rw [walk_step c]
      refine ih _ _ (w.visit hard r) (ok.of_nodes ?_) (h.visit w ok r)
      rw [view_nodes, view_nodes, (keeps_visit hard s now r).1.nodes]
    · rw [walk_stops c]
      exact h

/-- A walk that does not start the job leaves it at the head. -/
theorem Heads.walk (hard : Shape → Shape → Bool) (now maxStarts fuel : Nat) {s : Sched}
    (w : Walking s now) (r : Report) {k job shape : Nat} (head : Heads s k job shape) :
    job ∈ (Sched.walk hard now maxStarts fuel s r).2.starts.map (·.job) ∨
      Heads (Sched.walk hard now maxStarts fuel s r).1 k job shape := by
  obtain ⟨x, here, alive, xjob, xshape, free⟩ := head.here
  obtain ⟨keeps, _⟩ := keeps_walk hard now maxStarts fuel s r
  have fades := walk_fades hard now maxStarts fuel s r
  rcases walk_entry hard now maxStarts fuel s r w k x here alive with ⟨y, hy, key, thr⟩ | started
  rotate_left
  · exact Or.inl (xjob ▸ started)
  refine Or.inr ?_
  simp only [Entry.key, Prod.mk.injEq] at key
  generalize Sched.walk hard now maxStarts fuel s r = t at keeps fades hy ⊢
  refine ⟨⟨y, hy, key.2.2.2 ▸ alive, key.2.1.trans xjob, key.2.2.1.trans xshape,
    thr.trans free⟩, fun i hi z hz => ?_, by rw [keeps.shapes]; exact head.open_⟩
  -- What was ahead is still ahead, and still removed or blocked.
  have within : i < s.queue.length := Nat.lt_trans hi (List.getElem?_eq_some_iff.mp here).1
  have old := List.getElem?_eq_getElem within
  obtain ⟨z', hz', shape_eq, dead⟩ := fades i _ old
  rw [hz] at hz'
  cases hz'
  rcases head.ahead i hi _ old with d | blocked
  · exact Or.inl (dead d)
  · exact Or.inr (by rw [keeps.shapes, shape_eq]; exact blocked)

/-- Once a pass has walked, the head either started or waits with its reservation kept. -/
theorem after_walk (hard : Shape → Shape → Bool) (sound : HardSound hard) {s : Sched}
    {now maxStarts k job shape B a : Nat} {Q : Places} (w : Walking s now) (m : Memo s now)
    (head : Heads s k job shape) (beyond : k < s.pass.next)
    (kept : Protected s (s.shapes.getD shape default) now job a Q) (le : a ≤ B) (small : B < FAR)
    (fuel : Nat) (r : Report) :
    job ∈ (Sched.walk hard now maxStarts fuel s r).2.starts.map (·.job) ∨
      Waits (Sched.walk hard now maxStarts fuel s r).1 now job shape B := by
  obtain ⟨x, here, _, _, xshape, _⟩ := head.here
  have mem := List.mem_of_getElem? here
  have lt : shape < s.shapes.length := xshape ▸ (w.inv.sound.entries x mem).1
  obtain ⟨_, ok, _⟩ := shape_of_lt w.inv lt
  have after := w.walk hard now maxStarts fuel s r
  have memo := Memo.walk sound now maxStarts fuel s r w m
  obtain ⟨keeps, next⟩ := keeps_walk hard now maxStarts fuel s r
  have kept' := Protected.walk hard now maxStarts fuel s r w ok kept
  rcases Heads.walk hard now maxStarts fuel w r head with started | heads
  · exact Or.inl started
  refine Or.inr ?_
  generalize Sched.walk hard now maxStarts fuel s r = t at after memo keeps next kept' heads ⊢
  have same_shape : t.1.shapes.getD shape default = s.shapes.getD shape default := by
    rw [keeps.shapes]
  refine ⟨after.inv, fun _ _ => memo, ⟨k, heads, fun _ => by omega⟩, ?_, fun _ => ?_, small⟩
  · rw [same_shape]
    have ok' : ShapeOk t.1.view (s.shapes.getD shape default) := ok.of_nodes (by
      rw [view_nodes, view_nodes, keeps.nodes])
    have at_a : Room t.1 (s.shapes.getD shape default) a := ⟨Q, kept'.reserved.valid⟩
    exact at_a.later after.inv ok'.limit_pos kept'.ahead_of_now
      (by omega) (by have := after.inv.time; omega)
  · rw [same_shape]
    exact ⟨a, Q, le, kept'.planned, kept'.reserved⟩

/-! ## The promise -/

theorem Waits.weaken {s : Sched} {now job shape B B' : Nat} (w : Waits s now job shape B)
    (le : B ≤ B') (small : B' < FAR) : Waits s now job shape B' := by
  obtain ⟨_, _, ok⟩ := w.shape
  have time := w.inv.time
  have room : Room s (s.shapes.getD shape default) (max B' now) :=
    w.room.later w.inv ok.limit_pos (Nat.le_max_right _ _) (by omega) (by omega)
  refine ⟨w.inv, w.memo, w.head, room, fun v => ?_, small⟩
  obtain ⟨a, Q, c, planned, reserved⟩ := w.planned v
  exact ⟨a, Q, Nat.le_trans c le, planned, reserved⟩

/-! ## What running jobs hold, under a change -/

theorem load_sublist {a b : List Booking} (h : a.Sublist b) (i u d : Nat) :
    load a i u d ≤ load b i u d := by
  induction h with
  | slnil => exact Nat.le_refl _
  | cons x _ ih => rw [load_cons]; omega
  | cons_cons x _ ih => rw [load_cons, load_cons]; omega

theorem load_flatMap_le {α : Type} (f g : α → List Booking) (l : List α) (i u d : Nat)
    (h : ∀ x ∈ l, load (f x) i u d ≤ load (g x) i u d) :
    load (l.flatMap f) i u d ≤ load (l.flatMap g) i u d := by
  induction l with
  | nil => exact Nat.le_refl _
  | cons x l ih =>
    rw [List.flatMap_cons, List.flatMap_cons, load_append, load_append]
    have := h x List.mem_cons_self
    have := ih fun y hy => h y (List.mem_cons_of_mem _ hy)
    omega

theorem load_filter_le {α : Type} (g : α → List Booking) (p : α → Bool) (l : List α)
    (i u d : Nat) : load ((l.filter p).flatMap g) i u d ≤ load (l.flatMap g) i u d := by
  induction l with
  | nil => exact Nat.le_refl _
  | cons x l ih =>
    rw [List.flatMap_cons, load_append]
    by_cases c : p x = true
    · rw [List.filter_cons_of_pos c, List.flatMap_cons, load_append]
      omega
    · rw [List.filter_cons_of_neg c]
      omega

/-- Bookings that are over cover nothing. -/
theorem load_ended (l : List (Nat × Vec)) {e v : Nat} (h : e ≤ v) (i d : Nat) :
    load (heldBookings l e) i v d = 0 := by
  unfold load
  have : (heldBookings l e).filter (fun b => b.covers i v) = [] := by
    refine List.filter_eq_nil_iff.mpr fun b hb c => ?_
    obtain ⟨p, _, rfl⟩ := List.mem_map.mp hb
    rw [Booking.covers_iff] at c
    exact absurd c.2.2 (Nat.not_lt.mpr h)
  rw [this]
  rfl

theorem load_ends_sooner (l : List (Nat × Vec)) {e e' : Nat} (g : e' ≤ e) (i u d : Nat) :
    load (heldBookings l e') i u d ≤ load (heldBookings l e) i u d := by
  induction l with
  | nil => exact Nat.le_refl _
  | cons p l ih =>
    change load (⟨p.1, 0, e', p.2⟩ :: heldBookings l e') i u d
      ≤ load (⟨p.1, 0, e, p.2⟩ :: heldBookings l e) i u d
    rw [load_cons, load_cons]
    split
    · rename_i c
      rw [Booking.covers_iff] at c
      rw [ite_eq_left ((Booking.covers_iff ⟨p.1, 0, e, p.2⟩ _ _).mpr
        ⟨c.1, c.2.1, Nat.lt_of_lt_of_le c.2.2 g⟩)]
      dsimp only
      omega
    · omega

/-- Jobs past their end that are now expected back an instant from now hold nothing from then
on, as before. -/
theorem load_moved (held : List Held) (now i v d : Nat)
    (g : (∃ h ∈ held, h.ends ≤ now) → plus now 1 ≤ v) :
    load ((held.map fun x => if x.ends ≤ now then { x with ends := plus now 1 } else x).flatMap
        fun h => heldBookings h.nodes h.ends) i v d
      ≤ load (held.flatMap fun h => heldBookings h.nodes h.ends) i v d := by
  rw [List.flatMap_map]
  refine load_flatMap_le _ _ _ _ _ _ fun x hx => ?_
  split
  · rename_i past
    show load (heldBookings x.nodes (plus now 1)) i v d ≤ _
    rw [load_ended x.nodes (g ⟨x, hx, past⟩)]
    exact Nat.zero_le _
  · exact Nat.le_refl _

/-! ## The nodes, under a change -/

theorem same_nodes {s t : Sched}
    (same : t.nodes.map (fun n => (n.node, n.usable)) = s.nodes.map fun n => (n.node, n.usable))
    (i : Nat) (n : NodeState) (hn : s.nodes[i]? = some n) :
    ∃ m : NodeState, t.nodes[i]? = some m ∧ m.node = n.node ∧
      (n.usable = true → m.usable = true) := by
  have := congrArg (fun l => l[i]?) same
  simp only [List.getElem?_map, hn, Option.map_some] at this
  obtain ⟨m, hm, e⟩ := Option.map_eq_some_iff.mp this
  simp only [Prod.mk.injEq] at e
  exact ⟨m, hm, e.1, fun u => e.2.trans u⟩

theorem Sched.setEnd_nodes (s : Sched) (job now ends : Nat) :
    (s.setEnd job now ends).nodes.map (fun n => (n.node, n.usable))
      = s.nodes.map fun n => (n.node, n.usable) := by
  unfold Sched.setEnd
  split
  · rfl
  rename_i hd _
  split
  · rfl
  exact map_foldl_modify_of_keeps Prod.fst
    (fun (p : Nat × Vec) (n : NodeState) => n.moveEnd now hd.ends ends p.2)
    (fun n : NodeState => (n.node, n.usable)) (fun _ _ => rfl) hd.nodes s.nodes

theorem Sched.beginPass_nodes (s : Sched) (now : Nat) :
    (s.beginPass now).nodes.map (fun n => (n.node, n.usable))
      = s.nodes.map fun n => (n.node, n.usable) := by
  have fold : ∀ (l : List Held) (t : Sched),
      (l.foldl (fun s h => s.setEnd h.job now (plus now 1)) t).nodes.map
          (fun n => (n.node, n.usable))
        = t.nodes.map fun n => (n.node, n.usable) := by
    intro l
    induction l with
    | nil => intro t; rfl
    | cons x l ih => intro t; rw [List.foldl_cons, ih, Sched.setEnd_nodes]
  rw [s.beginPass_eq]
  dsimp only
  rw [List.map_map]
  exact fold _ _

/-- A pass that begins anew has planned nothing: what it schedules against is what the running
jobs leave. -/
theorem Sched.beginPass_flat (s : Sched) (now : Nat) :
    (s.beginPass now).view = (s.beginPass now).baseView := by
  unfold Sched.view Sched.baseView
  rw [s.beginPass_eq]
  dsimp only
  rw [List.map_map, List.map_map]
  exact List.map_congr_left fun _ _ => rfl

/-! ## A pass that begins anew -/

/-- Compaction drops removed entries only, so the head of the queue stays the head. -/
theorem Heads.compacted {s t : Sched} {k job shape : Nat} (h : Heads s k job shape)
    (shapes : t.shapes = s.shapes) (queue : t.queue = compact s.queue) :
    ∃ k', Heads t k' job shape := by
  rcases compact_eq s.queue with e | e
  · rw [e] at queue
    refine ⟨k, ⟨queue ▸ h.here, fun i hi x hx => ?_, shapes ▸ h.open_⟩⟩
    rw [shapes]
    exact h.ahead i hi x (queue ▸ hx)
  · rw [e] at queue
    obtain ⟨x, here, alive, rest⟩ := h.here
    have lt : k < s.queue.length := (List.getElem?_eq_some_iff.mp here).1
    have whole : s.queue = s.queue.take k ++ x :: s.queue.drop (k + 1) := by
      have : s.queue[k] = x := (List.getElem?_eq_some_iff.mp here).2
      rw [← this, List.getElem_cons_drop lt, List.take_append_drop]
    have split : t.queue = (s.queue.take k).filter (!·.dead)
        ++ x :: (s.queue.drop (k + 1)).filter (!·.dead) := by
      rw [queue]
      conv => lhs; rw [whole]
      rw [List.filter_append, List.filter_cons_of_pos (by simp [alive])]
    refine ⟨((s.queue.take k).filter (!·.dead)).length,
      ⟨⟨x, ?_, alive, rest⟩, fun i hi y hy => ?_, shapes ▸ h.open_⟩⟩
    · rw [split, List.getElem?_append_right (Nat.le_refl _), Nat.sub_self]
      rfl
    · rw [split, List.getElem?_append_left hi] at hy
      obtain ⟨mem, live⟩ := List.mem_filter.mp (List.mem_of_getElem? hy)
      obtain ⟨j, hj⟩ := List.mem_iff_getElem?.mp mem
      have jk : j < k := by
        have := (List.getElem?_eq_some_iff.mp hj).1
        rw [List.length_take] at this
        omega
      rw [List.getElem?_take_of_lt jk] at hj
      rw [shapes]
      exact h.ahead j jk y hj

/-- Nothing is remembered or planned. -/
theorem Memo.nothing {s : Sched} {now : Nat} (failedIn : s.pass.failedIn = [])
    (failed : s.pass.failed = []) (starts : s.pass.starts = []) (room : Roomy s now) :
    Memo s now := by
  refine ⟨fun id hid => ?_, fun p hp => ?_, room⟩
  · rw [failedIn, failed] at hid
    rcases hid with c | c <;> cases c
  · rw [starts] at hp
    cases hp

/-- **The walk reaches the job** in a pass that has so far planned and remembered nothing:
it starts it or plans it. -/
theorem planned_here (hard : Shape → Shape → Bool) (sound : HardSound hard) {t : Sched}
    {now k job shape maxStarts u : Nat} (w : Walking t now)
    (clear : t.pass = { Pass.fresh with next := k }) (flat : t.view = t.baseView)
    (noted : Roomy t now) (head : Heads t k job shape) (g : now ≤ u) (small : u < FAR)
    (room : Room t (t.shapes.getD shape default) u) (r : Report)
    (one : r.starts.length < maxStarts) (more : Nat) :
    job ∈ (Sched.walk hard now maxStarts (more + 1) t r).2.starts.map (·.job) ∨
      ∃ a, now < a ∧ a ≤ u ∧
        Waits (Sched.walk hard now maxStarts (more + 1) t r).1 now job shape a := by
  obtain ⟨x, here, _, _, _, _⟩ := head.here
  have cond : t.pass.valid = true ∧ t.pass.next < t.queue.length ∧ r.starts.length < maxStarts := by
    rw [clear]
    exact ⟨rfl, (List.getElem?_eq_some_iff.mp here).1, one⟩
  have visit := visit_head hard w clear flat head g small room noted r
  have one_step : Sched.walk hard now maxStarts 1 t r = t.visit hard now r := by
    rw [walk_step cond]
    rfl
  have heads1 := Heads.walk hard now maxStarts 1 w r head
  rw [one_step] at heads1
  obtain ⟨keeps1, next1⟩ := keeps_visit hard t now r
  have w1 := w.visit hard r
  have m0 : Memo t now :=
    Memo.nothing (by rw [clear]; rfl) (by rw [clear]; rfl) (by rw [clear]; rfl) noted
  have m1 := Memo.visit sound w m0 r
  rw [walk_step cond]
  generalize t.visit hard now r = first at visit heads1 next1 keeps1 w1 m1 ⊢
  -- Once started it stays so.
  have rest : job ∈ first.2.starts.map (·.job) →
      job ∈ (Sched.walk hard now maxStarts more first.1 first.2).2.starts.map (·.job) := by
    intro started
    obtain ⟨extra, e⟩ := walk_report hard now maxStarts more first.1 first.2
    rw [e, List.map_append]
    exact List.mem_append_left _ started
  rcases visit with started | ⟨a, Q, later, le, kept⟩
  · exact Or.inl (rest started)
  rcases heads1 with started | head1
  · exact Or.inl (rest started)
  have beyond : k < first.1.pass.next := by
    rw [next1, clear]
    exact Nat.lt_succ_self k
  have kept' : Protected first.1 (first.1.shapes.getD shape default) now job a Q := by
    rw [keeps1.shapes]
    exact kept
  rcases after_walk hard sound w1 m1 head1 beyond kept' (Nat.le_refl a)
      (Nat.lt_of_le_of_lt le small) more first.2 with started | waits
  · exact Or.inl started
  · exact Or.inr ⟨a, later, le, waits⟩

/-- **A pass that begins anew starts the job at the head or plans it.** If the running jobs
leave room for it from `u` on, it is planned for `u` at the latest, and from then on the
promise holds. -/
theorem fresh_pass (hard : Shape → Shape → Bool) (sound : HardSound hard) {s : Sched}
    {now k job shape maxStarts u : Nat} (inv : Inv s now) (head : Heads s k job shape)
    (one : 0 < maxStarts)
    (anew : (!s.pass.valid || s.held.any fun h => decide (h.ends ≤ now)) = true)
    (g : now ≤ u) (small : u < FAR) (late : (∃ x ∈ s.held, x.ends ≤ now) → plus now 1 ≤ u)
    (room : Room s (s.shapes.getD shape default) u) :
    job ∈ (s.run hard now maxStarts).2.starts.map (·.job) ∨
      ∃ a, now < a ∧ a ≤ u ∧ Waits (s.run hard now maxStarts).1 now job shape a := by
  unfold Sched.run
  dsimp only
  rw [ite_eq_left anew]
  obtain ⟨inv', fresh, over, held, queue, shapes, _, _, _⟩ := inv.beginPass
  have noted := Roomy.beginPass inv
  have nodes := s.beginPass_nodes now
  have flat := s.beginPass_flat now
  generalize s.beginPass now = t at inv' fresh over held queue shapes noted nodes flat ⊢
  obtain ⟨k', head'⟩ := head.compacted shapes queue
  have valid : t.pass.valid = true := by rw [fresh]; rfl
  have start : t.pass.next = 0 := by rw [fresh]; rfl
  obtain ⟨x, here, alive, xjob, xshape, free⟩ := head'.here
  have mem := List.mem_of_getElem? here
  have k_lt : k' < t.queue.length := (List.getElem?_eq_some_iff.mp here).1
  have lt : shape < t.shapes.length := xshape ▸ (inv'.sound.entries x mem).1
  obtain ⟨_, ok, _⟩ := shape_of_lt inv' lt
  have same_shape : t.shapes.getD shape default = s.shapes.getD shape default := by rw [shapes]
  -- From `u` on the running jobs of the new state hold no more than before.
  have room' : Room t (t.shapes.getD shape default) u := by
    rw [same_shape]
    refine room.mono inv inv' (same_nodes nodes) (same_shape ▸ ok.limit_pos) g small
      fun i v d a _ => ?_
    unfold Sched.running
    rw [held]
    exact load_moved s.held now i v d fun past => Nat.le_trans (late past) a
  -- Everything ahead is removed or blocked, so the walk gets to the job without starting.
  obtain ⟨queue', waiting, skipped, keys, after⟩ :=
    walk_skips hard now maxStarts k' t ⟨[], []⟩ valid one (by omega)
      (fun i _ b y hy => head'.ahead i (by omega) y hy)
  have fuel : t.queue.length - t.pass.next = k' + (t.queue.length - k' - 1 + 1) := by omega
  rw [fuel, walk_add, skipped]
  dsimp only
  generalize t.queue.length - k' - 1 = more
  have w : Walking t now := ⟨inv', inv'.plans valid, over⟩
  have w0 : Walking { t with queue := queue', pass := { t.pass with next := t.pass.next + k' } }
      now := w.irrelevant (remembered := t.remembered) keys id rfl
  have length : queue'.length = t.queue.length := by
    have := congrArg List.length keys
    simpa using this
  have here0 : queue'[k']? = some x := (after k' (by omega)).trans here
  have head0 : Heads { t with queue := queue', pass := { t.pass with next := t.pass.next + k' } }
      k' job shape := by
    refine ⟨⟨x, here0, alive, xjob, xshape, free⟩, fun i hi y hy => ?_, head'.open_⟩
    change queue'[i]? = some y at hy
    have what := congrArg (fun l => l[i]?) keys
    simp only [List.getElem?_map] at what
    rw [hy] at what
    obtain ⟨z, hz, e⟩ := Option.map_eq_some_iff.mp what.symm
    simp only [Entry.key, Prod.mk.injEq] at e
    have := head'.ahead i hi z hz
    rw [e.2.2.2, e.2.2.1] at this
    exact this
  have fresh0 : ({ t.pass with next := t.pass.next + k' } : Pass)
      = { Pass.fresh with next := k' } := by
    rw [start, fresh, Nat.zero_add]
  exact planned_here hard sound w0 fresh0 flat noted head0 g small room' ⟨[], waiting⟩ one _

/-! ## One pass -/

/-- **One pass.** A pass starts the job or keeps the promise, which then lies ahead. The
promise moves only if some job is past its expected end, and then to the next instant at
most. -/
theorem Waits.run (hard : Shape → Shape → Bool) (sound : HardSound hard) {s : Sched}
    {now job shape B maxStarts : Nat} (w : Waits s now job shape B) (one : 0 < maxStarts)
    (early : now + 1 < FAR) :
    job ∈ (s.run hard now maxStarts).2.starts.map (·.job) ∨
      now < s.promise now B ∧
        Waits (s.run hard now maxStarts).1 now job shape (s.promise now B) := by
  obtain ⟨_, _, ok⟩ := w.shape
  obtain ⟨k, head, seen⟩ := w.head
  have time := w.inv.time
  have small : s.promise now B < FAR := by
    have := promise_le s now B
    have := w.early
    omega
  have grows : B ≤ s.promise now B := by unfold Sched.promise; split <;> omega
  by_cases anew : (!s.pass.valid || s.held.any fun h => decide (h.ends ≤ now)) = true
  · -- A pass begun anew plans the job again, no later than promised.
    have room : Room s (s.shapes.getD shape default) (max (s.promise now B) now) :=
      w.room.later w.inv ok.limit_pos (Nat.le_max_right _ _) (by omega) (by omega)
    have late : (∃ x ∈ s.held, x.ends ≤ now) → plus now 1 ≤ max (s.promise now B) now := by
      intro ⟨x, hx, past⟩
      have : s.held.any (fun h => decide (h.ends ≤ now)) = true :=
        List.any_eq_true.mpr ⟨x, hx, by simpa using past⟩
      unfold Sched.promise
      rw [ite_eq_left this]
      omega
    rcases fresh_pass hard sound w.inv head one anew (Nat.le_max_right _ _) (by omega) late room
      with started | ⟨a, later, le, waits⟩
    · exact Or.inl started
    · exact Or.inr ⟨by omega, waits.weaken (by omega) small⟩
  · -- The pass goes on where it stopped, with the plan it made.
    have step : s.run hard now maxStarts
        = Sched.walk hard now maxStarts (s.queue.length - s.pass.next) s ⟨[], []⟩ := by
      unfold Sched.run
      dsimp only
      rw [ite_eq_right anew]
    simp only [Bool.or_eq_true, Bool.not_eq_eq_eq_not, Bool.not_true, List.any_eq_true,
      decide_eq_true_eq, not_or, not_exists, not_and, Bool.not_eq_false] at anew
    have over : NotOverdue s now := fun x hx => Nat.lt_of_not_le (anew.2 x hx)
    have walking : Walking s now := ⟨w.inv, w.inv.plans anew.1, over⟩
    have memo := w.memo anew.1 over.quiet
    obtain ⟨a, Q, le, planned, reserved⟩ := w.planned anew.1
    obtain ⟨x, hx, _, ends⟩ := memo.after _ planned
    have later : now < a := Nat.lt_of_lt_of_le (over x hx) ends
    have same : s.promise now B = B := by
      unfold Sched.promise
      rw [ite_eq_right]
      simp only [List.any_eq_true, decide_eq_true_eq, not_exists, not_and]
      exact anew.2
    rw [same, step]
    rcases after_walk hard sound walking memo head (seen anew.1)
        ⟨planned, reserved, by omega⟩ le w.early (s.queue.length - s.pass.next) ⟨[], []⟩
      with started | waits
    · exact Or.inl started
    · exact Or.inr ⟨by omega, waits⟩

/-- **The promise is kept.** A pass at the promised time or later, with no job past its
expected end, starts the job. -/
theorem Waits.starts (hard : Shape → Shape → Bool) (sound : HardSound hard) {s : Sched}
    {now job shape B maxStarts : Nat} (w : Waits s now job shape B) (late : B ≤ now)
    (punctual : NotOverdue s now) (one : 0 < maxStarts) (early : now + 1 < FAR) :
    job ∈ (s.run hard now maxStarts).2.starts.map (·.job) := by
  rcases w.run hard sound one early with started | ⟨ahead, _⟩
  · exact started
  have same : s.promise now B = B := by
    unfold Sched.promise
    rw [ite_eq_right]
    simp only [List.any_eq_true, decide_eq_true_eq, not_exists, not_and, Nat.not_le]
    exact punctual
  omega

/-! ## Between passes -/

/-- The promise survives a change that keeps the job at the head, makes no running job hold
more, takes no node out of service, and either voids the pass or leaves its nodes and
plans. -/
theorem Waits.changed {s t : Sched} {now job shape B : Nat} (w : Waits s now job shape B)
    (inv : Inv t now) (memo : Recalls t now)
    (shapes : t.shapes.getD shape default = s.shapes.getD shape default)
    (head : ∃ k, Heads t k job shape ∧ (t.pass.valid = true → k < t.pass.next))
    (nodes : ∀ (i : Nat) (n : NodeState), s.nodes[i]? = some n →
      ∃ m : NodeState, t.nodes[i]? = some m ∧ m.node = n.node ∧ (n.usable = true → m.usable = true))
    (less : ∀ i v d, max B now ≤ v → v < FAR → load t.running i v d ≤ load s.running i v d)
    (kept : t.pass.valid = true →
      s.pass.valid = true ∧ t.nodes = s.nodes ∧ t.pass.starts = s.pass.starts) :
    Waits t now job shape B := by
  obtain ⟨_, _, ok⟩ := w.shape
  have time := w.inv.time
  have early := w.early
  have room := w.room.mono w.inv inv nodes ok.limit_pos (Nat.le_max_right B now) (by omega) less
  refine ⟨inv, memo, head, shapes ▸ room, fun valid => ?_, w.early⟩
  obtain ⟨old, same, starts⟩ := kept valid
  obtain ⟨a, Q, le, planned, reserved⟩ := w.planned old
  have base : t.baseView = s.baseView := by unfold Sched.baseView; rw [same]
  refine ⟨a, Q, le, starts ▸ planned, ?_⟩
  rw [shapes]
  exact ⟨reserved.early, base ▸ reserved.valid, same ▸ reserved.apart⟩

/-- **Time passing** keeps the promise. -/
theorem Waits.later {s : Sched} {now now' job shape B : Nat} (w : Waits s now job shape B)
    (g : now ≤ now') (early : now' < FAR) : Waits s now' job shape B := by
  obtain ⟨_, _, ok⟩ := w.shape
  have time := w.inv.time
  have small := w.early
  refine ⟨w.inv.later g early, fun valid quiet => ?_, w.head,
    w.room.later w.inv ok.limit_pos (Nat.le_max_right B now) (by omega) (by omega), w.planned,
    w.early⟩
  have before : Quiet s now := fun x hx holds => Nat.lt_of_le_of_lt g (quiet x hx holds)
  exact (w.memo valid before).later w.inv (w.inv.plans valid) g early quiet

/-! ### A job queued behind it -/

theorem lt_insertPos {q : List Entry} (sorted : Sorted q) {k : Nat} {x : Entry}
    (here : q[k]? = some x) {r : Rank} (le : x.rank.le r = true) : k < insertPos q r := by
  induction q generalizing k with
  | nil => cases here
  | cons y q ih =>
    unfold Sorted at sorted
    have split := List.pairwise_cons.mp sorted
    have head : y.rank.le r = true := by
      cases k with
      | zero =>
        cases here
        exact le
      | succ k => exact Rank.le_trans (split.1 x (List.mem_of_getElem? here)) le
    unfold insertPos
    rw [List.takeWhile_cons_of_pos (p := fun e : Entry => e.rank.le r) head, List.length_cons]
    cases k with
    | zero => omega
    | succ k =>
      have := ih split.2 (k := k) here
      unfold insertPos at this
      omega

/-- Queueing a job that ranks behind the entry at `k` leaves the queue up to `k` as it was. -/
theorem enqueue_front (s : Sched) (job priority : Nat) (parts : List Nat) (res : Request)
    (limit : Nat) (oneClient : Bool) (throttle : Option (Nat × Nat))
    (gres nodeName : String → Option Nat) (sorted : Sorted s.queue) {k : Nat} {x : Entry}
    (here : s.queue[k]? = some x)
    (behind : ∀ p ∈ parts, x.rank.le (Rank.new (s.tierOf p) priority job) = true) :
    let t := s.enqueue job priority parts res limit oneClient throttle gres nodeName
    t.nodes = s.nodes ∧ t.pass.next = s.pass.next ∧ ∀ i ≤ k, t.queue[i]? = s.queue[i]? := by
  have go : ∀ (l : List Nat) (p : Sched × List Rank), (∀ q ∈ l, q ∈ parts) →
      p.1.nodes = s.nodes → p.1.parts = s.parts → p.1.pass.next = s.pass.next →
      Sorted p.1.queue → (∀ i ≤ k, p.1.queue[i]? = s.queue[i]?) →
      let r := l.foldl (Sched.enqueueIn job priority res limit oneClient throttle gres nodeName) p
      r.1.nodes = s.nodes ∧ r.1.pass.next = s.pass.next ∧ ∀ i ≤ k, r.1.queue[i]? = s.queue[i]? := by
    intro l
    induction l with
    | nil => intro p _ nodes _ next _ front; exact ⟨nodes, next, front⟩
    | cons part l ih =>
      intro p sub nodes partsEq next ordered front
      rw [List.foldl_cons]
      have rest : ∀ q ∈ l, q ∈ parts := fun q hq => sub q (List.mem_cons_of_mem _ hq)
      have step : ∀ q, q = Sched.enqueueIn job priority res limit oneClient throttle gres nodeName
            p part →
          q.1.nodes = s.nodes ∧ q.1.parts = s.parts ∧ q.1.pass.next = s.pass.next ∧
            Sorted q.1.queue ∧ ∀ i ≤ k, q.1.queue[i]? = s.queue[i]? := by
        intro q hq
        unfold Sched.enqueueIn at hq
        split at hq
        · subst hq
          exact ⟨nodes, partsEq, next, ordered, front⟩
        rename_i sh _
        obtain ⟨shapes, interned, _⟩ := p.1.intern_spec sh
        dsimp only at hq
        rw [interned] at hq
        dsimp only at hq
        have le : x.rank.le
            (Rank.new (((p.1.parts.getD part none).map (·.priorityTier)).getD 1) priority job)
            = true := by
          rw [partsEq]
          exact behind part (sub part List.mem_cons_self)
        have there : p.1.queue[k]? = some x := (front k (Nat.le_refl _)).trans here
        have beyond := lt_insertPos ordered there le
        generalize Rank.new (((p.1.parts.getD part none).map (·.priorityTier)).getD 1) priority job
          = rank at hq beyond
        have sorted' := sorted_insert
          (⟨rank, job, (p.1.intern sh).2, throttle.map (·.1), .none, false⟩ : Entry) ordered
        have unchanged : ∀ i ≤ k, (p.1.queue.insertIdx (insertPos p.1.queue rank)
              (⟨rank, job, (p.1.intern sh).2, throttle.map (·.1), .none, false⟩ : Entry))[i]?
            = s.queue[i]? := by
          intro i hi
          rw [List.getElem?_insertIdx_of_lt (by omega)]
          exact front i hi
        split at hq
        · subst hq
          exact ⟨nodes, partsEq, next, sorted', unchanged⟩
        · subst hq
          exact ⟨nodes, partsEq, next, sorted', unchanged⟩
      obtain ⟨a, b, c, d, e⟩ := step _ rfl
      exact ih _ rest a b c d e
  intro t
  obtain ⟨throttles, e⟩ : ∃ throttles, s.limitArray throttle = { s with throttles := throttles } := by
    unfold Sched.limitArray
    split
    · split <;> exact ⟨_, rfl⟩
    · exact ⟨s.throttles, rfl⟩
  exact go parts (s.limitArray throttle, []) (fun _ h => h) (by rw [e]) (by rw [e]) (by rw [e])
    (by rw [e]; exact sorted) (by rw [e]; intro i _; rfl)

/-- **A job queued behind it** leaves the promise. -/
theorem Waits.enqueue {s : Sched} {now job shape B : Nat} (w : Waits s now job shape B)
    (other priority : Nat) (parts : List Nat) (res : Request) (limit : Nat) (oneClient : Bool)
    (throttle : Option (Nat × Nat)) (gres nodeName : String → Option Nat)
    (input : ShapeInput s.parts res) (new : other ∉ s.heldIds)
    (unqueued : ∀ e ∈ s.queue, e.job = other → e.dead = true)
    (behind : ∀ p ∈ parts, ∀ e ∈ s.queue, e.job = job →
      e.rank.le (Rank.new (s.tierOf p) priority other) = true) :
    Waits (s.enqueue other priority parts res limit oneClient throttle gres nodeName) now job
      shape B := by
  obtain ⟨k, head, seen⟩ := w.head
  obtain ⟨x, here, alive, xjob, xshape, free⟩ := head.here
  have mem := List.mem_of_getElem? here
  obtain ⟨nodes, next, front⟩ := enqueue_front s other priority parts res limit oneClient throttle
    gres nodeName w.inv.sound.sorted here (fun p hp => behind p hp x mem xjob)
  have u := Untouched.enqueue s other priority parts res limit oneClient throttle gres nodeName
  have recalls := Recalls.enqueue w.memo other priority parts res limit oneClient throttle gres
    nodeName
  have lt : shape < s.shapes.length := xshape ▸ (w.inv.sound.entries x mem).1
  obtain ⟨extra, grown⟩ := u.shapes
  have inv := w.inv.enqueue other priority parts res limit oneClient throttle gres nodeName input
    new unqueued
  generalize s.enqueue other priority parts res limit oneClient throttle gres nodeName = t
    at nodes next front u grown recalls inv ⊢
  have shapes : t.shapes.getD shape default = s.shapes.getD shape default := by
    rw [grown, extend_getD lt]
  have heads : Heads t k job shape := by
    refine ⟨⟨x, (front k (Nat.le_refl _)).trans here, alive, xjob, xshape, free⟩,
      fun i hi z hz => ?_, by rw [shapes]; exact head.open_⟩
    rw [front i (by omega)] at hz
    have old := head.ahead i hi z hz
    have : z.shape < s.shapes.length := (w.inv.sound.entries z (List.mem_of_getElem? hz)).1
    rw [grown, extend_getD this]
    exact old
  refine w.changed inv recalls shapes ⟨k, heads, fun valid => ?_⟩
    (fun i n hn => ⟨n, nodes ▸ hn, rfl, id⟩) (fun i v d _ _ => Nat.le_of_eq ?_)
    fun valid => ⟨u.valid valid, nodes, u.starts⟩
  · rw [next]
    exact seen (u.valid valid)
  · unfold Sched.running
    rw [u.held]

/-! ### Another job dequeued -/

/-- **Dequeueing another job** leaves the promise. -/
theorem Waits.dequeue {s : Sched} {now job shape B : Nat} (w : Waits s now job shape B)
    (other : Nat) (differs : other ≠ job) : Waits (s.dequeue other).1 now job shape B := by
  have inv := w.inv.dequeue other
  have recalls := Recalls.dequeue w.memo other
  unfold Sched.dequeue at inv recalls ⊢
  cases found : s.ranks.find? (·.1 == other) with
  | none => exact w
  | some p =>
    obtain ⟨key, ranks⟩ := p
    rw [found] at inv recalls
    dsimp only at inv recalls ⊢
    obtain ⟨v, hv, e⟩ := Sched.dequeue_folds other ranks
      { s with ranks := s.ranks.filter (·.1 != other) }
    rw [e] at inv recalls ⊢
    obtain ⟨k, head, seen⟩ := w.head
    obtain ⟨x, here, alive, xjob, xshape, free⟩ := head.here
    have mem := List.mem_of_getElem? here
    have theirs : ∀ r ∈ ranks, r.job = other := by
      intro r hr
      have hp := List.mem_of_find?_eq_some found
      have : key = other := by simpa using List.find?_some found
      rw [w.inv.sound.ranks_jobs _ hp r hr, this]
    have kept : (ranks.foldl removeRank s.queue)[k]? = some x := by
      rcases foldl_removeRank_get ranks s.queue k x here with c | ⟨m, _⟩
      · exact c
      · have : x.rank.job = other := theirs _ m
        rw [(w.inv.sound.entries x mem).2, xjob] at this
        exact absurd this.symm differs
    have fades := fades_removeRanks ranks s.queue
    refine w.changed inv recalls rfl
      ⟨k, ⟨⟨x, kept, alive, xjob, xshape, free⟩, fun i hi z hz => ?_, head.open_⟩,
        fun valid => seen (hv valid)⟩
      (fun i n hn => ⟨n, hn, rfl, id⟩) (fun _ _ _ _ _ => Nat.le_refl _)
      fun valid => ⟨hv valid, rfl, rfl⟩
    have within : i < s.queue.length := Nat.lt_trans hi (List.getElem?_eq_some_iff.mp here).1
    have old := List.getElem?_eq_getElem within
    obtain ⟨z', hz', shape_eq, dead⟩ := fades i _ old
    change (ranks.foldl removeRank s.queue)[i]? = some z at hz
    rw [hz] at hz'
    cases hz'
    rcases head.ahead i hi _ old with d | blocked
    · exact Or.inl (dead d)
    · exact Or.inr (by rw [shape_eq]; exact blocked)

/-! ### Running jobs end, or end sooner -/

/-- What `free_node` leaves of what the promise depends on. -/
theorem freeNode_spec (s : Sched) (ids : s.heldIds.Nodup) (job node now : Nat) :
    let t := s.freeNode job node now
    t.queue = s.queue ∧ t.shapes = s.shapes ∧ t.pass.next = s.pass.next ∧
      t.nodes.map (fun n => (n.node, n.usable)) = s.nodes.map (fun n => (n.node, n.usable)) ∧
      (t.pass.valid = true → s.pass.valid = true ∧ t.nodes = s.nodes ∧
        t.pass.starts = s.pass.starts) ∧
      ∀ i v d, load t.running i v d ≤ load s.running i v d := by
  unfold Sched.freeNode
  cases found : s.held.find? (·.job == job) with
  | none => exact ⟨rfl, rfl, rfl, rfl, fun v => ⟨v, rfl, rfl⟩, fun _ _ _ => Nat.le_refl _⟩
  | some hd =>
    obtain ⟨A, B, eheld, ejob, noA, noB⟩ := held_split ids found
    dsimp only
    -- The record that is left holds no more than before.
    have less : ∀ i v d,
        load ((s.held.filter (·.job != job)).flatMap fun h => heldBookings h.nodes h.ends) i v d
          ≤ load s.running i v d := fun i v d => load_filter_le _ _ _ _ _ _
    have shorter : ∀ i v d,
        load ((s.held.map fun x => if x.job == job then
            { x with nodes := hd.nodes.eraseP (·.1 == node) } else x).flatMap
          fun h => heldBookings h.nodes h.ends) i v d ≤ load s.running i v d := by
      intro i v d
      have after : (s.held.map fun x => if x.job == job then
            { x with nodes := hd.nodes.eraseP (·.1 == node) } else x)
          = A ++ { hd with nodes := hd.nodes.eraseP (·.1 == node) } :: B := by
        rw [eheld]
        exact map_replace ejob noA noB rfl
      rw [after]
      unfold Sched.running
      rw [eheld]
      simp only [List.flatMap_append, List.flatMap_cons, load_append]
      have : load (heldBookings (hd.nodes.eraseP (·.1 == node)) hd.ends) i v d
          ≤ load (heldBookings hd.nodes hd.ends) i v d :=
        load_sublist (List.eraseP_sublist.map _) i v d
      omega
    cases here : hd.nodes.find? (·.1 == node) with
    | some p =>
      dsimp only
      have keeps : (s.nodes.modify node fun n => { n with base := n.base.give now hd.ends p.2 }).map
          (fun n => (n.node, n.usable)) = s.nodes.map fun n => (n.node, n.usable) :=
        map_modify_of_keeps (fun n : NodeState => (n.node, n.usable))
          (f := fun n => { n with base := n.base.give now hd.ends p.2 }) (fun _ => rfl) _ _
      split
      · exact ⟨rfl, rfl, rfl, keeps, fun c => (by cases c), less⟩
      · exact ⟨rfl, rfl, rfl, keeps, fun c => (by cases c), shorter⟩
    | none =>
      dsimp only
      split
      · exact ⟨rfl, rfl, rfl, rfl, fun v => ⟨v, rfl, rfl⟩, less⟩
      · exact ⟨rfl, rfl, rfl, rfl, fun v => ⟨v, rfl, rfl⟩, shorter⟩

theorem Heads.same {s t : Sched} {k job shape : Nat} (h : Heads s k job shape)
    (queue : t.queue = s.queue) (shapes : t.shapes = s.shapes) : Heads t k job shape := by
  refine ⟨queue ▸ h.here, fun i hi x hx => ?_, shapes ▸ h.open_⟩
  rw [shapes]
  exact h.ahead i hi x (queue ▸ hx)

/-- **A job ending on a node** keeps the promise. -/
theorem Waits.free {s : Sched} {now job shape B : Nat} (w : Waits s now job shape B)
    (other node : Nat) : Waits (s.freeNode other node now) now job shape B := by
  obtain ⟨queue, shapes, next, nodes, kept, less⟩ :=
    freeNode_spec s w.inv.sound.ids other node now
  have inv := w.inv.freeNode other node
  have recalls := Recalls.free w.memo w.inv.sound.ids other node
  obtain ⟨k, head, seen⟩ := w.head
  refine w.changed inv recalls (by rw [shapes])
    ⟨k, head.same queue shapes, fun valid => by rw [next]; exact seen (kept valid).1⟩
    (same_nodes nodes) (fun i v d _ _ => less i v d) kept

/-- **A running job given an earlier end** keeps the promise. -/
theorem Waits.setEnd {s : Sched} {now job shape B : Nat} (w : Waits s now job shape B)
    (other : Nat) {ends : Nat} (le : ends ≤ FAR)
    (sooner : ∀ x ∈ s.held, x.job = other → ends ≤ x.ends) :
    Waits (s.setEnd other now ends) now job shape B := by
  have inv := w.inv.setEnd other le
  have recalls := Recalls.setEnd w.memo other ends
  have nodes := s.setEnd_nodes other now ends
  obtain ⟨queue, shapes, _⟩ := s.setEnd_keeps other now ends
  have held := s.setEnd_held w.inv.sound.ids other now ends
  have pass : (s.setEnd other now ends).pass.next = s.pass.next ∧
      ((s.setEnd other now ends).pass.valid = true → s.pass.valid = true ∧
        (s.setEnd other now ends).nodes = s.nodes ∧
        (s.setEnd other now ends).pass.starts = s.pass.starts) := by
    unfold Sched.setEnd
    split
    · exact ⟨rfl, fun v => ⟨v, rfl, rfl⟩⟩
    split
    · exact ⟨rfl, fun v => ⟨v, rfl, rfl⟩⟩
    · exact ⟨rfl, fun c => by cases c⟩
  obtain ⟨k, head, seen⟩ := w.head
  refine w.changed inv recalls (by rw [shapes])
    ⟨k, head.same queue shapes, fun valid => by rw [pass.1]; exact seen (pass.2 valid).1⟩
    (same_nodes nodes) (fun i v d _ _ => ?_) pass.2
  unfold Sched.running
  rw [held, List.flatMap_map]
  refine load_flatMap_le _ _ _ _ _ _ fun x hx => ?_
  split
  · rename_i c
    exact load_ends_sooner x.nodes (sooner x hx (by simpa using c)) i v d
  · exact Nat.le_refl _

/-! ### Nodes and arrays -/

/-- **A node entering service** keeps the promise. -/
theorem Waits.setUsable {s : Sched} {now job shape B : Nat} (w : Waits s now job shape B)
    (node : Nat) (cores : ∀ n, s.nodes[node]? = some n → 0 < amt n.node.cap CORES) :
    Waits (s.setUsable node true) now job shape B := by
  have inv := w.inv.setUsable node true fun _ => cores
  have recalls := Recalls.setUsable w.memo node true
  have spec : (s.setUsable node true).queue = s.queue ∧
      (s.setUsable node true).shapes = s.shapes ∧ (s.setUsable node true).held = s.held ∧
      (s.setUsable node true).pass.next = s.pass.next ∧
      ((s.setUsable node true).pass.valid = true → s.pass.valid = true ∧
        (s.setUsable node true).nodes = s.nodes ∧
        (s.setUsable node true).pass.starts = s.pass.starts) ∧
      ∀ (i : Nat) (n : NodeState), s.nodes[i]? = some n →
        ∃ m : NodeState, (s.setUsable node true).nodes[i]? = some m ∧ m.node = n.node ∧
          (n.usable = true → m.usable = true) := by
    unfold Sched.setUsable
    split
    · exact ⟨rfl, rfl, rfl, rfl, fun v => ⟨v, rfl, rfl⟩, fun _ n h => ⟨n, h, rfl, id⟩⟩
    split
    · exact ⟨rfl, rfl, rfl, rfl, fun v => ⟨v, rfl, rfl⟩, fun _ n h => ⟨n, h, rfl, id⟩⟩
    refine ⟨rfl, rfl, rfl, rfl, fun c => (by cases c), fun i n h => ?_⟩
    show ∃ m : NodeState, (s.nodes.modify node fun n => { n with usable := true })[i]? = some m ∧ _
    rw [List.getElem?_modify, h]
    simp only [Option.map_eq_map, Option.map_some]
    split
    · exact ⟨_, rfl, rfl, fun _ => rfl⟩
    · exact ⟨_, rfl, rfl, id⟩
  obtain ⟨queue, shapes, held, next, kept, nodes⟩ := spec
  obtain ⟨k, head, seen⟩ := w.head
  refine w.changed inv recalls (by rw [shapes])
    ⟨k, head.same queue shapes, fun valid => by rw [next]; exact seen (kept valid).1⟩
    nodes (fun _ _ _ _ _ => Nat.le_of_eq (by unfold Sched.running; rw [held])) kept

/-- **A changed array limit** keeps the promise. -/
theorem Waits.setThrottle {s : Sched} {now job shape B : Nat} (w : Waits s now job shape B)
    (array limit : Nat) : Waits (s.setThrottle array limit) now job shape B := by
  have inv := w.inv.setThrottle array limit
  have recalls := Recalls.setThrottle w.memo array limit
  have spec : (s.setThrottle array limit).queue = s.queue ∧
      (s.setThrottle array limit).shapes = s.shapes ∧
      (s.setThrottle array limit).held = s.held ∧
      (s.setThrottle array limit).nodes = s.nodes ∧
      (s.setThrottle array limit).pass.next = s.pass.next ∧
      ((s.setThrottle array limit).pass.valid = true → s.pass.valid = true ∧
        (s.setThrottle array limit).nodes = s.nodes ∧
        (s.setThrottle array limit).pass.starts = s.pass.starts) := by
    unfold Sched.setThrottle
    split
    · exact ⟨rfl, rfl, rfl, rfl, rfl, fun c => by cases c⟩
    · exact ⟨rfl, rfl, rfl, rfl, rfl, fun v => ⟨v, rfl, rfl⟩⟩
  obtain ⟨queue, shapes, held, same, next, kept⟩ := spec
  obtain ⟨k, head, seen⟩ := w.head
  refine w.changed inv recalls (by rw [shapes])
    ⟨k, head.same queue shapes, fun valid => by rw [next]; exact seen (kept valid).1⟩
    (fun i n h => ⟨n, same ▸ h, rfl, id⟩)
    (fun _ _ _ _ _ => Nat.le_of_eq (by unfold Sched.running; rw [held])) kept

/-! ## Over any history -/

/-- What may happen while `job` waits at the head of the queue: from `(s, now)` with the
promise `B` to `(t, later)` with the promise `B'`. Passes happen only where `P` allows.

Nothing here queues a job ahead of it, takes a node out of service or gives a running job a
later end. -/
inductive Event (hard : Shape → Shape → Bool) (job : Nat) (P : Sched → Nat → Prop) :
    Sched → Nat → Nat → Sched → Nat → Nat → Prop where
  | time {s now now' B} (later : now ≤ now') (early : now' < FAR) :
      Event hard job P s now B s now' B
  | enqueue {s now B other priority parts res limit oneClient throttle gres nodeName}
      (input : ShapeInput s.parts res) (new : other ∉ s.heldIds)
      (unqueued : ∀ e ∈ s.queue, e.job = other → e.dead = true)
      (behind : ∀ p ∈ parts, ∀ e ∈ s.queue, e.job = job →
        e.rank.le (Rank.new (s.tierOf p) priority other) = true) :
      Event hard job P s now B
        (s.enqueue other priority parts res limit oneClient throttle gres nodeName) now B
  | dequeue {s now B other} (differs : other ≠ job) :
      Event hard job P s now B (s.dequeue other).1 now B
  | free {s now B other node} : Event hard job P s now B (s.freeNode other node now) now B
  | setEnd {s now B other ends} (le : ends ≤ FAR)
      (sooner : ∀ x ∈ s.held, x.job = other → ends ≤ x.ends) :
      Event hard job P s now B (s.setEnd other now ends) now B
  | setUsable {s now B node}
      (cores : ∀ n, s.nodes[node]? = some n → 0 < amt n.node.cap CORES) :
      Event hard job P s now B (s.setUsable node true) now B
  | setThrottle {s now B array limit} :
      Event hard job P s now B (s.setThrottle array limit) now B
  /-- A pass that does not start the job. -/
  | pass {s now B maxStarts} (one : 0 < maxStarts) (early : now + 1 < FAR) (allowed : P s now)
      (still : job ∉ (s.run hard now maxStarts).2.starts.map (·.job)) :
      Event hard job P s now B (s.run hard now maxStarts).1 now (s.promise now B)

/-- Any number of events. -/
inductive Events (hard : Shape → Shape → Bool) (job : Nat) (P : Sched → Nat → Prop) :
    Sched → Nat → Nat → Sched → Nat → Nat → Prop where
  | refl {s now B} : Events hard job P s now B s now B
  | step {s now B t now' B' u now'' B''} : Events hard job P s now B t now' B' →
      Event hard job P t now' B' u now'' B'' → Events hard job P s now B u now'' B''

theorem Waits.event {hard : Shape → Shape → Bool} (sound : HardSound hard) {job : Nat}
    {P : Sched → Nat → Prop} {s t : Sched} {now now' B B' shape : Nat}
    (w : Waits s now job shape B) (e : Event hard job P s now B t now' B') :
    Waits t now' job shape B' := by
  cases e with
  | time later early => exact w.later later early
  | enqueue input new unqueued behind =>
    exact w.enqueue _ _ _ _ _ _ _ _ _ input new unqueued behind
  | dequeue differs => exact w.dequeue _ differs
  | free => exact w.free _ _
  | setEnd le sooner => exact w.setEnd _ le sooner
  | setUsable cores => exact w.setUsable _ cores
  | setThrottle => exact w.setThrottle _ _
  | pass one early _ still =>
    rcases w.run hard sound one early with started | ⟨_, waits⟩
    · exact absurd started still
    · exact waits

/-- **The promise holds over any history of such events.** -/
theorem Waits.events {hard : Shape → Shape → Bool} (sound : HardSound hard) {job : Nat}
    {P : Sched → Nat → Prop} {s t : Sched} {now now' B B' shape : Nat}
    (w : Waits s now job shape B) (h : Events hard job P s now B t now' B') :
    Waits t now' job shape B' := by
  induction h with
  | refl => exact w
  | step _ e ih => exact ih.event sound e

/-- The promise moves no further than to the instant after the last event, whatever the
running jobs do. -/
theorem Events.promise_le {hard : Shape → Shape → Bool} {job : Nat} {P : Sched → Nat → Prop}
    {s t : Sched} {now now' B B' : Nat} (h : Events hard job P s now B t now' B') :
    now ≤ now' ∧ B' ≤ max B (now' + 1) := by
  induction h with
  | refl => exact ⟨Nat.le_refl _, Nat.le_max_left _ _⟩
  | step _ e ih =>
    cases e with
    | time later early => exact ⟨Nat.le_trans ih.1 later, by omega⟩
    | pass one early allowed still =>
      refine ⟨ih.1, ?_⟩
      have := Purr.promise_le
      refine Nat.le_trans (this _ _ _) ?_
      omega
    | _ => exact ih

/-- While every pass finds no job past its expected end, the promise does not move at all. -/
theorem Events.punctual {hard : Shape → Shape → Bool} {job : Nat} {s t : Sched}
    {now now' B B' : Nat} (h : Events hard job NotOverdue s now B t now' B') : B' = B := by
  induction h with
  | refl => rfl
  | step _ e ih =>
    cases e with
    | pass one early allowed still =>
      rw [← ih]
      unfold Sched.promise
      rw [ite_eq_right]
      simp only [List.any_eq_true, decide_eq_true_eq, not_exists, not_and, Nat.not_le]
      exact allowed
    | _ => exact ih

/-- **No starvation.** A job promised `B`: however much is queued behind it and whatever the
running jobs do within their expected ends, the first pass at `B` or later starts it. -/
theorem no_starvation {hard : Shape → Shape → Bool} (sound : HardSound hard) {job : Nat}
    {s t : Sched} {now now' B B' shape maxStarts : Nat} (w : Waits s now job shape B)
    (h : Events hard job NotOverdue s now B t now' B') (late : B ≤ now')
    (punctual : NotOverdue t now') (one : 0 < maxStarts) (early : now' + 1 < FAR) :
    job ∈ (t.run hard now' maxStarts).2.starts.map (·.job) := by
  have later := w.events sound h
  rw [h.punctual] at later
  exact later.starts hard sound late punctual one early

/-! ## How a promise arises, and how long the wait can be -/

/-- The machine with nothing running on it. -/
def Sched.idleView (s : Sched) (now : Nat) : View :=
  s.nodes.map fun n => ⟨n.node, n.usable, Sky.new now n.node.cap⟩

theorem load_all_ended {held : List Held} {v : Nat} (h : ∀ x ∈ held, x.ends ≤ v) (i d : Nat) :
    load (held.flatMap fun h => heldBookings h.nodes h.ends) i v d = 0 := by
  induction held with
  | nil => rfl
  | cons x held ih =>
    rw [List.flatMap_cons, load_append, load_ended x.nodes (h x List.mem_cons_self),
      ih fun y hy => h y (List.mem_cons_of_mem _ hy)]

/-- Once every running job has ended, there is room for whatever fits the empty machine. -/
theorem room_when_idle {s : Sched} {now : Nat} (inv : Inv s now) {sh : Shape} (hl : 0 < sh.limit)
    {u : Nat} (g : now ≤ u) (small : u < FAR) (ended : ∀ x ∈ s.held, x.ends ≤ u) {Q : Places}
    (fits : Valid (s.idleView now) sh u Q) : Room s sh u := by
  refine ⟨Q, { fits with each := fun p hp => ?_ }⟩
  obtain ⟨m, hm, usable, node_fits, free, cores⟩ := fits.each p hp
  unfold Sched.idleView at hm
  rw [List.getElem?_map] at hm
  obtain ⟨n, hn, rfl⟩ := Option.map_eq_some_iff.mp hm
  have get : s.baseView[p.1]? = some ⟨n.node, n.usable, n.base⟩ := by
    unfold Sched.baseView
    rw [List.getElem?_map, hn]
    rfl
  refine ⟨_, get, usable, node_fits, ?_, cores⟩
  have l := inv.base p.1 n hn
  refine Sky.le_windowMin l.wf (lt_plus small hl) fun v a b d => ?_
  have early : v < FAR := Nat.lt_of_lt_of_le b (plus_le_far _ _)
  have room := (free.trans (Sky.windowMin_le (Sky.wf_new inv.time) (Nat.le_refl u)
    (Or.inl (lt_plus small hl)))) d
  simp only [Sky.value_new] at room
  have sum := l.sum v (Nat.le_trans g a) early d
  have none_ : load s.running p.1 v d = 0 :=
    load_all_ended (fun x hx => Nat.le_trans (ended x hx) a) _ _
  show amt p.2.amount d ≤ amt (n.base.value v) d
  omega

/-! ### A pass that has planned nothing

A plan is noted in the pass and put into the skyline of its nodes at the same time, so a
pass that has noted none has put none there. -/

/-- From `s` to `t` plans are only added, and none reached a node unless one was noted. -/
structure Unplanned (s t : Sched) : Prop where
  grows : ∃ more, t.pass.starts = s.pass.starts ++ more
  clean : t.pass.starts = [] → (∀ n ∈ s.nodes, n.plan = none) → ∀ n ∈ t.nodes, n.plan = none

theorem Unplanned.same {s t : Sched} (starts : t.pass.starts = s.pass.starts)
    (nodes : t.nodes = s.nodes) : Unplanned s t :=
  ⟨⟨[], by rw [starts, List.append_nil]⟩, fun _ h => nodes ▸ h⟩

theorem Unplanned.trans {s t u : Sched} (a : Unplanned s t) (b : Unplanned t u) :
    Unplanned s u := by
  obtain ⟨x, hx⟩ := a.grows
  obtain ⟨y, hy⟩ := b.grows
  refine ⟨⟨x ++ y, by rw [hy, hx, List.append_assoc]⟩, fun none_ h => ?_⟩
  have middle : t.pass.starts = [] := by
    rw [hy] at none_
    exact (List.append_eq_nil_iff.mp none_).1
  exact b.clean none_ (a.clean middle h)

theorem unplanned_foldl (f : Demand → NodeState → NodeState)
    (keeps : ∀ d n, n.plan = none → (f d n).plan = none) (places : Places) (ns : List NodeState)
    (h : ∀ n ∈ ns, n.plan = none) :
    ∀ n ∈ places.foldl (fun ns p => ns.modify p.1 (f p.2)) ns, n.plan = none := by
  induction places generalizing ns with
  | nil => exact h
  | cons p places ih =>
    refine ih _ fun n hn => ?_
    obtain ⟨i, hi⟩ := List.mem_iff_getElem?.mp hn
    rw [List.getElem?_modify] at hi
    obtain ⟨m, hm, e⟩ := Option.map_eq_some_iff.mp hi
    have old := h m (List.mem_of_getElem? hm)
    split at e
    · exact e ▸ keeps _ _ old
    · exact e ▸ old

theorem Unplanned.wait (s : Sched) (sh : Shape) : Unplanned s (s.wait sh).1 := by
  obtain ⟨blocked, eq⟩ := s.waitingReason_eq sh
  show Unplanned s (s.waitingReason sh).1
  rw [eq]
  exact .same rfl rfl

theorem Unplanned.settle (s : Sched) (e : Entry) (sh : Shape) (now : Nat)
    (mayPlan hopeless : Bool) : Unplanned s (s.settle e sh now mayPlan hopeless).1 := by
  unfold Sched.settle
  split
  · exact (Unplanned.same (s := s) (t := { s with remembered := s.remembered + 1 }) rfl rfl).trans
      (.wait _ _)
  split
  · rename_i places _
    refine ⟨⟨[], (List.append_nil _).symm⟩, fun _ h => ?_⟩
    refine unplanned_foldl (fun d n => n.start now (plus now sh.limit) d.amount) (fun d n c => ?_)
      places s.nodes h
    show n.plan.map _ = none
    rw [c]
    rfl
  · have noted : Unplanned s (if hopeless then s else s.remember e.shape sh) := by
      split
      · exact .same rfl rfl
      · exact .same rfl rfl
    generalize (if hopeless then s else s.remember e.shape sh) = t at noted ⊢
    refine noted.trans (Unplanned.trans ?_ (.wait _ _))
    split
    rotate_left
    · exact .same rfl rfl
    unfold Sched.planFor
    split
    · refine ⟨⟨_, rfl⟩, fun none_ _ => ?_⟩
      exact absurd none_ (List.append_ne_nil_of_right_ne_nil _ (List.cons_ne_nil _ _))
    · exact .same rfl rfl

theorem Unplanned.consider (hard : Shape → Shape → Bool) (s : Sched) (e : Entry) (now : Nat) :
    Unplanned s (s.consider hard e now).1 := by
  unfold Sched.consider
  dsimp only
  split
  · exact .same rfl rfl
  split
  · exact .same rfl rfl
  obtain ⟨failedIn, known⟩ : ∃ failedIn,
      (if s.plain then (s, false) else s.knownToFail hard e.shape).1
        = { s with pass := { s.pass with failedIn := failedIn } } := by
    split
    · exact ⟨_, rfl⟩
    · exact s.knownToFail_eq hard e.shape
  rw [known]
  exact (Unplanned.same (s := s) (t := { s with pass := { s.pass with failedIn := failedIn } })
    rfl rfl).trans (.settle _ _ _ _ _ _)

theorem Unplanned.visit (hard : Shape → Shape → Bool) (s : Sched) (now : Nat) (r : Report) :
    Unplanned s (s.visit hard now r).1 := by
  unfold Sched.visit
  dsimp only
  have moved : Unplanned s { s with pass := { s.pass with next := s.pass.next + 1 } } :=
    .same rfl rfl
  split
  · exact moved
  rename_i e _
  split
  · exact moved
  have considered := moved.trans
    (Unplanned.consider hard { s with pass := { s.pass with next := s.pass.next + 1 } } e now)
  split
  · exact considered
  split
  · exact considered
  · exact considered.trans (.same rfl rfl)

theorem Unplanned.walk (hard : Shape → Shape → Bool) (now maxStarts : Nat) :
    ∀ fuel s r, Unplanned s (Sched.walk hard now maxStarts fuel s r).1 := by
  intro fuel
  induction fuel with
  | zero => intro s r; exact .same rfl rfl
  | succ n ih =>
    intro s r
    by_cases c : s.pass.valid = true ∧ s.pass.next < s.queue.length ∧ r.starts.length < maxStarts
    · rw [walk_step c]
      exact (Unplanned.visit hard s now r).trans (ih _ _)
    · rw [walk_stops c]
      exact .same rfl rfl

/-- **How a promise arises, and the bound on the wait.** A pass begins anew and looks at the
first `k` jobs. Suppose that it has then planned and remembered nothing, as when each of
them was started, blocked or removed, and that the job at position `k` is the first left.
That job is then started or planned. If it fits the empty machine, it is planned no later
than `E`, where `E` is any instant after `now` by which all running jobs, those just started
included, are expected to have ended. -/
theorem first_plan {hard : Shape → Shape → Bool} (sound : HardSound hard) {s : Sched}
    {now k job shape maxStarts E : Nat} (inv : Inv s now)
    (anew : s.pass.valid = false ∨ ∃ x ∈ s.held, x.ends ≤ now) (t : Sched)
    (ht : t = s.beginPass now) (p : Sched × Report)
    (hp : p = Sched.walk hard now maxStarts k t ⟨[], []⟩)
    (clear : p.1.pass = { Pass.fresh with next := k }) (one : p.2.starts.length < maxStarts)
    (head : Heads p.1 k job shape) (later : now < E) (small : E < FAR)
    (ended : ∀ x ∈ p.1.held, x.ends ≤ E) {Q : Places}
    (fits : Valid (p.1.idleView now) (p.1.shapes.getD shape default) E Q) :
    job ∈ (s.run hard now maxStarts).2.starts.map (·.job) ∨
      ∃ B, now < B ∧ B ≤ E ∧ Waits (s.run hard now maxStarts).1 now job shape B := by
  have begins : (!s.pass.valid || s.held.any fun h => decide (h.ends ≤ now)) = true := by
    rcases anew with v | ⟨x, hx, past⟩
    · rw [v]
      rfl
    · rw [Bool.or_eq_true]
      exact Or.inr (List.any_eq_true.mpr ⟨x, hx, by simpa using past⟩)
  have step : s.run hard now maxStarts
      = Sched.walk hard now maxStarts (t.queue.length - t.pass.next) t ⟨[], []⟩ := by
    unfold Sched.run
    dsimp only
    rw [ite_eq_left begins, ht]
  obtain ⟨inv', fresh, over, _⟩ := inv.beginPass
  have noted := Roomy.beginPass inv
  have unplanned : ∀ n ∈ (s.beginPass now).nodes, n.plan = none := by
    intro n hn
    rw [s.beginPass_eq] at hn
    obtain ⟨_, _, rfl⟩ := List.mem_map.mp hn
    rfl
  rw [← ht] at inv' fresh over noted unplanned
  have valid : t.pass.valid = true := by rw [fresh]; rfl
  have w : Walking t now := ⟨inv', inv'.plans valid, over⟩
  have m : Memo t now := Memo.fresh fresh noted
  have w0 : Walking p.1 now := hp ▸ w.walk hard now maxStarts k t _
  have m0 : Memo p.1 now := hp ▸ Memo.walk sound now maxStarts k t _ w m
  -- Nothing is planned yet, so the pass schedules against what the running jobs leave.
  have flat : p.1.view = p.1.baseView := by
    have none_ : ∀ n ∈ p.1.nodes, n.plan = none := by
      have walked := Unplanned.walk hard now maxStarts k t ⟨[], []⟩
      rw [← hp] at walked
      exact walked.clean (by rw [clear]; rfl) unplanned
    unfold Sched.view Sched.baseView
    refine List.map_congr_left fun n hn => ?_
    unfold NodeState.sky
    rw [none_ n hn]
    rfl
  obtain ⟨x, here, _, _, xshape, _⟩ := head.here
  have lt : shape < p.1.shapes.length :=
    xshape ▸ (w0.inv.sound.entries x (List.mem_of_getElem? here)).1
  obtain ⟨_, ok, _⟩ := shape_of_lt w0.inv lt
  have room : Room p.1 (p.1.shapes.getD shape default) E :=
    room_when_idle w0.inv ok.limit_pos (Nat.le_of_lt later) small ended fits
  -- The rest of the walk begins at the job.
  have length : p.1.queue.length = t.queue.length := by
    have := congrArg List.length (keeps_walk hard now maxStarts k t ⟨[], []⟩).1.queue
    rw [← hp] at this
    simpa using this
  have within : k < t.queue.length := length ▸ (List.getElem?_eq_some_iff.mp here).1
  have start : t.pass.next = 0 := by rw [fresh]; rfl
  have fuel : t.queue.length - t.pass.next = k + ((t.queue.length - k - 1) + 1) := by omega
  rw [step, fuel, walk_add, ← hp]
  exact planned_here hard sound w0 clear flat m0.room head (Nat.le_of_lt later) small room p.2
    one _

end Purr
