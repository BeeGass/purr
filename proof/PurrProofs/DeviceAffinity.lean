/-!
# PCI path arithmetic and eligible port selection

Distances count edges after removing a common prefix. When the elements
are switch identifiers, the last common switch itself is traversed once.
The same physical endpoint is handled by the caller before this calculation.
Port preference here is for two otherwise equivalent ports, with A first
in the stable name ordering.
-/

namespace Purr.DeviceAffinity

def extra (shared : Nat) (switches : Bool) : Nat :=
  if switches && decide (0 < shared) then 1 else 0

def distance (a b shared : Nat) (switches : Bool) : Option Nat :=
  let n := a - shared + (b - shared) + extra shared switches
  if shared ≤ a ∧ shared ≤ b ∧ n ≤ 65535 then some n else none

theorem exact_distance {a b k n : Nat} {s : Bool} :
    distance a b k s = some n ↔ k ≤ a ∧ k ≤ b ∧ n ≤ 65535 ∧
      n + 2 * k = a + b + extra k s := by
  unfold distance
  dsimp only
  split <;> simp <;> omega

theorem symmetric (a b k : Nat) (s : Bool) :
    distance a b k s = distance b a k s := by
  unfold distance
  simp only [Nat.add_comm (a - k) (b - k)]
  split <;> split <;> first | rfl | omega

theorem common_switch_once {a b k n : Nat} (positive : 0 < k)
    (h : distance a b k true = some n) :
    n + 2 * k = a + b + 1 := by
  have total := (exact_distance.mp h).2.2.2
  simpa [extra, positive] using total

def choose (a b : Nat) (openA openB : Bool) : Option Nat :=
  if openA && (!openB || decide (a ≤ b)) then some 0
  else if openB then some 1 else none

theorem allowed_and_nearest {a b : Nat} {x y : Bool} :
    (choose a b x y = some 0 ↔ x = true ∧ (y = false ∨ a ≤ b)) ∧
    (choose a b x y = some 1 ↔ y = true ∧ (x = false ∨ b < a)) ∧
    (choose a b x y = none ↔ x = false ∧ y = false) := by
  cases x <;> cases y <;> by_cases h : a ≤ b <;> simp [choose, h] <;> omega

end Purr.DeviceAffinity
