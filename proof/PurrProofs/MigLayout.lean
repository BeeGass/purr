/-!
# Targeted MIG restoration

In the model, each natural number denotes a complete resource identity,
including instance generation. Expand a confirmed pair into a compute
capability followed by its parent GI. A partial creation contributes just
the GI. Sort the rollback stack in reverse order of the creation receipts.
Only its head can be consumed. The retained suffix has arbitrary length.
-/
namespace Purr.MigLayout

/-- The board is normalized into rollback order before comparison. -/
def remove (actor owner : Nat) (owned kept actual : List Nat) : Option (List Nat) :=
  if actor = owner ∧ actual = owned ++ kept then
    match owned with
    | [] => none
    | _ :: rest => some (rest ++ kept)
  else none

theorem exact_effect {actor owner : Nat} {owned kept actual next : List Nat} :
    remove actor owner owned kept actual = some next ↔
      actor = owner ∧ actual = owned ++ kept ∧
      ∃ head rest, owned = head :: rest ∧ next = rest ++ kept := by
  cases owned with
  | nil => simp [remove]
  | cons top rest =>
    constructor
    · intro result
      unfold remove at result
      split at result
      · rename_i ok
        exact ⟨ok.1, ok.2, top, rest, rfl, (Option.some.inj result).symm⟩
      · contradiction
    · rintro ⟨rfl, rfl, first, tail, eq, rfl⟩
      cases eq
      simp [remove]

theorem stale (actor owner : Nat) (owned kept actual : List Nat) (h : actor ≠ owner) :
    remove actor owner owned kept actual = none := by
  simp [remove, h]

theorem unexpected (actor owner : Nat) (owned kept actual : List Nat)
    (h : actual ≠ owned ++ kept) :
    remove actor owner owned kept actual = none := by
  simp [remove, h]

/-- Every confirmed deletion reduces the outstanding work by one and
leaves the retained suffix intact. Even the final step compares the board. -/
def restore (owner : Nat) (kept : List Nat) : List Nat → List Nat → Option (List Nat)
  | [], actual => if actual = kept then some kept else none
  | top :: rest, actual => do
    let after ← remove owner owner (top :: rest) kept actual
    restore owner kept rest after

theorem restores_exactly (owner : Nat) (kept owned actual : List Nat) :
    restore owner kept owned actual =
      if actual = owned ++ kept then some kept else none := by
  induction owned generalizing actual with
  | nil => simp [restore]
  | cons top rest ih =>
    by_cases h : actual = (top :: rest) ++ kept
    · subst actual
      simp [restore, remove, ih]
    · rw [restore, unexpected owner owner _ _ _ h, ite_eq_right h]
      rfl

/-- An interrupted *prepared* removal admits either the original board or
exactly the post-state of this one deletion. Arbitrary loss is not a receipt. -/
def recovered (owned kept actual : List Nat) : Bool :=
  decide (actual = owned ++ kept ∨ (owned ≠ [] ∧ actual = owned.tail ++ kept))

theorem one_missing (top : Nat) (rest kept actual : List Nat)
    (h : actual ≠ (top :: rest) ++ kept) :
    recovered (top :: rest) kept actual = true ↔ actual = rest ++ kept := by
  simp only [recovered, decide_eq_true_eq, h, false_or]
  simp

end Purr.MigLayout
