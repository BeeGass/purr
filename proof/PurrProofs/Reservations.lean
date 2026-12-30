/-!
# Reservation intervals and `Openings` table soundness

Models `crates/core/src/sched/openings.rs` (`BLOCK = 64`, block-maximum summary table)
and `crates/core/src/reserve.rs` (half-open reservation intervals and `Stay::until`).
-/

namespace Purr.Reservations

/-- Block width matching `crates/core/src/sched/tops.rs::BLOCK`. -/
def blockWidth : Nat := 64

/-- Sentinel matching `openings.rs::NEVER` (abstracted as `none` so timestamps are unbounded `Int`). -/
abbrev OpenTime := Option Int

/-- Ordering where `none` (`NEVER`) is strictly below every finite `some t`. -/
def leOpen (a b : OpenTime) : Bool :=
  match a, b with
  | none, _ => true
  | some _, none => false
  | some x, some y => decide (x ≤ y)

def maxOpen (a b : OpenTime) : OpenTime :=
  if leOpen a b then b else a

theorem leOpen_refl (a : OpenTime) : leOpen a a = true := by
  cases a <;> simp [leOpen]

theorem leOpen_trans {a b c : OpenTime} (h1 : leOpen a b = true) (h2 : leOpen b c = true) :
    leOpen a c = true := by
  cases a <;> cases b <;> cases c <;> simp [leOpen] at *
  omega

theorem le_maxOpen_left (a b : OpenTime) : leOpen a (maxOpen a b) = true := by
  unfold maxOpen
  split
  · assumption
  · exact leOpen_refl a

theorem le_maxOpen_right (a b : OpenTime) : leOpen b (maxOpen a b) = true := by
  unfold maxOpen
  split
  · exact leOpen_refl b
  · cases a <;> cases b <;> simp [leOpen] at *
    omega

/-- Summary maximum over a chunk of node opening times, matching `openings.rs::note`. -/
def maxList : List OpenTime → OpenTime
  | [] => none
  | x :: xs => maxOpen x (maxList xs)

/-- Soundness of the block/table maximum: no entry exceeds `maxList`. -/
theorem mem_le_maxList {xs : List OpenTime} {x : OpenTime} (hx : x ∈ xs) :
    leOpen x (maxList xs) = true := by
  induction xs with
  | nil => cases hx
  | cons y ys ih =>
    simp only [maxList]
    cases List.mem_cons.mp hx with
    | inl h =>
      subst h
      exact le_maxOpen_left x (maxList ys)
    | inr h =>
      exact leOpen_trans (ih h) (le_maxOpen_right y (maxList ys))

/-- Completeness of the block/table maximum: any finite summary is attained by some element. -/
theorem maxList_attained {xs : List OpenTime} {t : Int} (h : maxList xs = some t) :
    some t ∈ xs := by
  induction xs with
  | nil => simp [maxList] at h
  | cons y ys ih =>
    simp only [maxList, maxOpen] at h
    split at h
    · exact List.mem_cons_of_mem y (ih h)
    · subst h
      exact List.mem_cons_self

/-- A node satisfies a deadline `until` iff `some until ≤ openTime`. -/
def isOpenAt (entry : OpenTime) (target : Int) : Bool :=
  leOpen (some target) entry

/-- A block summary can hide an open node only if the summary is strictly below `target`
while a member is at least `target` — proved impossible here. -/
theorem block_summary_hides_nothing {chunk : List OpenTime} {entry : OpenTime} {target : Int}
    (hmem : entry ∈ chunk) (hopen : isOpenAt entry target = true) :
    isOpenAt (maxList chunk) target = true :=
  leOpen_trans hopen (mem_le_maxList hmem)

/-- Global summary `all` is exact: `isAnyOpen` is true iff some node is open until `target`. -/
theorem any_open_iff {nodes : List OpenTime} {target : Int} :
    isOpenAt (maxList nodes) target = true ↔ ∃ e ∈ nodes, isOpenAt e target = true := by
  constructor
  · intro h
    cases hm : maxList nodes with
    | none => simp [hm, isOpenAt, leOpen] at h
    | some t =>
      refine ⟨some t, maxList_attained hm, ?_⟩
      simpa [hm] using h
  · rintro ⟨e, he, hopen⟩
    exact block_summary_hides_nothing he hopen

/-- Block-filtered scan equals brute-force scan across all entries. -/
def filterBlocks (chunks : List (List OpenTime)) (target : Int) : List OpenTime :=
  chunks.flatMap fun chunk =>
    if isOpenAt (maxList chunk) target then
      chunk.filter (fun e => isOpenAt e target)
    else
      []

