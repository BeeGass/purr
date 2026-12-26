import PurrProofs.Vec

/-!
# Free resources of one node over time

Model of `crates/core/src/sched/skyline.rs`. The Rust type keeps two arrays,
`times` and `free`; here the first segment is held apart (it always exists) and
the others are a list of (start, free) pairs. Every function below follows the
Rust function of the same name, statement by statement.

What is proven, with `value k t` for what is free at instant `t`:

* `value_take`, `value_give`: exactly the instants of the interval change, by
  exactly the amount.
* `value_merge`, `value_advance`: merging equal segments and forgetting the past
  change nothing.
* `windowMin_le`, `le_windowMin`: `windowMin` is the minimum over the window.
* `earliest_some`, `earliest_none`: `earliest` returns the first instant at which
  the window fits, over all instants and not only segment boundaries, and returns
  `none` only if there is none.
-/

namespace Purr

/-- `Time::FAR`, `i64::MAX / 4`: later than any real instant. -/
def FAR : Nat := 2305843009213693951

/-- `Time + Span`, which stops at `FAR`. -/
def plus (t len : Nat) : Nat := min (t + len) FAR

theorem plus_le_far (t len : Nat) : plus t len ≤ FAR := by unfold plus; omega

theorem lt_plus {t len : Nat} (ht : t < FAR) (hlen : 0 < len) : t < plus t len := by
  unfold plus; omega

theorem le_plus {t len : Nat} (ht : t ≤ FAR) : t ≤ plus t len := by unfold plus; omega

theorem plus_mono {s t len len' : Nat} (h : s ≤ t) (g : len ≤ len') : plus s len ≤ plus t len' := by
  unfold plus; omega

/-- `Skyline`. -/
structure Sky where
  /-- `times[0]`. -/
  origin : Nat
  /-- `free[0]`. -/
  first : Vec
  /-- The later segments: where each begins and what is free in it. -/
  rest : List (Nat × Vec)
  deriving DecidableEq, Repr, Inhabited

/-- A node with nothing planned. -/
def Sky.new (origin : Nat) (free : Vec) : Sky := ⟨origin, free, []⟩

/-- Number of segments. -/
def Sky.segments (k : Sky) : Nat := k.rest.length + 1

/-- What is free in the first segment. -/
def Sky.current (k : Sky) : Vec := k.first

/-! ## Meaning -/

/-- What is free at `t`, reading a list of segments that follows one with value `cur`. -/
def valueFrom (cur : Vec) : List (Nat × Vec) → Nat → Vec
  | [], _ => cur
  | (s, v) :: r, t => if s ≤ t then valueFrom v r t else cur

/-- What is free at `t`. Instants before the first segment read as that segment. -/
def Sky.value (k : Sky) (t : Nat) : Vec := valueFrom k.first k.rest t

/-- Where the segment containing `t` begins. -/
def startFrom (cur : Nat) : List (Nat × Vec) → Nat → Nat
  | [], _ => cur
  | (s, _) :: r, t => if s ≤ t then startFrom s r t else cur

/-- Segment starts increase strictly from `lo` and stay below `FAR`. -/
def Incr : Nat → List (Nat × Vec) → Prop
  | _, [] => True
  | lo, (s, _) :: r => lo < s ∧ s < FAR ∧ Incr s r

/-- The invariant of a skyline. -/
structure Sky.WF (k : Sky) : Prop where
  origin_lt : k.origin < FAR
  incr : Incr k.origin k.rest

theorem Sky.wf_new {origin : Nat} {free : Vec} (h : origin < FAR) : (Sky.new origin free).WF :=
  ⟨h, trivial⟩

@[simp] theorem Sky.value_new (origin : Nat) (free : Vec) (t : Nat) :
    (Sky.new origin free).value t = free := rfl

theorem Incr.weaken {lo lo' : Nat} {r : List (Nat × Vec)} (h : Incr lo r) (g : lo' ≤ lo) :
    Incr lo' r := by
  cases r with
  | nil => trivial
  | cons p r => exact ⟨by have := h.1; omega, h.2.1, h.2.2⟩

theorem Incr.lt_of_mem {lo : Nat} {r : List (Nat × Vec)} (h : Incr lo r) :
    ∀ p ∈ r, lo < p.1 ∧ p.1 < FAR := by
  induction r generalizing lo with
  | nil => simp
  | cons q r ih =>
    intro p hp
    obtain ⟨h1, h2, h3⟩ := h
    rcases List.mem_cons.mp hp with rfl | hp
    · exact ⟨h1, h2⟩
    · have := ih h3 p hp
      omega

theorem valueFrom_of_lt {cur : Vec} {lo t : Nat} {r : List (Nat × Vec)} (h : Incr lo r)
    (g : t ≤ lo) : valueFrom cur r t = cur := by
  cases r with
  | nil => rfl
  | cons p r =>
    have := h.1
    simp only [valueFrom]
    rw [ite_eq_right]
    omega

theorem le_startFrom {lo t : Nat} {r : List (Nat × Vec)} (h : Incr lo r) (g : lo ≤ t) :
    lo ≤ startFrom lo r t ∧ startFrom lo r t ≤ t := by
  induction r generalizing lo with
  | nil => exact ⟨Nat.le_refl _, g⟩
  | cons p r ih =>
    obtain ⟨h1, _, h3⟩ := h
    simp only [startFrom]
    split
    · rename_i hs
      have := ih h3 hs
      omega
    · exact ⟨Nat.le_refl _, g⟩

/-- A boundary is passed by the segment containing `t` exactly when it is passed by `t`. -/
theorem le_startFrom_iff {lo t b : Nat} {r : List (Nat × Vec)} (h : Incr lo r) (g : lo ≤ t)
    (hb : b ∈ r.map Prod.fst) : b ≤ startFrom lo r t ↔ b ≤ t := by
  induction r generalizing lo with
  | nil => simp at hb
  | cons p r ih =>
    obtain ⟨_, _, h3⟩ := h
    simp only [startFrom]
    simp only [List.map_cons, List.mem_cons] at hb
    split
    · rename_i hs
      rcases hb with rfl | hb
      · have := le_startFrom h3 hs
        omega
      · exact ih h3 hs hb
    · rename_i hs
      have : p.1 ≤ b := by
        rcases hb with rfl | hb
        · exact Nat.le_refl _
        · obtain ⟨q, hq, rfl⟩ := List.mem_map.mp hb
          have := (h3.lt_of_mem q hq).1
          omega
      omega

/-! ## Changing a skyline -/

/-- Makes `t` the start of a segment, for `t` after the first. -/
def splitRest (cur : Vec) : List (Nat × Vec) → Nat → List (Nat × Vec)
  | [], t => [(t, cur)]
  | (s, v) :: r, t =>
    if s < t then (s, v) :: splitRest v r t
    else if s = t then (s, v) :: r
    else (t, cur) :: (s, v) :: r

