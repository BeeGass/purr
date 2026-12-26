import PurrProofs.Invariant

/-!
# The pass

* A pass keeps the invariant: it starts no job that does not fit and reserves nothing
  that is not free (`Walking.consider`, `Inv.run`).
* **No oversubscription.** `Step` lists what a controller does, with what it guarantees
  each time, and `Reachable` is what it can bring a scheduler to. There `Reachable.fits`
  and `Reachable.run_books` hold.

Nothing here depends on how shapes are compared (`hard`): no shortcut can make the
scheduler oversubscribe.
-/

namespace Purr

/-! ## What a pass only notes -/

theorem Sched.knownToFail_eq (hard : Shape → Shape → Bool) (s : Sched) (id : Nat) :
    ∃ failedIn, (s.knownToFail hard id).1 = { s with pass := { s.pass with failedIn := failedIn } } := by
  unfold Sched.knownToFail
  split
  · exact ⟨_, rfl⟩
  dsimp only
  split
  · exact ⟨_, rfl⟩
  split <;> exact ⟨_, rfl⟩

theorem Sched.remember_eq (s : Sched) (id : Nat) (sh : Shape) :
    ∃ failed, s.remember id sh
      = { s with pass := { s.pass with failedIn := id :: s.pass.failedIn, failed := failed } } :=
  ⟨_, rfl⟩

theorem Sched.waitingReason_eq (s : Sched) (sh : Shape) :
    ∃ blocked, (s.waitingReason sh).1
      = { s with pass := { s.pass with blockedParts := blocked } } := by
  unfold Sched.waitingReason
  split
  · exact ⟨_, rfl⟩
  split <;> exact ⟨_, rfl⟩

/-! ## In the middle of a pass -/

/-- What holds while a pass walks the queue. The pass may give itself up on the way, when it
starts a job that it had planned under another partition; its plans stay in the skylines, and
stay right, until the next pass. -/
structure Walking (s : Sched) (now : Nat) : Prop where
  inv : Inv s now
  plans : ∃ P, Planned s P now
  fresh : NotOverdue s now

theorem Walking.viewOk {s : Sched} {now : Nat} (w : Walking s now) : ViewOk s.view now :=
  w.inv.viewOfPlans w.plans

theorem Walking.irrelevant {s : Sched} {now : Nat} (w : Walking s now) {queue : List Entry}
    {pass : Pass} {remembered : Nat} (same : queue.map Entry.key = s.queue.map Entry.key)
    (valid : pass.valid = true → s.pass.valid = true) (starts : pass.starts = s.pass.starts) :
    Walking { s with queue := queue, pass := pass, remembered := remembered } now := by
  refine ⟨w.inv.irrelevant (throttles := s.throttles) same valid starts, ?_, w.fresh⟩
  obtain ⟨P, p⟩ := w.plans
  exact ⟨P, starts.trans p.starts, p.cored, p.shaped, p.ledger⟩

