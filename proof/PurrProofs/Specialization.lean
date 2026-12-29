/-!
# CPU specialization

There are two separate pools. The scheduler owns all ordinary positions
until cleanup. The application can use the physical CPUs remaining after
the explicit override. An individual thread stays billable, but site
reservations always bound the bill.
-/

namespace Purr.Specialization

def order (s w n : Nat) := n % s * w + n / s

def coreAt (s w : Nat) (first : Bool) (n : Nat) : Option Nat :=
  if n < s*w then some (if first then order s w n else s*w-1-order s w n)
  else none

private theorem before {s w n k : Nat} (hs : 0 < s) (hn : n < s*w) (less : n % s < k) :
    order s w n < k * w := by
  have low : n / s < w := (Nat.div_lt_iff_lt_mul hs).mpr (by simpa [Nat.mul_comm] using hn)
  have up := Nat.mul_le_mul_right w (show n % s + 1 ≤ k from less)
  rw [Nat.add_mul, Nat.one_mul] at up
  unfold order
  omega

theorem in_bounds {s w n : Nat} (hs : 0 < s) (hn : n < s*w) :
    order s w n < s*w :=
  before hs hn (Nat.mod_lt n hs)

theorem unique {s w n m : Nat} (hs : 0 < s) (hn : n < s*w) (hm : m < s*w)
    (same : order s w n = order s w m) : n = m := by
  have remainder : n % s = m % s := by
    rcases Nat.lt_trichotomy (n % s) (m % s) with less | equal | greater
    · have h := before hs hn less
      rw [same] at h
      exact (Nat.not_lt_of_ge (Nat.le_add_right _ _) h).elim
    · exact equal
    · have h := before hs hm greater
      rw [← same] at h
      exact (Nat.not_lt_of_ge (Nat.le_add_right _ _) h).elim
  unfold order at same
  rw [remainder] at same
  have quotient : n / s = m / s := by omega
  have a := Nat.div_add_mod n s
  have b := Nat.div_add_mod m s
  rw [quotient, remainder] at a
  omega

theorem no_alias {s w n m : Nat} {first : Bool} (hs : 0 < s)
    (hn : n < s*w) (hm : m < s*w)
    (same : coreAt s w first n = coreAt s w first m) : n = m := by
  have a := in_bounds hs hn
  have b := in_bounds hs hm
  apply unique hs hn hm
  cases first <;> simp [coreAt, hn, hm] at same <;> omega

def counts (total threads site count : Nat) (whole : Bool) : Option (Nat × Nat) :=
  let kept := if whole then count * threads else count
  let ordinary := total - site * threads
  if threads = 0 ∨ total % threads ≠ 0 ∨ total ≤ site * threads ∨ total ≤ kept then none
  else some (total-kept, if whole then min ordinary (total-kept) else ordinary)

theorem partition {total threads site count use bill : Nat} {whole : Bool}
    (h : counts total threads site count whole = some (use,bill)) :
    0 < use ∧ use + (if whole then count * threads else count) = total ∧
    0 < bill ∧ bill ≤ total - site * threads := by
  cases whole <;> simp [counts] at h ⊢ <;> omega

theorem core_bill {total threads site count use bill : Nat}
    (h : counts total threads site count true = some (use,bill)) :
    bill = min use (total - site * threads) := by
  simp [counts] at h
  omega

theorem thread_bill {total threads site count use bill : Nat}
    (h : counts total threads site count false = some (use,bill)) :
    bill = total - site * threads := by
  simp [counts] at h
  omega

/-- Intersecting again with the step's own allowance can never restore
a CPU that the job was required to leave to the system. -/
theorem confinement {cpu : Nat} {reserved allowed selected : Nat → Prop}
    (inside : ∀ c, selected c → allowed c)
    (apart : ∀ c, reserved c → ¬allowed c)
    (system : reserved cpu) : ¬selected cpu :=
  fun grant => apart cpu system (inside cpu grant)

end Purr.Specialization