/-- `split`. -/
def Sky.split (k : Sky) (t : Nat) : Sky :=
  if t ≤ k.origin then k else { k with rest := splitRest k.first k.rest t }

/-- Rewrites every segment, seeing where it begins. -/
def Sky.mapSegs (k : Sky) (g : Nat → Vec → Vec) : Sky :=
  { origin := k.origin, first := g k.origin k.first, rest := k.rest.map fun p => (p.1, g p.1 p.2) }

/-- `change`: applies `f` to what is free during `[a, b)`. -/
def Sky.change (k : Sky) (a b : Nat) (f : Vec → Vec) : Sky :=
  if a ≥ b then k
  else
    let k₁ := k.split a
    let k₂ := if FAR ≤ b then k₁ else k₁.split b
    k₂.mapSegs fun s v => if a ≤ s ∧ (FAR ≤ b ∨ s < b) then f v else v

/-- The loop of `merge`: drops segments equal to the last one kept. -/
def mergeRest (cur : Vec) : List (Nat × Vec) → List (Nat × Vec)
  | [] => []
  | (s, v) :: r => if v = cur then mergeRest cur r else (s, v) :: mergeRest v r

/-- `merge`. -/
def Sky.merge (k : Sky) : Sky := { k with rest := mergeRest k.first k.rest }

/-- `take`. -/
def Sky.take (k : Sky) (a b : Nat) (amount : Vec) : Sky := k.change a b (fun v => vsub v amount)

/-- `give`. -/
def Sky.give (k : Sky) (a b : Nat) (amount : Vec) : Sky :=
  (k.change a b (fun v => vadd v amount)).merge

theorem valueFrom_splitRest {cur : Vec} {lo t u : Nat} {r : List (Nat × Vec)} (h : Incr lo r)
    (g : lo < t) : valueFrom cur (splitRest cur r t) u = valueFrom cur r u := by
  induction r generalizing lo cur with
  | nil => simp [splitRest, valueFrom]
  | cons p r ih =>
    obtain ⟨_, _, h3⟩ := h
    simp only [splitRest]
    split
    · rename_i hs
      simp only [valueFrom]
      split
      · exact ih h3 hs
      · rfl
    · split
      · rfl
      · simp only [valueFrom]
        split
        · rfl
        · rename_i h1 h2 h4
          have : ¬ p.1 ≤ u := by omega
          rw [ite_eq_right this]

theorem incr_splitRest {cur : Vec} {lo t : Nat} {r : List (Nat × Vec)} (h : Incr lo r)
    (g : lo < t) (ht : t < FAR) : Incr lo (splitRest cur r t) := by
  induction r generalizing lo cur with
  | nil => exact ⟨g, ht, trivial⟩
  | cons p r ih =>
    obtain ⟨h1, h2, h3⟩ := h
    simp only [splitRest]
    split
    · rename_i hs
      exact ⟨h1, h2, ih h3 hs⟩
    · split
      · exact ⟨h1, h2, h3⟩
      · rename_i h4 h5
        exact ⟨g, ht, by omega, h2, h3⟩

theorem mem_splitRest {cur : Vec} {t : Nat} {r : List (Nat × Vec)} {lo : Nat} (h : Incr lo r) :
    t ∈ (splitRest cur r t).map Prod.fst := by
  induction r generalizing lo cur with
  | nil => simp [splitRest]
  | cons p r ih =>
    simp only [splitRest]
    split
    · simpa using Or.inr (List.mem_map.mp (ih h.2.2))
    · split
      · rename_i h2; simp [h2]
      · simp

theorem mem_splitRest_of_mem {cur : Vec} {t b : Nat} {r : List (Nat × Vec)}
    (h : b ∈ r.map Prod.fst) : b ∈ (splitRest cur r t).map Prod.fst := by
  induction r generalizing cur with
  | nil => simp at h
  | cons p r ih =>
    simp only [splitRest]
    split
    · simp only [List.map_cons, List.mem_cons] at h ⊢
      rcases h with h | h
      · exact Or.inl h
      · exact Or.inr (ih h)
    · split
      · exact h
      · simp only [List.map_cons, List.mem_cons] at h ⊢
        exact Or.inr h

theorem Sky.origin_split (k : Sky) (t : Nat) : (k.split t).origin = k.origin := by
  unfold Sky.split; split <;> rfl

theorem Sky.first_split (k : Sky) (t : Nat) : (k.split t).first = k.first := by
  unfold Sky.split; split <;> rfl

theorem Sky.value_split {k : Sky} (h : k.WF) (t u : Nat) : (k.split t).value u = k.value u := by
  unfold Sky.split
  split
  · rfl
  · exact valueFrom_splitRest h.incr (by omega)

theorem Sky.wf_split {k : Sky} (h : k.WF) {t : Nat} (ht : t < FAR) : (k.split t).WF := by
  unfold Sky.split
  split
  · exact h
  · exact ⟨h.origin_lt, incr_splitRest h.incr (Nat.lt_of_not_le (by assumption)) ht⟩

theorem Sky.mem_split {k : Sky} (h : k.WF) {t : Nat} (g : k.origin < t) :
    t ∈ (k.split t).rest.map Prod.fst := by
  unfold Sky.split
  rw [ite_eq_right (by omega)]
  exact mem_splitRest h.incr

theorem Sky.mem_split_of_mem {k : Sky} {t b : Nat} (h : b ∈ k.rest.map Prod.fst) :
    b ∈ (k.split t).rest.map Prod.fst := by
  unfold Sky.split
  split
  · exact h
  · exact mem_splitRest_of_mem h

theorem valueFrom_map (g : Nat → Vec → Vec) (start : Nat) (cur : Vec) (r : List (Nat × Vec))
    (u : Nat) :
    valueFrom (g start cur) (r.map fun p => (p.1, g p.1 p.2)) u
      = g (startFrom start r u) (valueFrom cur r u) := by
  induction r generalizing start cur with
  | nil => rfl
  | cons p r ih =>
    simp only [List.map_cons, valueFrom, startFrom]
    split
    · exact ih p.1 p.2
    · rfl

theorem Sky.value_mapSegs (k : Sky) (g : Nat → Vec → Vec) (u : Nat) :
    (k.mapSegs g).value u = g (startFrom k.origin k.rest u) (k.value u) :=
  valueFrom_map g k.origin k.first k.rest u

theorem incr_map (g : Nat → Vec → Vec) {lo : Nat} {r : List (Nat × Vec)} (h : Incr lo r) :
    Incr lo (r.map fun p => (p.1, g p.1 p.2)) := by
  induction r generalizing lo with
  | nil => trivial
  | cons p r ih => exact ⟨h.1, h.2.1, ih h.2.2⟩

theorem Sky.wf_mapSegs {k : Sky} (h : k.WF) (g : Nat → Vec → Vec) : (k.mapSegs g).WF :=
  ⟨h.origin_lt, incr_map g h.incr⟩

