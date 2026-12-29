/-!
# Measured resource accounting

The energy counter is cumulative and belongs to a physical device. The
interval caller has already checked sole ownership. A clock gap, backwards
counter or missing endpoint must never become a fabricated measurement.
The reported memory pair must come from one actual observation.
-/

namespace Purr.UsageAccounting

def interval (before after elapsed : Nat) : Option Nat :=
  if 0 < elapsed ∧ elapsed ≤ 5000000 ∧ before ≤ after then some (after - before) else none

theorem measured_iff {b a t n : Nat} :
    interval b a t = some n ↔ 0 < t ∧ t ≤ 5000000 ∧ b + n = a := by
  unfold interval
  split <;> simp <;> omega

theorem add_intervals {a b c t u i j : Nat}
    (x : interval a b t = some i) (y : interval b c u = some j) :
    a + (i + j) = c := by
  have h := measured_iff.mp x
  have k := measured_iff.mp y
  omega

theorem refuse_reset {b a t : Nat} (reset : a < b) : interval b a t = none := by
  unfold interval
  split <;> simp_all <;> omega

def peak (a f x y : Nat) : Nat × Nat :=
  if a + f < x + y ∨ (a + f = x + y ∧ a < x) then (x, y) else (a, f)

theorem peak_observed (a f x y : Nat) :
    peak a f x y = (a, f) ∨ peak a f x y = (x, y) := by
  unfold peak
  split <;> simp

theorem peak_is_maximum (a f x y : Nat) :
    (peak a f x y).1 + (peak a f x y).2 = max (a + f) (x + y) := by
  unfold peak
  split <;> simp <;> omega

theorem peak_order_independent (a f x y : Nat) : peak a f x y = peak x y a f := by
  unfold peak
  split <;> split <;> simp <;> omega

end Purr.UsageAccounting
