/-!
# Finding a maximum safe grant

Assume a monotone prefix of feasible durations, ending at `room` milliseconds.
The full grant and minimum are probed first. Every interior probe strictly
reduces the width of the interval. The proof does not assume that a placement
heuristic has a monotone success set.
-/
namespace Purr.Flexible

def bisect (lo hi room : Nat) : Nat :=
  if lo + 1 < hi then
    let mid := lo + (hi - lo) / 2
    if mid ≤ room then bisect mid hi room else bisect lo mid room
  else lo
termination_by hi - lo
decreasing_by all_goals omega

theorem bisect_exact (lo hi room : Nat) (lower : lo ≤ room) (upper : room < hi) :
    bisect lo hi room = room := by
  rw [bisect]
  split
  · dsimp only
    split
    · exact bisect_exact _ _ _ (by omega) upper
    · exact bisect_exact _ _ _ lower (by omega)
  · omega
termination_by hi - lo
decreasing_by all_goals omega

def grant (minimum cap room : Nat) : Option Nat :=
  if cap < minimum then none
  else if cap ≤ room then some cap
  else if room < minimum then none
  else some (bisect minimum cap room)

theorem grant_exact (minimum cap room : Nat) :
    grant minimum cap room =
      if minimum ≤ min cap room then some (min cap room) else none := by
  unfold grant
  split
  · rw [ite_eq_right (by omega)]
  split
  · rw [ite_eq_left (by omega), Nat.min_eq_left (by omega)]
  split
  · rw [ite_eq_right (by omega)]
  rw [bisect_exact _ _ _ (by omega) (by omega), ite_eq_left (by omega), Nat.min_eq_right (by omega)]

theorem longest {minimum cap room chosen : Nat}
    (ok : grant minimum cap room = some chosen) :
    minimum ≤ chosen ∧ chosen ≤ cap ∧ chosen ≤ room ∧
    ∀ n, n ≤ cap → n ≤ room → n ≤ chosen := by
  rw [grant_exact] at ok
  split at ok
  · obtain rfl := Option.some.inj ok
    exact ⟨by omega, by omega, by omega, fun _ h₁ h₂ => Nat.le_min.mpr ⟨h₁, h₂⟩⟩
  · contradiction

end Purr.Flexible