theorem Sky.wf_change {k : Sky} (h : k.WF) {a b : Nat} (ha : a < FAR) (f : Vec → Vec) :
    (k.change a b f).WF := by
  unfold Sky.change
  split
  · exact h
  · simp only
    split
    · exact Sky.wf_mapSegs (Sky.wf_split h ha) _
    · exact Sky.wf_mapSegs (Sky.wf_split (Sky.wf_split h ha) (by omega)) _

theorem Sky.origin_change (k : Sky) (a b : Nat) (f : Vec → Vec) :
    (k.change a b f).origin = k.origin := by
  unfold Sky.change
  split
  · rfl
  · simp only [Sky.mapSegs]
    split <;> simp only [Sky.origin_split]

/-- A change shows exactly inside the interval. -/
theorem Sky.value_change {k : Sky} (h : k.WF) {a b u : Nat} (hab : a < b) (ha : a < FAR)
    (hu : k.origin ≤ u) (f : Vec → Vec) :
    (k.change a b f).value u
      = if a ≤ u ∧ (FAR ≤ b ∨ u < b) then f (k.value u) else k.value u := by
  unfold Sky.change
  rw [ite_eq_right (by omega)]
  simp only
  have h₁ : (k.split a).WF := Sky.wf_split h ha
  have v₁ : (k.split a).value u = k.value u := Sky.value_split h a u
  have o₁ : (k.split a).origin = k.origin := k.origin_split a
  have m₁ : k.origin < a → a ∈ (k.split a).rest.map Prod.fst := Sky.mem_split h
  -- The segments after both splits, with the two facts about their boundaries.
  have key : ∀ k₂ : Sky, k₂.WF → k₂.value u = k.value u → k₂.origin = k.origin →
      (k.origin < a → a ∈ k₂.rest.map Prod.fst) →
      (b < FAR → k.origin < b → b ∈ k₂.rest.map Prod.fst) →
      (k₂.mapSegs fun s v => if a ≤ s ∧ (FAR ≤ b ∨ s < b) then f v else v).value u
        = if a ≤ u ∧ (FAR ≤ b ∨ u < b) then f (k.value u) else k.value u := by
    intro k₂ w v o ma mb
    rw [Sky.value_mapSegs, v]
    have hs := le_startFrom (t := u) w.incr (by omega)
    have ea : a ≤ startFrom k₂.origin k₂.rest u ↔ a ≤ u := by
      by_cases c : k.origin < a
      · exact le_startFrom_iff w.incr (by omega) (ma c)
      · omega
    have eb : FAR ≤ b ∨ startFrom k₂.origin k₂.rest u < b ↔ FAR ≤ b ∨ u < b := by
      by_cases c : FAR ≤ b
      · simp [c]
      · by_cases d : k.origin < b
        · have := le_startFrom_iff w.incr (by omega : k₂.origin ≤ u) (mb (by omega) d)
          omega
        · omega
    simp only [ea, eb]
  split
  · exact key _ h₁ v₁ o₁ m₁ (by omega)
  · rename_i hb
    refine key _ (Sky.wf_split h₁ (by omega)) ?_ ?_ ?_ ?_
    · rw [Sky.value_split h₁, v₁]
    · rw [Sky.origin_split, o₁]
    · intro c
      exact Sky.mem_split_of_mem (m₁ c)
    · intro _ d
      exact Sky.mem_split h₁ (by omega)

theorem valueFrom_mergeRest {cur : Vec} {lo u : Nat} {r : List (Nat × Vec)} (h : Incr lo r) :
    valueFrom cur (mergeRest cur r) u = valueFrom cur r u := by
  induction r generalizing lo cur with
  | nil => rfl
  | cons p r ih =>
    obtain ⟨_, _, h3⟩ := h
    simp only [mergeRest]
    split
    · rename_i hv
      rw [ih h3]
      simp only [valueFrom]
      split
      · rw [hv]
      · rename_i hs
        exact valueFrom_of_lt h3 (by omega)
    · simp only [valueFrom]
      split
      · exact ih h3
      · rfl

theorem incr_mergeRest {cur : Vec} {lo : Nat} {r : List (Nat × Vec)} (h : Incr lo r) :
    Incr lo (mergeRest cur r) := by
  induction r generalizing lo cur with
  | nil => trivial
  | cons p r ih =>
    obtain ⟨h1, h2, h3⟩ := h
    simp only [mergeRest]
    split
    · exact (ih h3).weaken (by omega)
    · exact ⟨h1, h2, ih h3⟩

/-- Merging equal segments changes nothing. -/
theorem Sky.value_merge {k : Sky} (h : k.WF) (u : Nat) : k.merge.value u = k.value u :=
  valueFrom_mergeRest h.incr

theorem Sky.wf_merge {k : Sky} (h : k.WF) : k.merge.WF := ⟨h.origin_lt, incr_mergeRest h.incr⟩

theorem Sky.wf_take {k : Sky} (h : k.WF) {a b : Nat} (ha : a < FAR) (x : Vec) : (k.take a b x).WF :=
  Sky.wf_change h ha _

theorem Sky.wf_give {k : Sky} (h : k.WF) {a b : Nat} (ha : a < FAR) (x : Vec) : (k.give a b x).WF :=
  Sky.wf_merge (Sky.wf_change h ha _)

theorem Sky.origin_take (k : Sky) (a b : Nat) (x : Vec) : (k.take a b x).origin = k.origin :=
  k.origin_change a b _

theorem Sky.origin_give (k : Sky) (a b : Nat) (x : Vec) : (k.give a b x).origin = k.origin :=
  k.origin_change a b _

/-- Taking an amount out changes free resources by that amount inside the interval and not
at all outside. -/
theorem Sky.value_take {k : Sky} (h : k.WF) {a b u : Nat} (ha : a < FAR) (hu : k.origin ≤ u)
    (x : Vec) :
    (k.take a b x).value u
      = if a ≤ u ∧ u < b ∨ a < b ∧ a ≤ u ∧ FAR ≤ b then vsub (k.value u) x else k.value u := by
  by_cases hab : a < b
  · rw [Sky.take, Sky.value_change h hab ha hu]
    have : (a ≤ u ∧ (FAR ≤ b ∨ u < b)) ↔ (a ≤ u ∧ u < b ∨ a < b ∧ a ≤ u ∧ FAR ≤ b) := by omega
    simp only [this]
  · rw [Sky.take, Sky.change, ite_eq_left (by omega), ite_eq_right (by omega)]

