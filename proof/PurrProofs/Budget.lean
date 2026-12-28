/-!
# Shared resource budgets

Each dimension of each applicable site domain must cover the larger of
the mandatory floor and the job's request. This proves the minimal charge
and the conservation rule at each point of a reservation interval.
-/

namespace Purr.Budget

def charge (limit base request : Nat) : Option Nat :=
  if max base request ≤ limit then some (max base request) else none

theorem feasible {limit base request n : Nat} (h : charge limit base request = some n) :
    base ≤ n ∧ request ≤ n ∧ n ≤ limit := by
  unfold charge at h
  split at h <;> simp_all <;> omega

theorem least {limit base request n : Nat} (h : charge limit base request = some n)
    (other : Nat) (hb : base ≤ other) (hr : request ≤ other) : n ≤ other := by
  unfold charge at h
  split at h <;> simp_all <;> omega

theorem refused_iff {limit base request : Nat} :
    charge limit base request = none ↔ limit < base ∨ limit < request := by
  unfold charge
  split <;> simp <;> omega

/-- A learned peak may raise the charge. It cannot discount either an
explicit user request or a mandatory site floor. -/
theorem learned_charge {limit floor request peak fee : Nat}
    (ok : charge limit floor (max request peak) = some fee) :
    floor ≤ fee ∧ request ≤ fee ∧ peak ≤ fee ∧ fee ≤ limit ∧
    ∀ other, floor ≤ other → request ≤ other → peak ≤ other → fee ≤ other := by
  have safe := feasible ok
  refine ⟨safe.1, by omega, by omega, safe.2.2, ?_⟩
  intro other hf hr hp
  exact least ok other hf (by omega)

/-- Granting a claim and later releasing it preserves all previous commitments. -/
theorem reserve_return {limit used base request n : Nat} (valid : used ≤ limit)
    (h : charge (limit - used) base request = some n) :
    used + n ≤ limit ∧ limit - (used + n) + n = limit - used := by
  have bound := (feasible h).2.2
  omega

/-- The pool index may include a resource, domain and time point. -/
theorem every_pool {ι : Type} (limit used base request granted : ι → Nat)
    (valid : ∀ i, used i ≤ limit i)
    (checked : ∀ i, charge (limit i - used i) (base i) (request i) = some (granted i)) :
    ∀ i, used i + granted i ≤ limit i ∧ base i ≤ granted i ∧ request i ≤ granted i := by
  intro i
  obtain ⟨hb, hr, _⟩ := feasible (checked i)
  exact ⟨(reserve_return (valid i) (checked i)).1, hb, hr⟩

end Purr.Budget