/-- The same for what a node schedules against, which `start` moves up only if the pass has
planned nothing there. -/
theorem Ledger.start {cap : Vec} {n : NodeState} {bs bs' : List Booking} {i now ends : Nat}
    {x : Vec} (h : Ledger cap n.sky bs i now) (early : now < FAR)
    (room : ∀ u, now ≤ u → u < ends → u < FAR → VLe x (n.sky.value u))
    (booked : ∀ u, now ≤ u → u < FAR → ∀ d,
      load bs' i u d = load bs i u d + if now ≤ u ∧ u < ends then amt x d else 0) :
    Ledger cap (n.start now ends x).sky bs' i now := by
  unfold NodeState.sky at h room
  unfold NodeState.start NodeState.sky
  cases c : n.plan with
  | none =>
    rw [c] at h room
    exact h.advancedTake early room booked
  | some p =>
    rw [c] at h room
    exact h.take early room booked

/-- From now on, `start` takes from what a node schedules against, whether or not it moved
that skyline up first. -/
theorem NodeState.value_start {n : NodeState} {now ends u : Nat} (base : n.base.WF)
    (past : n.base.origin ≤ now) (early : now < FAR) (g : now ≤ u) (x : Vec) :
    (n.start now ends x).sky.value u = (n.sky.take now ends x).value u := by
  unfold NodeState.start NodeState.sky
  cases n.plan with
  | some p => rfl
  | none =>
    simp only [Option.map_none, Option.getD_none]
    have wf := Sky.wf_advance base early
    have origin : (n.base.advance now).origin ≤ u := by
      rw [Sky.origin_advance_le base past]
      exact g
    rw [Sky.value_take wf early origin, Sky.value_take base early (Nat.le_trans past g),
      Sky.value_advance base g]

theorem heldBookings_places (places : Places) (ends : Nat) :
    heldBookings (places.map fun p => (p.1, p.2.amount)) ends = bookingsOf places 0 ends := by
  simp [heldBookings, bookingsOf, Function.comp_def]

/-- What a valid assignment says about one of its places. -/
theorem Valid.place {s : Sched} {now a : Nat} {P : List Plan} (planned : Planned s P now)
    {sh : Shape} {places : Places} (v : Valid s.view sh a places) {p : Nat × Demand}
    (hp : p ∈ places) {n : NodeState} (hn : s.nodes[p.1]? = some n) :
    0 < amt p.2.amount CORES ∧
      ∀ u, a ≤ u → u < plus a sh.limit → VLe p.2.amount (n.sky.value u) := by
  obtain ⟨m, hm, _, _, room, cores⟩ := v.each p hp
  have : m = ⟨n.node, n.usable, n.sky⟩ := by
    unfold Sched.view at hm
    rw [List.getElem?_map, hn] at hm
    exact (Option.some.inj hm).symm
  subst this
  refine ⟨cores, fun u g g' => room.trans ?_⟩
  exact Sky.windowMin_le (planned.ledger p.1 n hn).wf g (Or.inl g')

/-- The node a place is on, in the list after a fold over the places. -/
theorem get_after_places {places : Places} (distinct : (places.map Prod.fst).Nodup)
    (f : Demand → NodeState → NodeState) (nodes : List NodeState) (i : Nat) (n' : NodeState)
    (h : (places.foldl (fun ns p => ns.modify p.1 (f p.2)) nodes)[i]? = some n') :
    ∃ n, nodes[i]? = some n ∧
      ((∃ p ∈ places, p.1 = i ∧ places.find? (fun q => q.1 == i) = some p ∧ n' = f p.2 n) ∨
        (places.find? (fun q => q.1 == i) = none ∧ n' = n)) := by
  rw [foldl_modify_getElem? Prod.fst (fun p => f p.2) distinct] at h
  cases c : places.find? (fun p => p.1 == i) with
  | none =>
    rw [c] at h
    exact ⟨n', h, Or.inr ⟨rfl, rfl⟩⟩
  | some p =>
    rw [c] at h
    obtain ⟨n, hn, rfl⟩ := Option.map_eq_some_iff.mp h
    exact ⟨n, hn, Or.inl ⟨p, List.mem_of_find?_eq_some c, by simpa using List.find?_some c, rfl, rfl⟩⟩

/-- Starting a job where it fits keeps the invariant. -/
theorem Walking.start {s : Sched} {now : Nat} (w : Walking s now) (e : Entry) (he : e ∈ s.queue)
    (live : e.dead = false) {sh : Shape} (hl : 0 < sh.limit) {places : Places}
    (v : Valid s.view sh now places) : Walking (s.start e sh places now).1 now := by
  have h := w.inv
  have early := h.time
  have new : e.job ∉ s.heldIds := h.sound.unheld e he live
  have ends_le : plus now sh.limit ≤ FAR := plus_le_far _ _
  have later : now < plus now sh.limit := lt_plus early hl
  have distinct := v.distinct
  generalize eends : plus now sh.limit = ends at ends_le later
  have held : s.held.filter (·.job != e.job) = s.held :=
    List.filter_eq_self.mpr fun x hx => by
      simp only [bne_iff_ne, ne_eq]
      exact fun c => new (List.mem_map.mpr ⟨x, hx, c⟩)
  have state : ∃ throttles array, (s.start e sh places now).1 =
      { s with
        pass := { s.pass with valid := s.pass.valid && !s.pass.starts.any (·.1 == e.job) }
        nodes := places.foldl (fun ns p => ns.modify p.1 (·.start now ends p.2.amount)) s.nodes
        throttles := throttles
        held := s.held ++ [⟨e.job, ends, places.map fun p => (p.1, p.2.amount), array⟩]
        ranks := s.ranks.filter (·.1 != e.job)
        queue := (s.ranksOf e.job).foldl removeRank s.queue } := by
    refine ⟨(s.start e sh places now).1.throttles,
      (e.throttle.bind fun a => (s.throttles.find? (·.1 == a)).map fun t => (a, t.2.2)).map (·.1),
      ?_⟩
    unfold Sched.start Sched.track
    simp only [eends, held]
    rfl
  obtain ⟨throttles, array, state⟩ := state
  rw [state]
  obtain ⟨P, planned⟩ := w.plans
  -- What each place finds on its node.
  have room : ∀ p ∈ places, ∀ n, s.nodes[p.1]? = some n → 0 < amt p.2.amount CORES ∧
      (∀ u, now ≤ u → u < ends → VLe p.2.amount (n.sky.value u)) ∧
      ∀ u, now ≤ u → u < ends → u < FAR → VLe p.2.amount (n.base.value u) := by
    intro p hp n hn
    obtain ⟨cores, fits⟩ := Valid.place planned v hp hn
    rw [eends] at fits
    refine ⟨cores, fits, fun u a b c => (fits u a b).trans ?_⟩
    exact (h.base p.1 n hn).le_of_more (planned.ledger p.1 n hn) a c
  have node_of : ∀ p ∈ places, ∃ n, s.nodes[p.1]? = some n := by
    intro p hp
    obtain ⟨m, hm, _⟩ := v.each p hp
    unfold Sched.view at hm
    rw [List.getElem?_map] at hm
    obtain ⟨n, hn, _⟩ := Option.map_eq_some_iff.mp hm
    exact ⟨n, hn⟩
  have cored : ∀ b ∈ bookingsOf places 0 ends, 0 < amt b.amount CORES := by
    intro b hb
    obtain ⟨p, hp, rfl⟩ := List.mem_map.mp hb
    obtain ⟨n, hn⟩ := node_of p hp
    exact (room p hp n hn).1
  have running : ((s.held ++
        [(⟨e.job, ends, places.map fun p => (p.1, p.2.amount), array⟩ : Held)]).flatMap
      fun x : Held => heldBookings x.nodes x.ends) = s.running ++ bookingsOf places 0 ends := by
    simp [Sched.running, heldBookings_places]
  -- What the new job books on node `i`.
  have added : ∀ i u d, now ≤ u → load (bookingsOf places 0 ends) i u d
      = match places.find? (fun q => q.1 == i) with
        | some p => if now ≤ u ∧ u < ends then amt p.2.amount d else 0
        | none => 0 := by
    intro i u d g
    rw [load_bookingsOf distinct]
    cases places.find? (fun q => q.1 == i) with
    | none => rfl
    | some p => simp [g]
  have nodes_same : (places.foldl (fun ns p => ns.modify p.1 (·.start now ends p.2.amount))
      s.nodes).map (fun n => (n.node, n.usable)) = s.nodes.map fun n => (n.node, n.usable) :=
    map_foldl_modify_of_keeps Prod.fst (fun p n => n.start now ends p.2.amount) _
      (fun _ _ => rfl) places s.nodes
  obtain ⟨ok, node_same⟩ := ok_of_nodes h.sound nodes_same
  have removed := h.sound.remove e.job
    (pass := { s.pass with valid := s.pass.valid && !s.pass.starts.any (·.1 == e.job) })
  have based := removed.1.with_nodes
    (pass := { s.pass with valid := s.pass.valid && !s.pass.starts.any (·.1 == e.job) }) node_same ok
  have later_held : ∀ x ∈ s.held ++ [(⟨e.job, ends, places.map fun p => (p.1, p.2.amount), array⟩ : Held)],
      now < x.ends ∧ x.ends ≤ FAR := by
    intro x hx
    rcases List.mem_append.mp hx with c | c
    · exact ⟨w.fresh x c, h.sound.ends x c⟩
    · rw [List.mem_singleton.mp c]
      exact ⟨later, ends_le⟩
  -- The pass's skylines.
  have ledgers : ∀ i n', (places.foldl (fun ns p => ns.modify p.1 (·.start now ends p.2.amount))
        s.nodes)[i]? = some n' →
      Ledger n'.node.cap n'.sky ((s.held ++
          [(⟨e.job, ends, places.map fun p => (p.1, p.2.amount), array⟩ : Held)]).flatMap
        (fun x : Held => heldBookings x.nodes x.ends) ++ P.flatMap Plan.bookings) i now := by
    intro i n' hn
    obtain ⟨n, hm, q⟩ := get_after_places distinct
      (fun d n => n.start now ends d.amount) s.nodes i n' hn
    rw [running]
    rcases q with ⟨p, hp, pi, found, rfl⟩ | ⟨none_, rfl⟩
    · refine (planned.ledger i n hm).start early
        (fun u a b _ => (room p hp n (pi ▸ hm)).2.1 u a b) fun u g _ d => ?_
      rw [load_append, load_append, load_append, added i u d g, found]
      dsimp only
      omega
    · refine (planned.ledger i n' hm).congr fun u g _ d => ?_
      rw [load_append, load_append, load_append, added i u d g, none_]
      dsimp only
      omega
  refine ⟨⟨?sound, early, ?base, fun _ => ⟨P, planned.starts, planned.cored, planned.shaped,
    ledgers⟩⟩, ⟨P, planned.starts, planned.cored, planned.shaped, ledgers⟩,
    fun x hx => (later_held x hx).1⟩
  case sound =>
    refine { based with
      unheld := fun x hx alive c => ?_, ids := ?_, ends := fun x hx => (later_held x hx).2,
      fits := fun i n' hn d => ?_, cored := fun b hb => ?_ }
    · have := removed.2 x hx alive
      unfold Sched.heldIds at c
      rw [List.map_append] at c
      rcases List.mem_append.mp c with c | c
      · exact h.sound.unheld x this.2 alive c
      · exact this.1 (List.mem_singleton.mp c)
    · show (List.map _ _).Nodup
      rw [List.map_append]
      refine List.nodup_append.mpr ⟨h.sound.ids, List.pairwise_singleton _ _, fun a ha b hb => ?_⟩
      simp only [List.map_cons, List.map_nil, List.mem_singleton] at hb
      rw [hb]
      exact fun c => new (c ▸ ha)
    · show demandOn (List.flatMap _ _) i d ≤ _
      rw [running, demandOn_append, demandOn_places distinct]
      obtain ⟨n, hm, q⟩ := get_after_places distinct
        (fun d n => n.start now ends d.amount) s.nodes i n' hn
      rcases q with ⟨p, hp, pi, found, rfl⟩ | ⟨none_, rfl⟩
      · rw [found]
        have fits := (room p hp n (pi ▸ hm)).2.2 now (Nat.le_refl _) later early d
        have sum := (h.base i n hm).sum now (Nat.le_refl _) early d
        have all : load s.running i now d = demandOn s.running i d := by
          refine load_eq_demandOn (fun b hb _ => ?_) d
          obtain ⟨x, hx, hb⟩ := List.mem_flatMap.mp hb
          obtain ⟨q, _, rfl⟩ := List.mem_map.mp hb
          exact ⟨Nat.zero_le _, w.fresh x hx⟩
        show demandOn s.running i d + amt p.2.amount d ≤ amt n.node.cap d
        omega
      · rw [none_]
        exact h.sound.fits i n' hm d
    · change b ∈ List.flatMap _ _ at hb
      rw [running] at hb
      rcases List.mem_append.mp hb with c | c
      · exact h.sound.cored b c
      · exact cored b c
  case base =>
    intro i n' hn
    obtain ⟨n, hm, q⟩ := get_after_places distinct
      (fun d n => n.start now ends d.amount) s.nodes i n' hn
    show Ledger _ _ (List.flatMap _ _) i now
    rw [running]
    rcases q with ⟨p, hp, pi, found, rfl⟩ | ⟨none_, rfl⟩
    · refine (h.base i n hm).advancedTake early
        (fun u a b c => (room p hp n (pi ▸ hm)).2.2 u a b c) fun u g _ d => ?_
      rw [load_append, added i u d g, found]
    · refine (h.base i n' hm).congr fun u g _ d => ?_
      rw [load_append, added i u d g, none_, Nat.add_zero]

/-- Reserving what is free in the planned skylines keeps the invariant. -/
theorem Walking.reserve {s : Sched} {now : Nat} (w : Walking s now) (job : Nat) {sh : Shape}
    (member : sh ∈ s.shapes) {a : Nat} {places : Places}
    (v : Valid s.view sh a places) (ha' : a < FAR) :
    Walking (s.reserve job a (plus a sh.limit) places) now := by
  have h := w.inv
  have distinct := v.distinct
  generalize eends : plus a sh.limit = ends
  obtain ⟨P, planned⟩ := w.plans
  have added : ∀ i u d, load (bookingsOf places a ends) i u d
      = match places.find? (fun q => q.1 == i) with
        | some p => if a ≤ u ∧ u < ends then amt p.2.amount d else 0
        | none => 0 := fun i u d => load_bookingsOf distinct a ends i u d
  have nodes_same : (places.foldl (fun ns p => ns.modify p.1 (·.reserve a ends p.2.amount))
      s.nodes).map (fun n => (n.node, n.usable)) = s.nodes.map fun n => (n.node, n.usable) :=
    map_foldl_modify_of_keeps Prod.fst (fun p n => n.reserve a ends p.2.amount) _
      (fun _ _ => rfl) places s.nodes
  obtain ⟨ok, node_same⟩ := ok_of_nodes h.sound nodes_same
  have cores : ∀ q ∈ places, 0 < amt q.2.amount CORES := by
    intro q hq
    obtain ⟨m, hm, _, _, _, c⟩ := v.each q hq
    exact c
  show Walking { s with
    nodes := places.foldl (fun ns p => ns.modify p.1 (·.reserve a ends p.2.amount)) s.nodes
    pass := { s.pass with plans := s.pass.plans + 1, starts := s.pass.starts ++ [(job, a)] } } now
  have plans : ∃ P, Planned { s with
      nodes := places.foldl (fun ns p => ns.modify p.1 (·.reserve a ends p.2.amount)) s.nodes
      pass := { s.pass with plans := s.pass.plans + 1, starts := s.pass.starts ++ [(job, a)] } }
      P now := by
    refine ⟨P ++ [⟨job, a, ends, places⟩], ?_, fun p hp => ?_, fun p hp => ?_, fun i n' hn => ?_⟩
    · show s.pass.starts ++ [(job, a)] = _
      rw [planned.starts]
      simp
    · rcases List.mem_append.mp hp with c | c
      · exact planned.cored p c
      · rw [List.mem_singleton.mp c]
        exact cores
    · rcases List.mem_append.mp hp with c | c
      · exact planned.shaped p c
      · rw [List.mem_singleton.mp c]
        exact ⟨sh, member, eends.symm⟩
    obtain ⟨n, hm, q⟩ := get_after_places distinct
      (fun d n => n.reserve a ends d.amount) s.nodes i n' hn
    have booked : (P ++ [(⟨job, a, ends, places⟩ : Plan)]).flatMap Plan.bookings
        = P.flatMap Plan.bookings ++ bookingsOf places a ends := by
      simp [Plan.bookings]
    show Ledger _ _ (s.running ++ _) i now
    rw [booked, ← List.append_assoc]
    rcases q with ⟨p, hp, pi, found, rfl⟩ | ⟨none_, rfl⟩
    · have sky : (n.reserve a ends p.2.amount).sky = n.sky.take a ends p.2.amount := rfl
      rw [sky]
      have fits := (Valid.place planned v hp (pi ▸ hm)).2
      rw [eends] at fits
      refine (planned.ledger i n hm).take ha' (fun u x y _ => fits u x y) fun u _ _ d => ?_
      rw [load_append, added i u d, found]
    · refine (planned.ledger i n' hm).congr fun u _ _ d => ?_
      rw [load_append, added i u d, none_, Nat.add_zero]
  refine ⟨⟨h.sound.with_nodes node_same ok, h.time, fun i n' hn => ?_, fun _ => plans⟩,
    plans, w.fresh⟩
  · obtain ⟨n, hm, q⟩ := get_after_places distinct
      (fun d n => n.reserve a ends d.amount) s.nodes i n' hn
    rcases q with ⟨p, _, _, _, rfl⟩ | ⟨_, rfl⟩
    · exact h.base i n hm
    · exact h.base i n' hm

/-! ## One entry -/

theorem Sched.shape_member {s : Sched} {now : Nat} (h : Inv s now) {e : Entry} (he : e ∈ s.queue) :
    s.shapes.getD e.shape default ∈ s.shapes := by
  have lt := (h.sound.entries e he).1
  rw [List.getD_eq_getElem?_getD, List.getElem?_eq_getElem lt]
  exact List.getElem_mem lt

theorem Walking.wait {s : Sched} {now : Nat} (w : Walking s now) (sh : Shape) :
    Walking (s.wait sh).1 now := by
  obtain ⟨blocked, eq⟩ := s.waitingReason_eq sh
  show Walking (s.waitingReason sh).1 now
  rw [eq]
  exact w.irrelevant (remembered := s.remembered) rfl id rfl

theorem Walking.planFor {s : Sched} {now : Nat} (w : Walking s now) (job : Nat) {sh : Shape}
    (member : sh ∈ s.shapes) : Walking (s.planFor job sh now) now := by
  unfold Sched.planFor
  split
  · rename_i a places found
    have ok := (w.inv.sound.shapes sh member).1
    obtain ⟨_, g, valid⟩ := earliest_valid (w.viewOk) ok found
    exact w.reserve job member valid g
  · exact w

theorem Walking.settle {s : Sched} {now : Nat} (w : Walking s now) {e : Entry} (he : e ∈ s.queue)
    (live : e.dead = false) {sh : Shape} (member : sh ∈ s.shapes) (mayPlan hopeless : Bool) :
    Walking (s.settle e sh now mayPlan hopeless).1 now := by
  have ok := (w.inv.sound.shapes sh member).1
  unfold Sched.settle
  split
  · exact (w.irrelevant (remembered := s.remembered + 1) rfl id rfl).wait _
  split
  · rename_i places found
    have valid := place_valid w.viewOk ok (Nat.le_refl _) w.inv.time (Sched.found_some found)
    exact w.start e he live ok.limit_pos valid
  · have w2 : Walking (if hopeless then s else s.remember e.shape sh) now ∧
        (if hopeless then s else s.remember e.shape sh).shapes = s.shapes := by
      split
      · exact ⟨w, rfl⟩
      · obtain ⟨failed, eq⟩ := s.remember_eq e.shape sh
        rw [eq]
        exact ⟨w.irrelevant (remembered := s.remembered) rfl id rfl, rfl⟩
    generalize (if hopeless then s else s.remember e.shape sh) = t at w2 ⊢
    refine Walking.wait ?_ _
    split
    · exact w2.1.planFor e.job (w2.2 ▸ member)
    · exact w2.1

theorem Walking.consider (hard : Shape → Shape → Bool) {s : Sched} {now : Nat} (w : Walking s now)
    {e : Entry} (he : e ∈ s.queue) (live : e.dead = false) :
    Walking (s.consider hard e now).1 now := by
  have member := Sched.shape_member w.inv he
  unfold Sched.consider
  dsimp only
  generalize s.shapes.getD e.shape default = sh at member ⊢
  split
  · exact w
  split
  · exact w
  -- After asking whether the shape is known to fail, only the memory may differ.
  obtain ⟨failedIn, known⟩ : ∃ failedIn,
      (if s.plain then (s, false) else s.knownToFail hard e.shape).1
        = { s with pass := { s.pass with failedIn := failedIn } } := by
    split
    · exact ⟨_, rfl⟩
    · exact s.knownToFail_eq hard e.shape
  rw [known]
  have w1 : Walking { s with pass := { s.pass with failedIn := failedIn } } now :=
    w.irrelevant (remembered := s.remembered) rfl id rfl
  exact w1.settle he live member _ _

/-! ## The loop -/

theorem Walking.visit (hard : Shape → Shape → Bool) {s : Sched} {now : Nat} (w : Walking s now)
    (r : Report) : Walking (s.visit hard now r).1 now := by
  unfold Sched.visit
  dsimp only
  have w1 : Walking { s with pass := { s.pass with next := s.pass.next + 1 } } now :=
    w.irrelevant (remembered := s.remembered) rfl id rfl
  split
  · exact w1
  rename_i e found
  split
  · exact w1
  rename_i live
  have considered := w1.consider hard (e := e) (List.mem_of_getElem? found) (by simpa using live)
  split
  · exact considered
  · split
    · exact considered
    · refine considered.irrelevant (remembered := _) ?_ id rfl
      refine map_modify_of_keeps Entry.key (fun _ => ?_) _ _
      rfl

theorem Walking.walk (hard : Shape → Shape → Bool) (now maxStarts : Nat) :
    ∀ fuel s r, Walking s now → Walking (Sched.walk hard now maxStarts fuel s r).1 now := by
  intro fuel
  induction fuel with
  | zero => intro s r w; exact w
  | succ n ih =>
    intro s r w
    unfold Sched.walk
    split
    · exact ih _ _ (w.visit hard r)
    · exact w

/-- A pass keeps the invariant, begun anew or continued. -/
theorem Inv.run (hard : Shape → Shape → Bool) {s : Sched} {now : Nat} (h : Inv s now)
    (maxStarts : Nat) : Walking (s.run hard now maxStarts).1 now := by
  unfold Sched.run
  refine Walking.walk _ _ _ _ _ _ ?_
  split
  · obtain ⟨inv, fresh, over, _⟩ := h.beginPass
    exact ⟨inv, inv.plans (by rw [fresh]; rfl), over⟩
  · rename_i c
    simp only [Bool.or_eq_true, Bool.not_eq_eq_eq_not, Bool.not_true, List.any_eq_true,
      decide_eq_true_eq, not_or, not_exists, not_and, Bool.not_eq_false] at c
    exact ⟨h, h.plans c.1, fun x hx => Nat.lt_of_not_le (c.2 x hx)⟩

/-! ## Everything a controller can do -/

/-- One thing the controller does at `now`, with what it guarantees when it does it. -/
inductive Step (hard : Shape → Shape → Bool) : Sched → Nat → Sched → Nat → Prop where
  /-- Time passes. -/
  | wait {s now now'} (later : now ≤ now') (early : now' < FAR) : Step hard s now s now'
  /-- Numbers are `u32`, and a job is dequeued before it is queued anew. -/
  | enqueue {s now job priority parts res limit oneClient throttle gres nodeName}
      (input : ShapeInput s.parts res) (new : job ∉ s.heldIds)
      (unqueued : ∀ e ∈ s.queue, e.job = job → e.dead = true) :
      Step hard s now
        (s.enqueue job priority parts res limit oneClient throttle gres nodeName) now
  | dequeue {s now job} : Step hard s now (s.dequeue job).1 now
  | free {s now job node} : Step hard s now (s.freeNode job node now) now
  | setEnd {s now job ends} (le : ends ≤ FAR) : Step hard s now (s.setEnd job now ends) now
  /-- Only a configured node enters service, and it has cores. -/
  | setUsable {s now node usable}
      (cores : usable = true → ∀ n, s.nodes[node]? = some n → 0 < amt n.node.cap CORES) :
      Step hard s now (s.setUsable node usable) now
  | setThrottle {s now array limit} : Step hard s now (s.setThrottle array limit) now
  /-- After a restart, before anything is planned: the job is on a node that still has
  everything its jobs hold (`Core::is_settled`). -/
  | hold {s now job alloc ends throttle} (le : ends ≤ FAR) (stale : s.pass.valid = false)
      (new : job ∉ s.heldIds) (unqueued : ∀ e ∈ s.queue, e.job = job → e.dead = true)
      (fits : ∀ i n, s.nodes[i]? = some n → ∀ d,
        demandOn (s.running ++ s.allocBookings alloc ends) i d ≤ amt n.node.cap d)
      (cored : ∀ b ∈ s.allocBookings alloc ends, 0 < amt b.amount CORES) :
      Step hard s now (s.hold job alloc now ends throttle) now
  | run {s now maxStarts} : Step hard s now (s.run hard now maxStarts).1 now

theorem Inv.step {hard : Shape → Shape → Bool} {s s' : Sched} {now now' : Nat} (h : Inv s now)
    (st : Step hard s now s' now') : Inv s' now' := by
  cases st with
  | wait later early => exact h.later later early
  | enqueue input new unqueued => exact h.enqueue _ _ _ _ _ _ _ _ _ input new unqueued
  | dequeue => exact h.dequeue _
  | free => exact h.freeNode _ _
  | setEnd le => exact h.setEnd _ le
  | setUsable cores => exact h.setUsable _ _ cores
  | setThrottle => exact h.setThrottle _ _
  | hold le stale new unqueued fits cored =>
    exact h.hold _ _ le _ stale new unqueued fits cored
  | run => exact (h.run hard _).inv

/-- `set_grace` and `set_plain`, which the invariant does not look at. -/
theorem Inv.options {s : Sched} {now : Nat} (h : Inv s now) (grace : Nat) (plain : Bool) :
    Inv { s with grace := grace, plain := plain } now :=
  ⟨{ h.sound with }, h.time, h.base, fun v => by
    obtain ⟨P, p⟩ := h.plans v
    exact ⟨P, p.starts, p.cored, p.shaped, p.ledger⟩⟩

/-- The states a controller can reach: a new scheduler and whatever it does with it. -/
inductive Reachable (hard : Shape → Shape → Bool) : Sched → Nat → Prop where
  | new {nodes parts selectCore selectMemory depth gres now grace plain} (early : now < FAR)
      (cores : ∀ p ∈ nodes, ∀ cfg, p.1 = some cfg → p.2 = true →
        0 < amt (Node.ofConfig cfg selectCore gres).cap CORES)
      (nodup : ∀ p, some p ∈ parts → p.nodes.Nodup) :
      Reachable hard
        { Sched.new nodes parts selectCore selectMemory depth gres now with
          grace := grace, plain := plain } now
  | step {s now s' now'} : Reachable hard s now → Step hard s now s' now' → Reachable hard s' now'

theorem Reachable.inv {hard : Shape → Shape → Bool} {s : Sched} {now : Nat}
    (h : Reachable hard s now) : Inv s now := by
  induction h with
  | new early cores nodup => exact (Inv.new early cores nodup).options _ _
  | step _ st ih => exact ih.step st

/-! ## No oversubscription -/

/-- **No oversubscription, ever.** Whatever the controller has done, on every node and in
every dimension what the running jobs hold is within the capacity. -/
theorem Reachable.fits {hard : Shape → Shape → Bool} {s : Sched} {now : Nat}
    (h : Reachable hard s now) (i : Nat) (n : NodeState) (hn : s.nodes[i]? = some n) (d : Nat) :
    demandOn s.running i d ≤ amt n.node.cap d :=
  h.inv.sound.fits i n hn d

/-- **Nor at any time to come.** After a pass at `now` there are bookings `P` for the planned
jobs, each lasting its job's limit, such that on every node, in every dimension and at
every instant from `now` on what is free, what the running jobs hold and what the plans
reserve add up to the capacity exactly. -/
theorem Reachable.run_books {hard : Shape → Shape → Bool} {s : Sched} {now : Nat}
    (h : Reachable hard s now) (maxStarts : Nat) :
    let t := (s.run hard now maxStarts).1
    ∃ P : List Plan, t.pass.starts = P.map (fun p => (p.job, p.at_)) ∧
      (∀ p ∈ P, ∃ sh ∈ t.shapes, p.ends = plus p.at_ sh.limit) ∧
      ∀ i n, t.nodes[i]? = some n → ∀ u, now ≤ u → u < FAR → ∀ d,
        amt (n.sky.value u) d + load (t.running ++ P.flatMap Plan.bookings) i u d
          = amt n.node.cap d := by
  have w := h.inv.run hard maxStarts
  obtain ⟨P, p⟩ := w.plans
  exact ⟨P, p.starts, p.shaped, fun i n hn => (p.ledger i n hn).sum⟩

end Purr