theorem Sky.value_give {k : Sky} (h : k.WF) {a b u : Nat} (ha : a < FAR) (hu : k.origin ≤ u)
    (x : Vec) :
    (k.give a b x).value u
      = if a ≤ u ∧ u < b ∨ a < b ∧ a ≤ u ∧ FAR ≤ b then vadd (k.value u) x else k.value u := by
  rw [Sky.give, Sky.value_merge (Sky.wf_change h ha _)]
  by_cases hab : a < b
  · rw [Sky.value_change h hab ha hu]
    have : (a ≤ u ∧ (FAR ≤ b ∨ u < b)) ↔ (a ≤ u ∧ u < b ∨ a < b ∧ a ≤ u ∧ FAR ≤ b) := by omega
    simp only [this]
  · rw [Sky.change, ite_eq_left (by omega), ite_eq_right (by omega)]

/-! ## Looking at a window -/

/-- Walks to the segment containing `t`, from the segment `(s, v)` followed by `r`. -/
def seek (s : Nat) (v : Vec) : List (Nat × Vec) → Nat → Nat × Vec × List (Nat × Vec)
  | [], _ => (s, v, [])
  | (s', v') :: r, t => if s' ≤ t then seek s' v' r t else (s, v, (s', v') :: r)

/-- `advance`: forgets everything before `now`. -/
def Sky.advance (k : Sky) (now : Nat) : Sky :=
  let p := seek k.origin k.first k.rest now
  ⟨max p.1 now, p.2.1, p.2.2⟩

/-- The loop of `window_min` over the segments after the first one of the window. -/
def lowerWhile (acc : Vec) : List (Nat × Vec) → Nat → Vec
  | [], _ => acc
  | (s, v) :: r, b => if s < b then lowerWhile (vmin acc v) r b else acc

/-- `window_min`: the least free at any instant of `[a, b)`. -/
def Sky.windowMin (k : Sky) (a b : Nat) : Vec :=
  let p := seek k.origin k.first k.rest a
  lowerWhile p.2.1 p.2.2 b

/-- `next_change`: the first segment start after `t`. -/
def Sky.nextChange (k : Sky) (t : Nat) : Option Nat :=
  (k.origin :: k.rest.map Prod.fst).find? (fun s => t < s)

/-- What `seek` returns, when the segments are in order. -/
theorem seek_spec {s t : Nat} {v : Vec} {r : List (Nat × Vec)} (h : Incr s r) :
    let p := seek s v r t
    Incr p.1 p.2.2 ∧ s ≤ p.1 ∧ (s ≤ t → p.1 ≤ t) ∧ (∀ q ∈ p.2.2, t < q.1) ∧
      (∀ q ∈ p.2.2, q ∈ r) ∧ (∀ u, t ≤ u → valueFrom p.2.1 p.2.2 u = valueFrom v r u) ∧
      p.2.1 = valueFrom v r t ∧ (p.1 = s ∨ p.1 ∈ r.map Prod.fst) := by
  induction r generalizing s v with
  | nil => simp [seek, valueFrom, Incr]
  | cons q r ih =>
    obtain ⟨h1, h2, h3⟩ := h
    simp only [seek]
    split
    · rename_i hs
      have := ih (s := q.1) (v := q.2) h3
      obtain ⟨a, b, c, d, e, f, g, i⟩ := this
      refine ⟨a, by omega, fun _ => c hs, d, fun x hx => List.mem_cons_of_mem _ (e x hx), ?_, ?_, ?_⟩
      · intro u hu
        rw [f u hu]
        simp only [valueFrom]
        rw [ite_eq_left (by omega)]
      · rw [g]
        simp only [valueFrom]
        rw [ite_eq_left hs]
      · rcases i with i | i
        · exact Or.inr (by rw [i]; simp)
        · exact Or.inr (by simp only [List.map_cons]; exact List.mem_cons_of_mem _ i)
    · rename_i hs
      refine ⟨⟨h1, h2, h3⟩, Nat.le_refl _, fun c => c, ?_, fun x hx => hx, fun u _ => rfl, ?_,
        Or.inl rfl⟩
      · intro x hx
        rcases List.mem_cons.mp hx with rfl | hx
        · exact Nat.lt_of_not_le hs
        · have := (h3.lt_of_mem x hx).1
          omega
      · simp only [valueFrom]
        rw [ite_eq_right hs]

theorem Sky.value_advance {k : Sky} (h : k.WF) {now u : Nat} (g : now ≤ u) :
    (k.advance now).value u = k.value u :=
  (seek_spec (t := now) (v := k.first) h.incr).2.2.2.2.2.1 u g

