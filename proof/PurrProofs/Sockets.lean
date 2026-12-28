/-!
# Physical package capacity

A position in a package contributes `threads` usable logical CPUs. The
controller and shepherd compute each package separately. The scheduler may
round up a task's CPU requirement to enforce core isolation before this test.
-/

namespace Purr.Sockets

def top : Nat := 4294967295

def allowed (maximum : Nat) : Nat := if maximum = 0 then top else maximum

def capacity (free threads width maximum : Nat) : Nat :=
  if threads = 0 ∨ width = 0 then 0
  else min (allowed maximum) (free * threads / width)

def units (tasks threads width : Nat) : Nat :=
  (tasks * width + threads - 1) / threads

def needed (tasks threads width maximum : Nat) : Option Nat :=
  if threads = 0 ∨ width = 0 ∨ tasks > allowed maximum ∨ units tasks threads width > top
  then none else some (units tasks threads width)

theorem rounds {tasks free threads width : Nat} (ht : 0 < threads) :
    units tasks threads width ≤ free ↔ tasks * width ≤ free * threads := by
  have h : (tasks * width + threads - 1) / threads < free + 1 ↔
      tasks * width + threads - 1 < (free + 1) * threads := Nat.div_lt_iff_lt_mul ht
  rw [Nat.add_mul, Nat.one_mul] at h
  unfold units
  omega

theorem capacity_iff {tasks free threads width maximum : Nat}
    (ht : 0 < threads) (hw : 0 < width) :
    tasks ≤ capacity free threads width maximum ↔
    tasks ≤ allowed maximum ∧ units tasks threads width ≤ free := by
  unfold capacity
  rw [ite_eq_right (by omega), Nat.le_min, Nat.le_div_iff_mul_le hw, rounds ht]

theorem allocates {tasks free threads width maximum : Nat}
    (ht : 0 < threads) (hw : 0 < width) (size : free ≤ top) :
    tasks ≤ capacity free threads width maximum ↔
    ∃ n, needed tasks threads width maximum = some n ∧ n ≤ free := by
  rw [capacity_iff ht hw]
  unfold needed
  split
  · simp
    omega
  · simp only [Option.some.injEq, exists_eq_left']
    omega

/-- More CPU freedom on another package cannot make an individual cap disappear. -/
theorem local_cap {tasks free threads width maximum : Nat}
    (pos : 0 < maximum) (fits : tasks ≤ capacity free threads width maximum) :
    tasks ≤ maximum := by
  unfold capacity allowed at fits
  split at fits
  · omega
  · split at fits <;> omega

/-- The aggregate capacity is sufficient exactly when a split respecting
both independent package budgets exists. -/
theorem two_packages {a b tasks : Nat} :
    tasks ≤ a + b ↔ ∃ x y, x + y = tasks ∧ x ≤ a ∧ y ≤ b := by
  constructor
  · intro h
    exact ⟨min tasks a, tasks - min tasks a, by omega, by omega, by omega⟩
  · rintro ⟨x, y, total, first, second⟩
    omega

/-- The normalized node-wide request cannot be twice charged, and
matching equal groups leaves no surplus device. -/
theorem normalized {packages per total : Nat} (positive : 0 < packages)
    (exactCount : total = per * packages) :
    total / packages = per ∧ total % packages = 0 := by
  rw [exactCount, Nat.mul_div_cancel _ positive, Nat.mul_mod_left]
  exact ⟨rfl, rfl⟩

end Purr.Sockets