theorem filterBlocks_eq_filter_flatten (chunks : List (List OpenTime)) (target : Int) :
    filterBlocks chunks target = chunks.flatten.filter (fun e => isOpenAt e target) := by
  induction chunks with
  | nil => simp [filterBlocks]
  | cons c cs ih =>
    simp only [filterBlocks, List.flatMap_cons, List.flatten_cons, List.filter_append]
    have hhead :
        (if isOpenAt (maxList c) target = true then c.filter (fun e => isOpenAt e target) else []) =
        c.filter (fun e => isOpenAt e target) := by
      split
      · rfl
      · rename_i hclosed
        symm
        apply List.filter_eq_nil_iff.mpr
        intro e he hopen
        exact hclosed (block_summary_hides_nothing he hopen)
    rw [hhead]
    congr 1

/-- Lookup count for scanning sorted node blocks: never exceeds `chunks + nodes + 1`
and equals `1` when the global summary closes early. -/
def blockChecks (chunks : List (List OpenTime)) (target : Int) : Nat :=
  if isOpenAt (maxList (chunks.map maxList)) target then
    chunks.foldl (fun acc c =>
      acc + 1 + if isOpenAt (maxList c) target then c.length else 0) 0
  else
    1

theorem closed_all_checks_once (chunks : List (List OpenTime)) (target : Int)
    (hclosed : ∀ e ∈ chunks.flatten, isOpenAt e target = false) :
    blockChecks chunks target = 1 := by
  have hall : isOpenAt (maxList (chunks.map maxList)) target = false := by
    cases h : isOpenAt (maxList (chunks.map maxList)) target with
    | false => rfl
    | true =>
      obtain ⟨m, hm, hmo⟩ := any_open_iff.mp h
      obtain ⟨c, hc, rfl⟩ := List.mem_map.mp hm
      obtain ⟨e, he, heo⟩ := any_open_iff.mp hmo
      have hf := hclosed e (List.mem_flatten.mpr ⟨c, hc, he⟩)
      simp [hf] at heo
  simp [blockChecks, hall]

/-- Half-open reservation interval `[start, stop)`. -/
structure Interval where
  start : Int
  stop : Int
  valid : start < stop

/-- Two half-open intervals overlap iff each starts before the other ends. -/
def overlaps (a b : Interval) : Bool :=
  decide (a.start < b.stop ∧ b.start < a.stop)

theorem overlaps_symm (a b : Interval) : overlaps a b = overlaps b a := by
  simp [overlaps, And.comm]

/-- A run starting at `at` with limit `limit ≥ 0` inside an optional reservation `own`
ends no later than `own.stop` and no later than `at + limit` (matches `Stay::until`). -/
def stayUntil (atTime limit : Int) (own : Option Interval) : Int :=
  let endTime := atTime + limit
  match own with
  | none => endTime
  | some r => min endTime r.stop

theorem stayUntil_le_limit (atTime limit : Int) (own : Option Interval) :
    stayUntil atTime limit own ≤ atTime + limit := by
  cases own with
  | none => simp [stayUntil]
  | some r => simp [stayUntil, Int.min_le_left]

theorem stayUntil_le_reservation (atTime limit : Int) (r : Interval) :
    stayUntil atTime limit (some r) ≤ r.stop := by
  simp [stayUntil, Int.min_le_right]

/-- Advancing past `min a.stop b.stop` never skips an overlap between disjoint intervals. -/
theorem disjoint_interval_ordered {a b : Interval} (hdisj : overlaps a b = false) :
    a.stop ≤ b.start ∨ b.stop ≤ a.start := by
  simp [overlaps] at hdisj
  have ha := a.valid
  have hb := b.valid
  omega

/-- Period occurrence `k` (`every > stop - start`). -/
def occ (base : Interval) (every : Int) (k : Int) : Interval :=
  { start := base.start + k * every
    stop := base.stop + k * every
    valid := by have := base.valid; omega }

/-- Consecutive occurrences of any valid periodic reservation never overlap. -/
theorem periodic_occurrences_disjoint (base : Interval) (every k : Int)
    (hstep : base.stop - base.start ≤ every) :
    overlaps (occ base every k) (occ base every (k + 1)) = false := by
  simp only [overlaps, occ]
  have hmul : (k + 1) * every = k * every + every := by
    rw [Int.add_mul, Int.one_mul]
  exact decide_eq_false (by omega)

end Purr.Reservations
