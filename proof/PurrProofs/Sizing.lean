/-!
# Bounds for an explicitly authorized memory reduction

Quantities are integer MiB. All claims are relative to observed peaks.
Nothing here bounds a future workload's demand.
-/

namespace Purr.Sizing

def proposal (asked base peak : Nat) : Nat :=
  max (max base ((asked + 1) / 2)) (peak + max ((peak + 1) / 2) 128)

def reduction (asked base peak runs : Nat) (blocked : Bool) : Option Nat :=
  if blocked = true ∨ runs < 5 ∨ base = 0 ∨ peak = 0 ∨ 2 * peak ≥ asked then none
  else if proposal asked base peak < asked then some (proposal asked base peak)
  else none

theorem bounds {asked base peak runs result : Nat} {blocked : Bool}
    (ok : reduction asked base peak runs blocked = some result) :
    blocked = false ∧ 5 ≤ runs ∧ 0 < base ∧ 0 < peak ∧ 2 * peak < asked ∧
    result < asked ∧ base ≤ result ∧ asked ≤ 2 * result ∧
    3 * peak ≤ 2 * result ∧ peak + 128 ≤ result := by
  unfold reduction at ok
  split at ok
  · contradiction
  · rename_i h
    have off : blocked = false := by cases blocked <;> simp_all
    split at ok
    · rename_i smaller
      simp only [Option.some.injEq] at ok
      unfold proposal at ok smaller
      exact ⟨off, by omega⟩
    · contradiction

theorem least {asked base peak other : Nat} (floor : base ≤ other)
    (half : asked ≤ 2 * other) (margin : 3 * peak ≤ 2 * other)
    (room : peak + 128 ≤ other) : proposal asked base peak ≤ other := by
  unfold proposal
  omega

theorem blocked (asked base peak runs : Nat) : reduction asked base peak runs true = none := by
  simp [reduction]

theorem too_few (asked base peak runs : Nat) (veto : Bool) (few : runs < 5) :
    reduction asked base peak runs veto = none := by
  simp [reduction, few]

end Purr.Sizing
