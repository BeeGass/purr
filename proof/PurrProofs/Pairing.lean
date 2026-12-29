/-!
# Complementary GPU profiles

The placement rank is an integer dot product. Unknown job counters have
weight zero. Missing live pressure has midpoint value 50. Eligibility
and thermal policy are checked before comparing pressure.
-/

namespace Purr.Pairing

def score : List Nat → List Nat → Nat
  | a :: rest, b :: more => a * b + score rest more
  | _, _ => 0

theorem bounded (a b : List Nat) (ha : ∀ x ∈ a, x ≤ 100) (hb : ∀ x ∈ b, x ≤ 100) :
    score a b ≤ a.length * 10000 := by
  induction a generalizing b with
  | nil => simp [score]
  | cons x xs ih =>
    cases b with
    | nil => simp [score]
    | cons y ys =>
      have one := Nat.mul_le_mul (ha x (by simp)) (hb y (by simp))
      have rest := ih ys (fun k hk => ha k (by simp [hk])) (fun k hk => hb k (by simp [hk]))
      simp only [score, List.length_cons]
      omega

/-- Swapping two unequal intensities strictly reduces contention if all
    the other counters remain the same. -/
theorem complementary {low high : Nat} (h : low < high) (a b : List Nat) :
    score (high :: low :: a) (low :: high :: b) <
      score (high :: low :: a) (high :: low :: b) := by
  obtain ⟨n, rfl⟩ := Nat.exists_eq_add_of_lt h
  simp only [score, Nat.add_mul, Nat.mul_add, Nat.succ_mul, Nat.mul_succ]
  omega

def pick (fitsA fitsB : Bool) (a b : Nat) : Option Bool :=
  if fitsA then
    if fitsB && decide (b < a) then some true else some false
  else if fitsB then some true else none

theorem eligible (a b : Nat) (fitsA fitsB : Bool) :
    (pick fitsA fitsB a b = some true → fitsB = true) ∧
    (pick fitsA fitsB a b = some false → fitsA = true) ∧
    (pick fitsA fitsB a b = none ↔ fitsA = false ∧ fitsB = false) := by
  cases fitsA <;> cases fitsB <;> simp [pick] <;> split <;> simp

end Purr.Pairing
