/-!
# Releases on a counterfactual timeline

Times are nonnegative milliseconds. The demand is measured once, independently
of the starting time in each simulated schedule. A missing observation never
stands for a successful zero-length job.
-/

namespace Purr.Timeline

def release (top start : Nat) (observed : Option Nat) (limit : Nat) : Nat × Bool :=
  (min top (start + min (observed.getD top) limit),
   observed.isNone || decide (observed.getD top > limit))

theorem bounded (top start limit : Nat) (observed : Option Nat) (hs : start ≤ top) :
    start ≤ (release top start observed limit).1 ∧
    (release top start observed limit).1 ≤ min top (start + limit) := by
  simp only [release]
  omega

theorem exact (top start ran limit : Nat) (within : ran ≤ limit)
    (room : start + ran ≤ top) :
    release top start (some ran) limit = (start + ran, false) := by
  simp [release, Nat.min_eq_right room, Nat.min_eq_left within, Nat.not_lt.mpr within]

theorem clipped (top start ran limit : Nat) (long : limit < ran) :
    release top start (some ran) limit = (min top (start + limit), true) := by
  simp [release, Nat.min_eq_right (Nat.le_of_lt long), long]

theorem missing (top start limit : Nat) (cap : limit ≤ top) :
    release top start none limit = (min top (start + limit), true) := by
  simp [release, Nat.min_eq_right cap]

/-- Starting later shifts an uncapped completion by the same amount.
An old finish time cannot be substituted for the candidate release. -/
theorem shift {top start lag ran limit : Nat} (within : ran ≤ limit)
    (room : start + lag + ran ≤ top) :
    (release top (start + lag) (some ran) limit).1 =
      (release top start (some ran) limit).1 + lag := by
  rw [exact _ _ _ _ within room, exact _ _ _ _ within (by omega)]
  simp only
  omega

/-- The first admissible instant on a single busy slot respects both the
actual alternative release and an independently recorded closed interval. -/
def next (ready free resume : Nat) := max ready (max free resume)

theorem earliest {ready free resume t : Nat} :
    next ready free resume ≤ t ↔ ready ≤ t ∧ free ≤ t ∧ resume ≤ t := by
  unfold next
  omega

theorem no_overlap {ready start ran limit resume top : Nat}
    (within : ran ≤ limit) (room : start + ran ≤ top) :
    start + ran ≤ next ready (release top start (some ran) limit).1 resume := by
  rw [exact _ _ _ _ within room]
  unfold next
  simp only
  omega

/-- When two adjacent observation windows meet, a grant crossing the
boundary contributes the same elapsed time as a single observation. -/
def held (start stop lo hi : Nat) : Nat := min hi stop - max lo start

theorem adjacent {start stop lo mid hi : Nat} (a : lo ≤ mid) (b : mid ≤ hi) :
    held start stop lo mid + held start stop mid hi = held start stop lo hi := by
  unfold held
  omega

end Purr.Timeline
