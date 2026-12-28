/-!
# Expiring hints and destination selection

The inputs are nonnegative milliseconds. A sample can be ahead of the
reader by at most one second. The monotonic floor includes transit age at
receipt and elapsed time since receipt. An estimate is an input produced
by a separate, strict local check. A summary cannot produce one.
-/

namespace Purr.SiteSummary

def age (now observed floorMs : Nat) : Option Nat :=
  let elapsed := max (now - observed) floorMs
  if observed ≤ now + 1000 ∧ elapsed < 6000 then some elapsed else none

theorem fresh_iff {now seen floorMs elapsed : Nat} :
    age now seen floorMs = some elapsed ↔
      seen ≤ now + 1000 ∧ now < seen + 6000 ∧ floorMs < 6000 ∧
      elapsed = max (now - seen) floorMs := by
  unfold age
  dsimp only
  split
  · simp only [Option.some.injEq]
    omega
  · rename_i refused
    constructor
    · intro impossible
      contradiction
    · rintro ⟨clock, wall, lower, _⟩
      exact False.elim (refused ⟨clock, by omega⟩)

theorem monotonic_expiry (now seen floorMs : Nat) (late : 6000 ≤ floorMs) :
    age now seen floorMs = none := by
  unfold age
  dsimp only
  split <;> first | rfl | omega

theorem future_rejected (now seen floorMs : Nat) (early : now + 1000 < seen) :
    age now seen floorMs = none := by
  simp [age, Nat.not_le.mpr early]

/-- A binding is immutable. Only strict offers participate in the order
induced by estimates and hints. The order itself can be arbitrary. -/
def target (bound : Option Nat) (ranked : List Nat) (strict : Nat → Bool) : Option Nat :=
  bound.or (ranked.find? strict)

theorem immutable (site : Nat) (ranked : List Nat) (strict : Nat → Bool) :
    target (some site) ranked strict = some site := rfl

theorem strict_only {ranked : List Nat} {strict : Nat → Bool} {site : Nat}
    (chosen : target none ranked strict = some site) :
    strict site = true := by
  exact List.find?_some chosen

theorem no_offer (ranked : List Nat) : target none ranked (fun _ => false) = none := by
  simp [target]

end Purr.SiteSummary
