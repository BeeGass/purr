import PurrProofs.Sched

/-!
# Ledgers

A skyline records what is free. The proofs about the pass also need to know what it is
free *of*: the bookings behind it. `Ledger cap sky bs i now` says that from `now` on,
what the skyline of node `i` shows as free and what the bookings `bs` take from it add up
to the node exactly. So nothing was ever subtracted that was not there, and no saturating
subtraction ever saturated.
-/

namespace Purr

/-! ## The ends of a skyline -/

theorem valueFrom_of_ge {cur : Vec} {r : List (Nat × Vec)} {a b : Nat} (h : ∀ p ∈ r, p.1 ≤ a)
    (g : a ≤ b) : valueFrom cur r b = valueFrom cur r a := by
  induction r generalizing cur with
  | nil => rfl
  | cons p r ih =>
    simp only [valueFrom]
    rw [ite_eq_left (by have := h p (by simp); omega), ite_eq_left (h p (by simp))]
    exact ih fun q hq => h q (List.mem_cons_of_mem _ hq)

/-- Before its first segment a skyline reads as that segment. -/
theorem Sky.value_before {k : Sky} (h : k.WF) {u : Nat} (g : u ≤ k.origin) :
    k.value u = k.value k.origin := by
  rw [Sky.value, Sky.value, valueFrom_of_lt h.incr g, valueFrom_of_lt h.incr (Nat.le_refl _)]

/-- From just before `FAR` on a skyline does not change. -/
theorem Sky.value_after {k : Sky} (h : k.WF) {u : Nat} (g : FAR - 1 ≤ u) :
    k.value u = k.value (FAR - 1) :=
  valueFrom_of_ge (fun p hp => by have := (h.incr.lt_of_mem p hp).2; omega) g

theorem Sky.below_of {k : Sky} (h : k.WF) {cap : Vec}
    (g : ∀ u, k.origin ≤ u → u < FAR → VLe (k.value u) cap) : k.Below cap := by
  intro u
  have o := h.origin_lt
  by_cases a : u < k.origin
  · rw [Sky.value_before h (Nat.le_of_lt a)]
    exact g _ (Nat.le_refl _) o
  by_cases b : u < FAR
  · exact g u (by omega) b
  · rw [Sky.value_after h (by omega)]
    exact g _ (by omega) (by omega)

