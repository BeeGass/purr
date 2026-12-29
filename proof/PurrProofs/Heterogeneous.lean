/-!
# Heterogeneous admission

The commit predicate is independent of placement order. A trial over
one resource dimension succeeds exactly when the total fits. This
applies per ledger once a placement has been chosen. It makes no claim
that a placement heuristic will discover every feasible arrangement.
-/
namespace Purr.Heterogeneous

def valid (first n : Nat) : Prop :=
  2 ≤ n ∧ n ≤ 32 ∧ first + n < 2^32

def complete (first n : Nat) (ids : List Nat) : Bool :=
  if 2 ≤ n ∧ n ≤ 32 ∧ first + n < 2^32
  then ids.isPerm (List.range' first n)
  else false

theorem exactly {first n : Nat} {ids : List Nat} :
    complete first n ids ↔ valid first n ∧ ids.Perm (List.range' first n) := by
  simp [complete, valid, List.isPerm_iff]

theorem unique {first n : Nat} {ids : List Nat} (ok : complete first n ids) :
    ids.Nodup := by
  exact (exactly.mp ok).2.nodup_iff.mpr (List.nodup_range' 1)

theorem membership {first n id : Nat} {ids : List Nat} (ok : complete first n ids) :
    id ∈ ids ↔ first ≤ id ∧ id < first + n := by
  rw [(exactly.mp ok).2.mem_iff, List.mem_range']
  simp only [Nat.one_mul]
  constructor
  · rintro ⟨i, _, _⟩
    omega
  · intro h
    exact ⟨id - first, by omega, by omega⟩

def reserve : Nat → List Nat → Option Nat
  | free, [] => some free
  | free, x :: xs => if x ≤ free then reserve (free - x) xs else none

theorem exact_fit (free : Nat) (needs : List Nat) :
    reserve free needs =
      if needs.sum ≤ free then some (free - needs.sum) else none := by
  induction needs generalizing free with
  | nil => simp [reserve]
  | cons x xs ih =>
    change (if x ≤ free then reserve (free - x) xs else none) =
      (if x + xs.sum ≤ free then some (free - (x + xs.sum)) else none)
    rw [ih]
    repeat' first | split | rfl | omega | apply congrArg some

def commit (free first n : Nat) (plan : List (Nat × Nat)) : Nat × List Nat :=
  let ids := plan.map Prod.fst
  if complete first n ids then
    match reserve free (plan.map Prod.snd) with
    | none => (free, [])
    | some left => (left, ids)
  else (free, [])

theorem transaction (free first n : Nat) (plan : List (Nat × Nat)) :
    let (left, ids) := commit free first n plan
    (left = free ∧ ids = []) ∨
    (valid first n ∧ ids.Perm (List.range' first n) ∧
      left + (plan.map Prod.snd).sum = free) := by
  simp only [commit, exact_fit]
  split
  · next h =>
      obtain ⟨hv, hp⟩ := exactly.mp h
      by_cases fit : (plan.map Prod.snd).sum ≤ free
      · rw [ite_eq_left fit]
        exact .inr ⟨hv, hp, Nat.sub_add_cancel fit⟩
      · rw [ite_eq_right fit]
        exact .inl ⟨rfl, rfl⟩
  · exact .inl ⟨rfl, rfl⟩

end Purr.Heterogeneous