theorem incr_of_above {lo lo' : Nat} {r : List (Nat × Vec)} (h : Incr lo r)
    (g : ∀ q ∈ r, lo' < q.1) : Incr lo' r := by
  cases r with
  | nil => trivial
  | cons p r => exact ⟨g p (by simp), h.2.1, h.2.2⟩

theorem Sky.wf_advance {k : Sky} (h : k.WF) {now : Nat} (g : now < FAR) : (k.advance now).WF := by
  obtain ⟨a, _, _, d, _, _, _, i⟩ := seek_spec (t := now) (v := k.first) h.incr
  have small : (seek k.origin k.first k.rest now).1 < FAR := by
    rcases i with i | i
    · rw [i]; exact h.origin_lt
    · obtain ⟨q, hq, e⟩ := List.mem_map.mp i
      rw [← e]
      exact (h.incr.lt_of_mem q hq).2
  refine ⟨?_, ?_⟩
  · show max _ now < FAR
    omega
  · refine incr_of_above a fun q hq => ?_
    show max _ now < q.1
    have := d q hq
    have := (a.lt_of_mem q hq).1
    omega

theorem Sky.origin_advance_le {k : Sky} (h : k.WF) {now : Nat} (g : k.origin ≤ now) :
    (k.advance now).origin = now := by
  obtain ⟨_, _, c, _⟩ := seek_spec (t := now) (v := k.first) h.incr
  show max _ now = now
  have := c g
  omega

theorem lowerWhile_le_acc (acc : Vec) (r : List (Nat × Vec)) (b : Nat) :
    VLe (lowerWhile acc r b) acc := by
  induction r generalizing acc with
  | nil => exact VLe.refl _
  | cons p r ih =>
    simp only [lowerWhile]
    split
    · exact (ih _).trans (vmin_le_left _ _)
    · exact VLe.refl _

theorem lowerWhile_le_value {acc cur : Vec} {lo b u : Nat} {r : List (Nat × Vec)} (h : Incr lo r)
    (g : VLe acc cur) (hu : u < b ∨ FAR ≤ b) : VLe (lowerWhile acc r b) (valueFrom cur r u) := by
  induction r generalizing acc cur lo with
  | nil => exact g
  | cons p r ih =>
    obtain ⟨_, h2, h3⟩ := h
    simp only [valueFrom]
    split
    · rename_i hs
      simp only [lowerWhile]
      rw [ite_eq_left (by omega)]
      exact ih h3 (vmin_le_right _ _)
    · exact (lowerWhile_le_acc _ _ _).trans g

theorem le_lowerWhile {L acc : Vec} {b : Nat} {r : List (Nat × Vec)} (g : VLe L acc)
    (h : ∀ p ∈ r, p.1 < b → VLe L p.2) : VLe L (lowerWhile acc r b) := by
  induction r generalizing acc with
  | nil => exact g
  | cons p r ih =>
    simp only [lowerWhile]
    split
    · rename_i hs
      exact ih (le_vmin g (h p (by simp) hs)) fun q hq => h q (List.mem_cons_of_mem _ hq)
    · exact g

/-- At the start of a segment the value is that segment's. -/
theorem valueFrom_at_start {cur : Vec} {lo : Nat} {r : List (Nat × Vec)} (h : Incr lo r) :
    ∀ p ∈ r, valueFrom cur r p.1 = p.2 := by
  induction r generalizing lo cur with
  | nil => simp
  | cons q r ih =>
    obtain ⟨_, _, h3⟩ := h
    intro p hp
    simp only [valueFrom]
    rcases List.mem_cons.mp hp with rfl | hp
    · rw [ite_eq_left (Nat.le_refl _)]
      exact valueFrom_of_lt h3 (Nat.le_refl _)
    · have := (h3.lt_of_mem p hp).1
      rw [ite_eq_left (by omega)]
      exact ih h3 p hp

/-- `windowMin` is at most what is free at any instant of the window. -/
theorem Sky.windowMin_le {k : Sky} (h : k.WF) {a b u : Nat} (g : a ≤ u) (hu : u < b ∨ FAR ≤ b) :
    VLe (k.windowMin a b) (k.value u) := by
  obtain ⟨i, _, _, _, _, f, _, _⟩ := seek_spec (t := a) (v := k.first) h.incr
  show VLe _ (valueFrom k.first k.rest u)
  rw [← f u g]
  exact lowerWhile_le_value i (VLe.refl _) hu

/-- And it is the largest amount with that property. -/
theorem Sky.le_windowMin {k : Sky} (h : k.WF) {a b : Nat} {L : Vec} (hab : a < b)
    (g : ∀ u, a ≤ u → u < b → VLe L (k.value u)) : VLe L (k.windowMin a b) := by
  obtain ⟨_, _, _, d, e, _, j, _⟩ := seek_spec (t := a) (v := k.first) h.incr
  refine le_lowerWhile ?_ fun p hp hb => ?_
  · rw [j]
    exact g a (Nat.le_refl _) hab
  · have := g p.1 (by have := d p hp; omega) hb
    rwa [Sky.value, valueFrom_at_start h.incr p (e p hp)] at this

/-! ## The first window that fits -/

/-- The result of trying one opening. -/
inductive Scan where
  /-- The window fits; this is what is free during all of it. -/
  | ok (low : Vec)
  /-- Try the opening this many segments further on. -/
  | skip (n : Nat)
  deriving Repr, DecidableEq

/-- The inner loop of `earliest`: `k` segments after the opening have been taken in,
`low` is the minimum so far and `cur` the value of the last one. -/
def scan (fits : Vec → Bool) (b : Nat) : List (Nat × Vec) → Nat → Vec → Vec → Scan
  | [], k, low, cur => if fits low then .ok low else .skip (if fits cur then 1 else k + 1)
  | (s, v) :: r, k, low, cur =>
    if fits low then
      if b ≤ s then .ok low else scan fits b r (k + 1) (vmin low v) v
    else .skip (if fits cur then 1 else k + 1)

/-- The outer loop of `earliest`: the openings still to try, the first `n` of them to be
passed over. An opening is an instant together with what is free at it. -/
def earliestAux (fits : Vec → Bool) (len : Nat) : List (Nat × Vec) → Nat → Option (Nat × Vec)
  | [], _ => none
  | _ :: r, n + 1 => earliestAux fits len r n
  | (s, v) :: r, 0 =>
    match scan fits (plus s len) r 0 v v with
    | .ok low => some (s, low)
    | .skip n => earliestAux fits len r (n - 1)

/-- `earliest`: the first `start >= from` whose window of `len` satisfies `fits`, with
what is free during all of it. -/
def Sky.earliest (k : Sky) (fr len : Nat) (fits : Vec → Bool) : Option (Nat × Vec) :=
  let p := seek k.origin k.first k.rest fr
  earliestAux fits len ((fr, p.2.1) :: p.2.2) 0

/-- `fits` accepts larger amounts, as far as capacity goes. -/
def Monotone (cap : Vec) (fits : Vec → Bool) : Prop :=
  ∀ x y, VLe x y → VLe y cap → fits x = true → fits y = true

theorem Monotone.not {cap : Vec} {fits : Vec → Bool} (m : Monotone cap fits) {x y : Vec}
    (h : VLe x y) (g : VLe y cap) (n : fits y = false) : fits x = false := by
  cases hx : fits x
  · rfl
  · rw [m x y h g hx] at n
    cases n

/-- Nothing is ever freer than the node's capacity. -/
def Sky.Below (k : Sky) (cap : Vec) : Prop := ∀ u, VLe (k.value u) cap

/-- The suffix `(s, v) :: r` of the openings of `k`. -/
structure At (k : Sky) (s : Nat) (v : Vec) (r : List (Nat × Vec)) : Prop where
  here : ∃ s₀, seek k.origin k.first k.rest s = (s₀, v, r)
  incr : Incr s r
  small : s < FAR

/-- A list of openings, each the suffix starting at it. -/
def Openings (k : Sky) : List (Nat × Vec) → Prop
  | [] => True
  | (s, v) :: r => At k s v r ∧ Openings k r

theorem seek_seek (s : Nat) (v : Vec) (r : List (Nat × Vec)) {a t : Nat} (h : a ≤ t) :
    seek s v r t
      = seek (seek s v r a).1 (seek s v r a).2.1 (seek s v r a).2.2 t := by
  induction r generalizing s v with
  | nil => rfl
  | cons p r ih =>
    by_cases c : p.1 ≤ a
    · have d : p.1 ≤ t := by omega
      simp only [seek, ite_eq_left c, ite_eq_left d]
      exact ih _ _
    · simp only [seek, ite_eq_right c]

theorem At.value {k : Sky} {s u : Nat} {v : Vec} {r : List (Nat × Vec)} (w : k.WF)
    (h : At k s v r) (g : s ≤ u) : k.value u = valueFrom v r u := by
  obtain ⟨s₀, e⟩ := h.here
  have := (seek_spec (t := s) (v := k.first) w.incr).2.2.2.2.2.1 u g
  rw [e] at this
  exact this.symm

theorem At.value_self {k : Sky} {s : Nat} {v : Vec} {r : List (Nat × Vec)} (w : k.WF)
    (h : At k s v r) : k.value s = v := by
  rw [h.value w (Nat.le_refl _), valueFrom_of_lt h.incr (Nat.le_refl _)]

theorem At.windowMin {k : Sky} {s : Nat} {v : Vec} {r : List (Nat × Vec)} (h : At k s v r)
    (b : Nat) : k.windowMin s b = lowerWhile v r b := by
  obtain ⟨s₀, e⟩ := h.here
  simp only [Sky.windowMin, e]

theorem openings_of_at {k : Sky} {s : Nat} {v : Vec} {r : List (Nat × Vec)} (h : At k s v r) :
    Openings k ((s, v) :: r) := by
  induction r generalizing s v with
  | nil => exact ⟨h, trivial⟩
  | cons p r ih =>
    refine ⟨h, ih ?_⟩
    obtain ⟨h1, h2, h3⟩ := h.incr
    obtain ⟨s₀, e⟩ := h.here
    refine ⟨⟨p.1, ?_⟩, h3, h2⟩
    rw [seek_seek _ _ _ (Nat.le_of_lt h1), e]
    simp only [seek, ite_eq_left (Nat.le_refl p.1)]
    cases r with
    | nil => rfl
    | cons q r =>
      have := h3.1
      simp only [seek]
      rw [ite_eq_right (by omega)]

theorem openings_earliest {k : Sky} (w : k.WF) {fr : Nat} (hfr : fr < FAR) :
    Openings k ((fr, (seek k.origin k.first k.rest fr).2.1)
      :: (seek k.origin k.first k.rest fr).2.2) := by
  obtain ⟨i, _, _, d, _, _, _, _⟩ := seek_spec (t := fr) (v := k.first) w.incr
  exact openings_of_at ⟨⟨_, rfl⟩, incr_of_above i d, hfr⟩

/-- What the inner loop finds, when it succeeds. -/
theorem scan_ok {fits : Vec → Bool} {b : Nat} {r : List (Nat × Vec)} {lo n : Nat}
    {low cur low' : Vec} (i : Incr lo r) (h : scan fits b r n low cur = .ok low') :
    low' = lowerWhile low r b ∧ fits low' = true := by
  induction r generalizing lo n low cur with
  | nil =>
    simp only [scan] at h
    split at h
    · cases h
      exact ⟨rfl, by assumption⟩
    · cases h
  | cons p r ih =>
    simp only [scan] at h
    split at h
    · split at h
      · cases h
        rename_i c
        exact ⟨by simp only [lowerWhile]; rw [ite_eq_right (by omega)], by assumption⟩
      · rename_i c
        obtain ⟨e, f⟩ := ih i.2.2 h
        exact ⟨by simp only [lowerWhile]; rw [ite_eq_left (by omega)]; exact e, f⟩
    · cases h

/-- What the inner loop learns, when it fails: either the window at the opening itself
cannot fit, or no window can that begins up to `j` segments later. -/
theorem scan_skip {fits : Vec → Bool} {b : Nat} {r : List (Nat × Vec)} {n m : Nat}
    {low cur : Vec} (h : scan fits b r n low cur = .skip m) :
    ∃ j ≤ r.length, (∀ p ∈ r.take j, p.1 < b) ∧
      fits ((r.take j).foldl (fun x p => vmin x p.2) low) = false ∧
      (m = 1 ∨ m = n + j + 1 ∧
        fits ((r.take j).foldl (fun _ p => p.2) cur) = false) := by
  induction r generalizing n low cur with
  | nil =>
    simp only [scan] at h
    split at h
    · cases h
    · rename_i c
      refine ⟨0, Nat.le_refl _, by simp, by simpa using c, ?_⟩
      cases h
      cases hc : fits cur
      · exact Or.inr ⟨by simp, hc⟩
      · exact Or.inl (by simp)
  | cons p r ih =>
    simp only [scan] at h
    split at h
    · split at h
      · cases h
      · rename_i c
        obtain ⟨j, hj, hb, hf, hm⟩ := ih h
        refine ⟨j + 1, by simpa using hj, ?_, by simpa using hf, ?_⟩
        · intro q hq
          rcases List.mem_cons.mp hq with rfl | hq
          · exact Nat.lt_of_not_le c
          · exact hb q hq
        · rcases hm with hm | ⟨hm, hc⟩
          · exact Or.inl hm
          · exact Or.inr ⟨by omega, by simpa using hc⟩
    · rename_i c
      refine ⟨0, Nat.zero_le _, by simp, by simpa using c, ?_⟩
      cases h
      cases hc : fits cur
      · exact Or.inr ⟨by simp, hc⟩
      · exact Or.inl (by simp)

theorem le_foldl_vmin {x low : Vec} {l : List (Nat × Vec)} (h : VLe x low)
    (g : ∀ p ∈ l, VLe x p.2) : VLe x (l.foldl (fun a p => vmin a p.2) low) := by
  induction l generalizing low with
  | nil => exact h
  | cons p l ih =>
    exact ih (le_vmin h (g p (by simp))) fun q hq => g q (List.mem_cons_of_mem _ hq)

theorem foldl_vmin_le (low : Vec) (l : List (Nat × Vec)) :
    VLe (l.foldl (fun a p => vmin a p.2) low) low := by
  induction l generalizing low with
  | nil => exact VLe.refl _
  | cons p l ih => exact (ih _).trans (vmin_le_left _ _)

/-- The segments reached by the scan are later openings, in order. -/
theorem openings_get {k : Sky} {L : List (Nat × Vec)} (h : Openings k L) {j : Nat} {s : Nat}
    {v : Vec} (e : L[j]? = some (s, v)) : At k s v (L.drop (j + 1)) := by
  induction L generalizing j with
  | nil => simp at e
  | cons p L ih =>
    cases j with
    | zero =>
      simp only [List.getElem?_cons_zero, Option.some.injEq] at e
      subst e
      exact h.1
    | succ j => exact ih h.2 (by simpa using e)

theorem At.later {k : Sky} {s : Nat} {v : Vec} {r : List (Nat × Vec)} (h : At k s v r) :
    ∀ p ∈ r, s < p.1 ∧ p.1 < FAR := h.incr.lt_of_mem

/-- What an opening sees of the segment `j` places further on. -/
theorem windowMin_le_opening {k : Sky} (w : k.WF) {s : Nat} {v : Vec} {r : List (Nat × Vec)}
    (h : At k s v r) {j s' : Nat} {v' : Vec} (e : ((s, v) :: r)[j]? = some (s', v')) {b : Nat}
    (g : s' < b) : VLe (k.windowMin s b) v' := by
  have a := openings_get (openings_of_at h) e
  have le : s ≤ s' := by
    cases j with
    | zero => simp only [List.getElem?_cons_zero, Option.some.injEq, Prod.mk.injEq] at e; omega
    | succ j =>
      have : (s', v') ∈ r := List.mem_of_getElem? (by simpa using e)
      have := (h.later _ this).1
      omega
  have := Sky.windowMin_le w le (b := b) (Or.inl g)
  rwa [a.value_self w] at this

/-- The outer loop returns the first of its openings, from the `n`-th on, whose window fits. -/
theorem earliestAux_spec {k : Sky} (w : k.WF) {cap : Vec} (below : k.Below cap)
    {fits : Vec → Bool} (mono : Monotone cap fits) {len : Nat} (hlen : 0 < len) :
    ∀ (L : List (Nat × Vec)) (n : Nat), Openings k L →
      match earliestAux fits len L n with
      | some (t, low) =>
        ∃ j v, n ≤ j ∧ L[j]? = some (t, v) ∧ low = k.windowMin t (plus t len) ∧ fits low = true ∧
          ∀ m t' v', n ≤ m → m < j → L[m]? = some (t', v') →
            fits (k.windowMin t' (plus t' len)) = false
      | none =>
        ∀ m t' v', n ≤ m → L[m]? = some (t', v') → fits (k.windowMin t' (plus t' len)) = false := by
  intro L
  induction L with
  | nil => intro n _; simp [earliestAux]
  | cons p r ih =>
    obtain ⟨s, v⟩ := p
    intro n h
    -- Shifting a statement about the tail to the whole list.
    have shift : ∀ n', match earliestAux fits len r n' with
        | some (t, low) =>
          ∃ j v₂, n' + 1 ≤ j ∧ ((s, v) :: r)[j]? = some (t, v₂) ∧
            low = k.windowMin t (plus t len) ∧ fits low = true ∧
            ∀ m t' v', n' + 1 ≤ m → m < j → ((s, v) :: r)[m]? = some (t', v') →
              fits (k.windowMin t' (plus t' len)) = false
        | none =>
          ∀ m t' v', n' + 1 ≤ m → ((s, v) :: r)[m]? = some (t', v') →
            fits (k.windowMin t' (plus t' len)) = false := by
      intro n'
      have := ih n' h.2
      split
      · rename_i t low e
        rw [e] at this
        obtain ⟨j, v₂, a, b, c, d, f⟩ := this
        refine ⟨j + 1, v₂, by omega, by simpa using b, c, d, fun m t' v' h1 h2 h3 => ?_⟩
        cases m with
        | zero => omega
        | succ m => exact f m t' v' (by omega) (by omega) (by simpa using h3)
      · rename_i e
        rw [e] at this
        intro m t' v' h1 h2
        cases m with
        | zero => omega
        | succ m => exact this m t' v' (by omega) (by simpa using h2)
    cases n with
    | succ n =>
      simp only [earliestAux]
      exact shift n
    | zero =>
      simp only [earliestAux]
      have at_s := h.1
      cases e : scan fits (plus s len) r 0 v v with
      | ok low =>
        obtain ⟨a, b⟩ := scan_ok at_s.incr e
        refine ⟨0, v, Nat.le_refl _, rfl, ?_, b, fun m _ _ _ h => absurd h (Nat.not_lt_zero m)⟩
        rw [a, at_s.windowMin]
      | skip c =>
        obtain ⟨j, hj, hb, hf, hm⟩ := scan_skip e
        have cpos : 0 < c := by rcases hm with hm | ⟨hm, _⟩ <;> omega
        have own : s < plus s len := lt_plus at_s.small hlen
        -- Every opening the scan passes over fails.
        have skipped : ∀ m t' v', m < c → ((s, v) :: r)[m]? = some (t', v') →
            fits (k.windowMin t' (plus t' len)) = false := by
          intro m t' v' mc em
          rcases hm with rfl | ⟨rfl, last⟩
          · have m0 : m = 0 := by omega
            subst m0
            simp only [List.getElem?_cons_zero, Option.some.injEq, Prod.mk.injEq] at em
            obtain ⟨rfl, rfl⟩ := em
            have low_below : VLe ((r.take j).foldl (fun a p => vmin a p.2) v) cap := by
              refine (foldl_vmin_le _ _).trans ?_
              have := below s
              rwa [at_s.value_self w] at this
            refine mono.not ?_ low_below hf
            refine le_foldl_vmin ?_ fun q hq => ?_
            · exact windowMin_le_opening w at_s (j := 0) rfl own
            · obtain ⟨i, hi⟩ := List.getElem?_of_mem (List.mem_of_mem_take hq)
              exact windowMin_le_opening w at_s (j := i + 1) (s' := q.1) (v' := q.2)
                (by simpa using hi) (hb q hq)
          · -- The last segment taken in cannot fit by itself.
            have cur : ∃ sj vj, ((s, v) :: r)[j]? = some (sj, vj) ∧ sj < plus s len ∧
                (r.take j).foldl (fun _ p => p.2) v = vj := by
              cases j with
              | zero => exact ⟨s, v, rfl, own, rfl⟩
              | succ j =>
                have lt : j < r.length := by omega
                refine ⟨r[j].1, r[j].2, by simp [List.getElem?_eq_getElem lt], ?_, ?_⟩
                · exact hb r[j] (List.mem_take_iff_getElem.mpr ⟨j, by omega, rfl⟩)
                · rw [List.take_add_one, List.getElem?_eq_getElem lt, Option.toList_some, List.foldl_append]
                  rfl
            obtain ⟨sj, vj, ej, lj, cj⟩ := cur
            rw [cj] at last
            have at_t := openings_get (openings_of_at at_s) em
            have at_j := openings_get (openings_of_at at_s) ej
            have t_le : s ≤ t' := by
              cases m with
              | zero => simp only [List.getElem?_cons_zero, Option.some.injEq, Prod.mk.injEq] at em; omega
              | succ m =>
                have : (t', v') ∈ r := List.mem_of_getElem? (by simpa using em)
                have := (at_s.later _ this).1
                omega
            have le : t' ≤ sj := by
              -- Openings are in increasing order.
              have mj : m ≤ j := by omega
              rcases Nat.eq_or_lt_of_le mj with rfl | lt
              · rw [em] at ej
                cases ej
                exact Nat.le_refl _
              · have : (sj, vj) ∈ ((s, v) :: r).drop (m + 1) := by
                  have e2 : (((s, v) :: r).drop (m + 1))[j - (m + 1)]? = some (sj, vj) := by
                    rw [List.getElem?_drop]
                    have : m + 1 + (j - (m + 1)) = j := by omega
                    rw [this]
                    exact ej
                  exact List.mem_of_getElem? e2
                exact Nat.le_of_lt (at_t.later _ this).1
            have inside : sj < plus t' len :=
              Nat.lt_of_lt_of_le lj (plus_mono t_le (Nat.le_refl _))
            have vj_below : VLe vj cap := by
              have := below sj
              rwa [at_j.value_self w] at this
            refine mono.not ?_ vj_below last
            have := Sky.windowMin_le w le (b := plus t' len) (Or.inl inside)
            rwa [at_j.value_self w] at this
        have := shift (c - 1)
        have c1 : c - 1 + 1 = c := by omega
        rw [c1] at this
        simp only
        split
        · rename_i t low eq
          rw [eq] at this
          obtain ⟨jj, v₂, a, b, cc, d, f⟩ := this
          refine ⟨jj, v₂, Nat.zero_le _, b, cc, d, fun m t' v' _ h2 h3 => ?_⟩
          by_cases mc : m < c
          · exact skipped m t' v' mc h3
          · exact f m t' v' (by omega) h2 h3
        · rename_i eq
          rw [eq] at this
          intro m t' v' _ h2
          by_cases mc : m < c
          · exact skipped m t' v' mc h2
          · exact this m t' v' (by omega) h2

/-- Every instant lies in the segment of some opening. -/
theorem opening_containing {k : Sky} (w : k.WF) {s : Nat} {v : Vec} {r : List (Nat × Vec)}
    (h : At k s v r) {u : Nat} (g : s ≤ u) :
    ∃ (j sj : Nat) (vj : Vec), ((s, v) :: r)[j]? = some (sj, vj) ∧ sj ≤ u ∧ ∀ t, sj ≤ t → t ≤ u →
      k.value t = vj := by
  induction r generalizing s v with
  | nil =>
    refine ⟨0, s, v, rfl, g, fun t a _ => ?_⟩
    rw [h.value w a]
    rfl
  | cons p r ih =>
    by_cases c : p.1 ≤ u
    · have next : At k p.1 p.2 r := (openings_of_at h).2.1
      obtain ⟨j, sj, vj, e, le, f⟩ := ih next c
      exact ⟨j + 1, sj, vj, by simpa using e, le, f⟩
    · refine ⟨0, s, v, rfl, g, fun t a b => ?_⟩
      rw [h.value w a]
      simp only [valueFrom]
      rw [ite_eq_right (by omega)]

/-- A window that opens later within a segment is no better than the one that opens at
its start. -/
theorem windowMin_le_at_start {k : Sky} (w : k.WF) {sj u len : Nat} {vj : Vec}
    (le : sj ≤ u) (hu : u < FAR) (hlen : 0 < len) (same : ∀ t, sj ≤ t → t ≤ u → k.value t = vj) :
    VLe (k.windowMin u (plus u len)) (k.windowMin sj (plus sj len)) := by
  refine Sky.le_windowMin w (lt_plus (by omega) hlen) fun t a b => ?_
  by_cases c : u ≤ t
  · exact Sky.windowMin_le w c (Or.inl (Nat.lt_of_lt_of_le b (plus_mono le (Nat.le_refl _))))
  · have vt : k.value t = k.value u := by
      rw [same t a (by omega), same u le (Nat.le_refl _)]
    rw [vt]
    exact Sky.windowMin_le w (Nat.le_refl u) (Or.inl (lt_plus hu hlen))

/-- `earliest` returns a start at which the window fits and before which, from `fr` on,
no window fits. -/
theorem Sky.earliest_some {k : Sky} (w : k.WF) {cap : Vec} (below : k.Below cap)
    {fits : Vec → Bool} (mono : Monotone cap fits) {fr len t : Nat} {low : Vec}
    (hfr : fr < FAR) (hlen : 0 < len) (h : k.earliest fr len fits = some (t, low)) :
    fr ≤ t ∧ t < FAR ∧ low = k.windowMin t (plus t len) ∧ fits low = true ∧
      ∀ u, fr ≤ u → u < t → fits (k.windowMin u (plus u len)) = false := by
  have open_ := openings_earliest w hfr
  have spec := earliestAux_spec w below mono hlen _ 0 open_
  rw [Sky.earliest] at h
  simp only at h
  rw [h] at spec
  obtain ⟨j, v, _, e, lw, f, before⟩ := spec
  have at_fr := open_.1
  have at_t := openings_get open_ e
  have le : fr ≤ t := by
    cases j with
    | zero => simp only [List.getElem?_cons_zero, Option.some.injEq, Prod.mk.injEq] at e; omega
    | succ j =>
      have : (t, v) ∈ (seek k.origin k.first k.rest fr).2.2 :=
        List.mem_of_getElem? (by simpa using e)
      have := (at_fr.later _ this).1
      omega
  refine ⟨le, at_t.small, lw, f, fun u a b => ?_⟩
  -- The opening before `u` comes before the one found.
  obtain ⟨m, sm, vm, em, sl, same⟩ := opening_containing w at_fr a
  have mj : m < j := by
    refine Nat.lt_of_not_le fun c => ?_
    have : t ≤ sm := by
      rcases Nat.eq_or_lt_of_le c with rfl | lt
      · rw [e] at em
        cases em
        exact Nat.le_refl _
      · have mem : (sm, vm) ∈ ((fr, (seek k.origin k.first k.rest fr).2.1)
            :: (seek k.origin k.first k.rest fr).2.2).drop (j + 1) := by
          have e2 : (((fr, (seek k.origin k.first k.rest fr).2.1)
              :: (seek k.origin k.first k.rest fr).2.2).drop (j + 1))[m - (j + 1)]? = some (sm, vm) := by
            rw [List.getElem?_drop]
            have : j + 1 + (m - (j + 1)) = m := by omega
            rw [this]
            exact em
          exact List.mem_of_getElem? e2
        exact Nat.le_of_lt (at_t.later _ mem).1
    omega
  have tf := at_t.small
  have bad := before m sm vm (Nat.zero_le _) mj em
  have cap_j : VLe (k.windowMin sm (plus sm len)) cap :=
    (Sky.windowMin_le w (Nat.le_refl sm) (Or.inl (lt_plus (by omega) hlen))).trans (below sm)
  exact mono.not (windowMin_le_at_start w sl (by omega) hlen same) cap_j bad

/-- `earliest` gives up only if no window from `fr` on ever fits. -/
theorem Sky.earliest_none {k : Sky} (w : k.WF) {cap : Vec} (below : k.Below cap)
    {fits : Vec → Bool} (mono : Monotone cap fits) {fr len u : Nat} (hfr : fr < FAR)
    (hlen : 0 < len) (h : k.earliest fr len fits = none) (g : fr ≤ u) (hu : u < FAR) :
    fits (k.windowMin u (plus u len)) = false := by
  have open_ := openings_earliest w hfr
  have spec := earliestAux_spec w below mono hlen _ 0 open_
  rw [Sky.earliest] at h
  simp only at h
  rw [h] at spec
  obtain ⟨m, sm, vm, em, sl, same⟩ := opening_containing w open_.1 g
  have bad := spec m sm vm (Nat.zero_le _) em
  have cap_j : VLe (k.windowMin sm (plus sm len)) cap :=
    (Sky.windowMin_le w (Nat.le_refl sm) (Or.inl (lt_plus (by omega) hlen))).trans (below sm)
  exact mono.not (windowMin_le_at_start w sl hu hlen same) cap_j bad

end Purr