theorem Sky.value_advance_past {k : Sky} (h : k.WF) {now u : Nat} (g : k.origin ≤ now)
    (g' : now < FAR) (hu : u ≤ now) : (k.advance now).value u = k.value now := by
  rw [Sky.value_before (Sky.wf_advance h g') (by rw [Sky.origin_advance_le h g]; exact hu),
    Sky.origin_advance_le h g, Sky.value_advance h (Nat.le_refl _)]

/-! ## Bookings -/

/-- An amount of a node booked during `[start, ends)`. -/
structure Booking where
  node : Nat
  start : Nat
  ends : Nat
  amount : Vec
  deriving Repr, Inhabited

def Booking.covers (b : Booking) (i u : Nat) : Bool :=
  b.node == i && decide (b.start ≤ u) && decide (u < b.ends)

/-- What the bookings take of node `i` in dimension `d` at `u`. -/
def load (bs : List Booking) (i u d : Nat) : Nat :=
  ((bs.filter fun b => b.covers i u).map fun b => amt b.amount d).sum

/-- What the bookings of node `i` add up to, whenever they are. -/
def demandOn (bs : List Booking) (i d : Nat) : Nat :=
  ((bs.filter fun b => b.node == i).map fun b => amt b.amount d).sum

theorem Booking.covers_iff (b : Booking) (i u : Nat) :
    b.covers i u = true ↔ b.node = i ∧ b.start ≤ u ∧ u < b.ends := by
  simp [Booking.covers, and_assoc]

@[simp] theorem load_nil (i u d : Nat) : load [] i u d = 0 := rfl

@[simp] theorem demandOn_nil (i d : Nat) : demandOn [] i d = 0 := rfl

theorem load_cons (b : Booking) (bs : List Booking) (i u d : Nat) :
    load (b :: bs) i u d = (if b.covers i u then amt b.amount d else 0) + load bs i u d := by
  unfold load
  cases h : b.covers i u <;> simp [h]

theorem demandOn_cons (b : Booking) (bs : List Booking) (i d : Nat) :
    demandOn (b :: bs) i d = (if b.node = i then amt b.amount d else 0) + demandOn bs i d := by
  unfold demandOn
  by_cases h : b.node = i <;> simp [h]

theorem load_append (a b : List Booking) (i u d : Nat) :
    load (a ++ b) i u d = load a i u d + load b i u d := by
  simp [load]

theorem demandOn_append (a b : List Booking) (i d : Nat) :
    demandOn (a ++ b) i d = demandOn a i d + demandOn b i d := by
  simp [demandOn]

theorem load_perm {a b : List Booking} (h : a.Perm b) (i u d : Nat) : load a i u d = load b i u d :=
  List.Perm.sum_nat ((h.filter _).map _)

theorem demandOn_perm {a b : List Booking} (h : a.Perm b) (i d : Nat) :
    demandOn a i d = demandOn b i d :=
  List.Perm.sum_nat ((h.filter _).map _)

theorem load_le_demandOn (bs : List Booking) (i u d : Nat) : load bs i u d ≤ demandOn bs i d := by
  induction bs with
  | nil => simp
  | cons b bs ih =>
    rw [load_cons, demandOn_cons]
    split
    · rename_i c
      rw [ite_eq_left ((b.covers_iff i u).mp c).1]
      omega
    · omega

/-- Bookings that all cover `u` load it with everything. -/
theorem load_eq_demandOn {bs : List Booking} {i u : Nat}
    (h : ∀ b ∈ bs, b.node = i → b.start ≤ u ∧ u < b.ends) (d : Nat) :
    load bs i u d = demandOn bs i d := by
  induction bs with
  | nil => rfl
  | cons b bs ih =>
    rw [load_cons, demandOn_cons, ih fun x hx => h x (List.mem_cons_of_mem _ hx)]
    by_cases c : b.node = i
    · rw [ite_eq_left c, ite_eq_left ((b.covers_iff i u).mpr ⟨c, h b (by simp) c⟩)]
    · have : ¬ b.covers i u = true := fun e => c ((b.covers_iff i u).mp e).1
      rw [ite_eq_right c, ite_eq_right this]

/-- Every booking holds a core, so where no core is booked nothing is. -/
theorem load_zero_of_cores {bs : List Booking} {i u : Nat}
    (cored : ∀ b ∈ bs, 0 < amt b.amount CORES) (h : load bs i u CORES = 0) (d : Nat) :
    load bs i u d = 0 := by
  induction bs with
  | nil => rfl
  | cons b bs ih =>
    rw [load_cons] at h ⊢
    have := cored b (by simp)
    by_cases c : b.covers i u = true
    · rw [ite_eq_left c] at h
      omega
    · rw [ite_eq_right c] at h ⊢
      rw [ih (fun x hx => cored x (List.mem_cons_of_mem _ hx)) (by omega)]

/-- The bookings that a set of places makes for `[a, b)`. -/
def bookingsOf (P : Places) (a b : Nat) : List Booking := P.map fun p => ⟨p.1, a, b, p.2.amount⟩

/-- On one node, distinct places book what the place of that node takes. -/
theorem load_bookingsOf {P : Places} (nd : (P.map Prod.fst).Nodup) (a b i u d : Nat) :
    load (bookingsOf P a b) i u d =
      match P.find? (fun p => p.1 == i) with
      | some p => if a ≤ u ∧ u < b then amt p.2.amount d else 0
      | none => 0 := by
  induction P with
  | nil => rfl
  | cons q P ih =>
    rw [List.map_cons, List.nodup_cons] at nd
    have step := ih nd.2
    unfold bookingsOf at step ⊢
    rw [List.map_cons, load_cons, step]
    by_cases c : q.1 = i
    · have none : P.find? (fun p => p.1 == i) = none := by
        refine List.find?_eq_none.mpr fun p hp e => nd.1 ?_
        have : p.1 = i := by simpa using e
        exact List.mem_map.mpr ⟨p, hp, by rw [this, c]⟩
      rw [none, List.find?_cons_of_pos (by simp [c])]
      simp [Booking.covers, c]
    · rw [List.find?_cons_of_neg (by simp [c])]
      simp [Booking.covers, c]

theorem demandOn_bookingsOf (P : Places) (a b i d : Nat) :
    demandOn (bookingsOf P a b) i d = load (bookingsOf P 0 1) i 0 d := by
  induction P with
  | nil => rfl
  | cons q P ih =>
    unfold bookingsOf at ih ⊢
    rw [List.map_cons, List.map_cons, demandOn_cons, load_cons, ih]
    by_cases c : q.1 = i <;> simp [Booking.covers, c]

theorem demandOn_places {P : Places} (nd : (P.map Prod.fst).Nodup) (a b i d : Nat) :
    demandOn (bookingsOf P a b) i d =
      match P.find? (fun p => p.1 == i) with
      | some p => amt p.2.amount d
      | none => 0 := by
  rw [demandOn_bookingsOf, load_bookingsOf nd]
  cases P.find? (fun p => p.1 == i) <;> simp

/-! ## Changing one node at a time -/

theorem foldl_modify_getElem? {α β : Type} (key : β → Nat) (f : β → α → α) {l : List β}
    (nd : (l.map key).Nodup) (ns : List α) (i : Nat) :
    (l.foldl (fun ns p => ns.modify (key p) (f p)) ns)[i]? =
      match l.find? (fun p => key p == i) with
      | some p => ns[i]?.map (f p)
      | none => ns[i]? := by
  induction l generalizing ns with
  | nil => rfl
  | cons q l ih =>
    rw [List.map_cons, List.nodup_cons] at nd
    rw [List.foldl_cons, ih nd.2]
    by_cases c : key q = i
    · have none : l.find? (fun p => key p == i) = none := by
        refine List.find?_eq_none.mpr fun p hp e => nd.1 ?_
        have : key p = i := by simpa using e
        exact List.mem_map.mpr ⟨p, hp, by rw [this, c]⟩
      rw [none, List.find?_cons_of_pos (by simp [c])]
      simp only [List.getElem?_modify, c]
      cases ns[i]? <;> simp
    · rw [List.find?_cons_of_neg (by simp [c])]
      have : (ns.modify (key q) (f q))[i]? = ns[i]? := by
        rw [List.getElem?_modify]
        cases ns[i]? <;> simp [c]
      rw [this]

theorem map_modify_of_keeps {α γ : Type} (g : α → γ) {f : α → α} (keeps : ∀ a, g (f a) = g a)
    (ns : List α) (k : Nat) : (ns.modify k f).map g = ns.map g := by
  refine List.ext_getElem? fun i => ?_
  rw [List.getElem?_map, List.getElem?_map, List.getElem?_modify]
  cases ns[i]? with
  | none => rfl
  | some a =>
    show some (g (if k = i then f a else a)) = some (g a)
    split
    · rw [keeps]
    · rfl

theorem map_foldl_modify_of_keeps {α β γ : Type} (key : β → Nat) (f : β → α → α) (g : α → γ)
    (keeps : ∀ p a, g (f p a) = g a) (l : List β) (ns : List α) :
    (l.foldl (fun ns p => ns.modify (key p) (f p)) ns).map g = ns.map g := by
  induction l generalizing ns with
  | nil => rfl
  | cons q l ih => rw [List.foldl_cons, ih, map_modify_of_keeps g (keeps q)]

/-! ## Ledgers -/

/-- A skyline and the bookings behind it: from `now` on, what is free and what is booked
make up the node. -/
structure Ledger (cap : Vec) (sky : Sky) (bs : List Booking) (i now : Nat) : Prop where
  wf : sky.WF
  past : sky.origin ≤ now
  below : sky.Below cap
  sum : ∀ u, now ≤ u → u < FAR → ∀ d, amt (sky.value u) d + load bs i u d = amt cap d

theorem Ledger.new {cap : Vec} {i now : Nat} (early : now < FAR) :
    Ledger cap (Sky.new now cap) [] i now :=
  ⟨Sky.wf_new early, Nat.le_refl _, fun _ => VLe.refl _, fun _ _ _ _ => Nat.add_zero _⟩

theorem Ledger.later {cap : Vec} {sky : Sky} {bs : List Booking} {i now now' : Nat}
    (h : Ledger cap sky bs i now) (g : now ≤ now') : Ledger cap sky bs i now' :=
  ⟨h.wf, Nat.le_trans h.past g, h.below, fun u a b => h.sum u (Nat.le_trans g a) b⟩

theorem Ledger.congr {cap : Vec} {sky : Sky} {bs bs' : List Booking} {i now : Nat}
    (h : Ledger cap sky bs i now)
    (same : ∀ u, now ≤ u → u < FAR → ∀ d, load bs' i u d = load bs i u d) :
    Ledger cap sky bs' i now :=
  ⟨h.wf, h.past, h.below, fun u a b d => by rw [same u a b d]; exact h.sum u a b d⟩

theorem Ledger.advance {cap : Vec} {sky : Sky} {bs : List Booking} {i now now' : Nat}
    (h : Ledger cap sky bs i now) (g : now ≤ now') (early : now' < FAR) :
    Ledger cap (sky.advance now') bs i now' := by
  have past := Nat.le_trans h.past g
  refine ⟨Sky.wf_advance h.wf early, Nat.le_of_eq (Sky.origin_advance_le h.wf past), fun u => ?_,
    fun u a b d => ?_⟩
  · by_cases c : now' ≤ u
    · rw [Sky.value_advance h.wf c]
      exact h.below u
    · rw [Sky.value_advance_past h.wf past early (by omega)]
      exact h.below _
  · rw [Sky.value_advance h.wf a]
    exact h.sum u (Nat.le_trans g a) b d

/-- Taking out what is there books it. -/
theorem Ledger.take {cap : Vec} {sky : Sky} {bs bs' : List Booking} {i now a b : Nat} {x : Vec}
    (h : Ledger cap sky bs i now) (ha' : a < FAR)
    (room : ∀ u, a ≤ u → u < b → u < FAR → VLe x (sky.value u))
    (booked : ∀ u, now ≤ u → u < FAR → ∀ d,
      load bs' i u d = load bs i u d + if a ≤ u ∧ u < b then amt x d else 0) :
    Ledger cap (sky.take a b x) bs' i now := by
  have w := Sky.wf_take h.wf (b := b) ha' x
  refine ⟨w, by rw [Sky.origin_take]; exact h.past, Sky.below_of w fun u o _ => ?_,
    fun u g g' d => ?_⟩
  · rw [Sky.origin_take] at o
    rw [Sky.value_take h.wf ha' o]
    split
    · intro d
      have := h.below u d
      rw [amt_vsub]
      omega
    · exact h.below u
  · rw [Sky.value_take h.wf ha' (Nat.le_trans h.past g), booked u g g' d]
    have sum := h.sum u g g' d
    by_cases c : a ≤ u ∧ u < b
    · rw [ite_eq_left c, ite_eq_left (Or.inl c), amt_vsub]
      have := room u c.1 c.2 g' d
      omega
    · rw [ite_eq_right c, ite_eq_right (by omega)]
      omega

/-- Moving a skyline up to now and taking from it books what was taken. -/
theorem Ledger.advancedTake {cap : Vec} {sky : Sky} {bs bs' : List Booking} {i now ends : Nat}
    {x : Vec} (h : Ledger cap sky bs i now) (early : now < FAR)
    (room : ∀ u, now ≤ u → u < ends → u < FAR → VLe x (sky.value u))
    (booked : ∀ u, now ≤ u → u < FAR → ∀ d,
      load bs' i u d = load bs i u d + if now ≤ u ∧ u < ends then amt x d else 0) :
    Ledger cap ((sky.advance now).take now ends x) bs' i now :=
  (h.advance (Nat.le_refl _) early).take early
    (fun u a b c => by rw [Sky.value_advance h.wf a]; exact room u a b c) booked

/-- Giving back what was booked. -/
theorem Ledger.give {cap : Vec} {sky : Sky} {bs bs' : List Booking} {i now a b : Nat} {x : Vec}
    (h : Ledger cap sky bs i now) (ha : now ≤ a) (ha' : a < FAR)
    (booked : ∀ u, now ≤ u → u < FAR → ∀ d,
      load bs i u d = load bs' i u d + if a ≤ u ∧ u < b then amt x d else 0) :
    Ledger cap (sky.give a b x) bs' i now := by
  have w := Sky.wf_give h.wf (b := b) ha' x
  -- What is free afterwards, at an instant that has not passed.
  have after : ∀ u, now ≤ u → u < FAR → ∀ d,
      amt ((sky.give a b x).value u) d + load bs' i u d = amt cap d := by
    intro u g g' d
    rw [Sky.value_give h.wf ha' (Nat.le_trans h.past g)]
    have sum := h.sum u g g' d
    rw [booked u g g' d] at sum
    by_cases c : a ≤ u ∧ u < b
    · rw [ite_eq_left (Or.inl c), amt_vadd]
      rw [ite_eq_left c] at sum
      omega
    · rw [ite_eq_right (by omega)]
      rw [ite_eq_right c] at sum
      omega
  refine ⟨w, by rw [Sky.origin_give]; exact h.past, Sky.below_of w fun u o g' => ?_, after⟩
  rw [Sky.origin_give] at o
  by_cases g : now ≤ u
  · intro d
    have := after u g g' d
    omega
  · -- Nothing before `now` is touched.
    rw [Sky.value_give h.wf ha' o, ite_eq_right (by omega)]
    exact h.below u

/-- With all cores free a node is free altogether. -/
theorem Ledger.idle {cap : Vec} {sky : Sky} {bs : List Booking} {i now u : Nat}
    (h : Ledger cap sky bs i now) (cored : ∀ b ∈ bs, 0 < amt b.amount CORES) (g : now ≤ u)
    (g' : u < FAR) (free : amt cap CORES ≤ amt (sky.value u) CORES) : VLe cap (sky.value u) := by
  intro d
  have c := h.sum u g g' CORES
  have z := load_zero_of_cores (i := i) (u := u) cored (by omega) d
  have := h.sum u g g' d
  omega

/-- A skyline with more booked shows less. -/
theorem Ledger.le_of_more {cap : Vec} {sky sky' : Sky} {bs extra : List Booking} {i now u : Nat}
    (h : Ledger cap sky bs i now) (h' : Ledger cap sky' (bs ++ extra) i now) (g : now ≤ u)
    (g' : u < FAR) : VLe (sky'.value u) (sky.value u) := fun d => by
  have a := h.sum u g g' d
  have b := h'.sum u g g' d
  rw [load_append] at b
  omega

end Purr
