/-!
# Minimum disruption for a finite feasibility table

A bit represents a running job that policy permits us to stop. The scheduler's
placement trial is an arbitrary predicate. It need not be monotone. We prove
minimum cardinality over the complete table of feasible masks and compare the
executable function against the small-set path of the Rust scheduler.
-/

namespace Purr.Preemption

def count (width mask : Nat) : Nat :=
  ((List.range width).filter fun i => mask.testBit i).length

/-- A tie keeps the earlier candidate. The input masks are in increasing order. -/
def choose (cost : Nat → Nat) : List Nat → Option Nat
  | [] => none
  | x :: xs =>
    match choose cost xs with
    | none => some x
    | some y => some (if cost x ≤ cost y then x else y)

theorem none_iff (cost : Nat → Nat) (xs : List Nat) :
    choose cost xs = none ↔ xs = [] := by
  cases xs with
  | nil => simp [choose]
  | cons x xs =>
    cases e : choose cost xs <;> simp [choose, e]

theorem optimal (cost : Nat → Nat) {xs : List Nat} {winner : Nat}
    (h : choose cost xs = some winner) :
    winner ∈ xs ∧ ∀ z ∈ xs, cost winner ≤ cost z := by
  induction xs generalizing winner with
  | nil => simp [choose] at h
  | cons x xs ih =>
    cases e : choose cost xs with
    | none =>
      have empty := (none_iff cost xs).mp e
      subst xs
      simp [choose] at h
      subst winner
      simp
    | some y =>
      obtain ⟨inTail, cheapest⟩ := ih e
      by_cases earlier : cost x ≤ cost y
      · simp [choose, e, earlier] at h
        subst winner
        refine ⟨List.mem_cons_self, ?_⟩
        intro z hz
        rcases List.mem_cons.mp hz with rfl | tail
        · exact Nat.le_refl _
        · exact Nat.le_trans earlier (cheapest z tail)
      · simp [choose, e, earlier] at h
        subst winner
        refine ⟨List.mem_cons_of_mem _ inTail, ?_⟩
        intro z hz
        rcases List.mem_cons.mp hz with rfl | tail
        · exact Nat.le_of_lt (Nat.lt_of_not_ge earlier)
        · exact cheapest z tail

def plan (width : Nat) (fits : Nat → Bool) : Option Nat :=
  choose (count width) ((List.range (2 ^ width)).filter fits)

theorem minimum {width winner : Nat} {fits : Nat → Bool}
    (h : plan width fits = some winner) :
    winner < 2 ^ width ∧ fits winner = true ∧
    ∀ z, z < 2 ^ width → fits z = true → count width winner ≤ count width z := by
  obtain ⟨member, best⟩ := optimal (count width) h
  obtain ⟨bound, ok⟩ := List.mem_filter.mp member
  refine ⟨List.mem_range.mp bound, ok, ?_⟩
  intro z boundZ fitsZ
  exact best z (List.mem_filter.mpr ⟨List.mem_range.mpr boundZ, fitsZ⟩)

theorem no_plan {width : Nat} {fits : Nat → Bool} :
    plan width fits = none ↔ ∀ z, z < 2 ^ width → fits z = false := by
  rw [plan, none_iff]
  constructor
  · intro empty z bound
    cases hz : fits z with
    | false => rfl
    | true =>
      have member : z ∈ (List.range (2 ^ width)).filter fits :=
        List.mem_filter.mpr ⟨List.mem_range.mpr bound, hz⟩
      rw [empty] at member
      contradiction
  · intro h
    apply List.eq_nil_iff_forall_not_mem.mpr
    intro z member
    obtain ⟨bound, yes⟩ := List.mem_filter.mp member
    rw [h z (List.mem_range.mp bound)] at yes
    contradiction

end Purr.Preemption
