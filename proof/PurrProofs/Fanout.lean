/-!
# Image staging

Heap order supplies one parent for each non-root. The root reads the
source. A launch requires one verified report per allocated node.
Digest verification and authentication are assumptions of this model.
-/
namespace Purr.Fanout

def parent (width rank : Nat) : Option Nat :=
  if 1 ≤ width ∧ width ≤ 16 ∧ rank > 0 then some ((rank-1)/width) else none

theorem descent {w n p : Nat} (sends : parent w n = some p) : p < n := by
  unfold parent at sends
  split at sends
  · cases sends
    have h := Nat.div_le_self (n-1) w
    omega
  · contradiction

theorem unique {w n p q : Nat}
    (left : parent w n = some p) (right : parent w n = some q) : p = q := by
  rw [left] at right
  exact Option.some.inj right

theorem covered {w n : Nat} (width : 1 ≤ w ∧ w ≤ 16) (nonroot : 0 < n) :
    ∃ p, parent w n = some p ∧ p < n := by
  have h : parent w n = some ((n-1)/w) := by simp [parent, width.1, width.2, nonroot]
  exact ⟨_,h,descent h⟩

def verified (n : Nat) (receipts : List Bool) : Bool :=
  decide (0 < n ∧ n = receipts.length) && receipts.all id

theorem launch {n : Nat} {receipts : List Bool} (ok : verified n receipts) :
    0 < n ∧ receipts.length = n ∧ ∀ r ∈ receipts, r = true := by
  simp [verified] at ok
  refine ⟨ok.1.1,ok.1.2.symm,?_⟩
  rintro (_|_) h
  · exact (ok.2 h).elim
  · rfl

theorem corrupt {n : Nat} {receipts : List Bool} (bad : false ∈ receipts) :
    verified n receipts = false := by
  cases h : verified n receipts with
  | false => rfl
  | true => cases (launch h).2.2 false bad

end Purr.Fanout
