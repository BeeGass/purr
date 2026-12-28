/-!
# Managed GPU consent and finite reservations

This proof assumes a well-formed site policy and genuine, fresh broker
measurements. The broker is responsible for serializing reservations and
enforcing each attempt's limits.
-/
namespace Purr.GpuMode

/-- Modes 0 and 1 are ordinary. Modes 2 and 3 are MIG and MPS.
Workload zero means absent consent. -/
def permits (mode wanted offered owner caller : Nat) : Bool :=
  if mode < 2 then decide (wanted = 0)
  else decide (wanted ≠ 0 ∧ wanted = offered ∧ (mode = 2 ∨ mode = 3 ∧ owner = caller))

theorem no_implicit_sharing {mode offered owner caller : Nat} (managed : 2 ≤ mode) :
    permits mode 0 offered owner caller = false := by
  simp [permits, show ¬mode < 2 by omega]

theorem one_service_identity {wanted offered owner caller : Nat}
    (allowed : permits 3 wanted offered owner caller = true) :
    owner = caller ∧ wanted = offered ∧ wanted ≠ 0 := by
  simp [permits] at allowed
  omega

def admits (age busy free reserved percent memory threshold : Nat) : Bool :=
  decide (age ≤ 1000 ∧ busy ≤ threshold ∧ memory ≤ free ∧
          reserved ≤ 100 ∧ percent ≤ 100 - reserved)

theorem exact (age busy free reserved percent memory threshold : Nat) :
    admits age busy free reserved percent memory threshold = true ↔
    age ≤ 1000 ∧ busy ≤ threshold ∧ memory ≤ free ∧ reserved + percent ≤ 100 := by
  simp [admits]
  omega

theorem stale_refused {age : Nat} (busy free reserved percent memory threshold : Nat)
    (old : 1000 < age) :
    admits age busy free reserved percent memory threshold = false := by
  simp [admits, show ¬age ≤ 1000 by omega]

theorem checked_second {age busy free reserved first second memory threshold : Nat}
    (admitted : admits age busy free (reserved + first) second memory threshold = true) :
    reserved + first + second ≤ 100 := by
  have h := (exact _ _ _ _ _ _ _).mp admitted
  omega

theorem more_pressure_cannot_help {age busy free reserved percent memory threshold
    later busier less more : Nat}
    (old : age ≤ later) (loaded : busy ≤ busier)
    (smaller : less ≤ free) (held : reserved ≤ more)
    (no : admits age busy free reserved percent memory threshold = false) :
    admits later busier less more percent memory threshold = false := by
  simp [admits] at *
  omega

end Purr.GpuMode
