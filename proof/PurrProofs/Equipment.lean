/-!
# Hardware power policy

Half-open daily windows may span midnight. `clock_distance` relates
the executable two-branch test to a forward distance on a 1440-minute
clock. `bounded` proves the preserved initial cap remains an upper
bound through arbitrary transitions. The physical driver is separate.
-/

namespace Purr.Equipment

def active (start stop t : Nat) : Bool :=
  decide (start < 1440 ∧ stop < 1440 ∧ t < 1440 ∧
    if start ≤ stop then start ≤ t ∧ t < stop else start ≤ t ∨ t < stop)

def distance (start t : Nat) : Nat :=
  if start ≤ t then t - start else 1440 + t - start

theorem clock_distance {start stop t : Nat} (hs : start < 1440)
    (he : stop < 1440) (ht : t < 1440) :
    active start stop t = true ↔ distance start t < distance start stop := by
  simp only [active, decide_eq_true_eq, distance]
  repeat' split
  all_goals omega

theorem exclusive_end (start stop : Nat) : active start stop stop = false := by
  simp only [active, decide_eq_false_iff_not]
  split <;> omega

def cap (old base peak : Nat) : Nat :=
  let watts := if peak = 0 then base else peak
  if watts = 0 then old else min old (watts * 1000000)

theorem bounded (old base peak : Nat) : cap old base peak ≤ old := by
  simp only [cap]
  repeat' split
  all_goals omega

theorem peak_tightens {base peak : Nat} (old : Nat)
    (h : base = 0 ∨ peak ≤ base) :
    cap old base peak ≤ cap old base 0 := by
  simp only [cap]
  repeat' split
  all_goals omega

theorem zero_preserves (old : Nat) : cap old 0 0 = old := by simp [cap]

/-- A complete block on every selected node, or refusal. -/
def attach (each nodes free : Nat) : Option Nat :=
  if 0 < each * nodes ∧ each * nodes ≤ free then some (each * nodes) else none

theorem attach_exact {each nodes free count : Nat} :
    attach each nodes free = some count ↔
    0 < count ∧ count = each * nodes ∧ count ≤ free := by
  unfold attach
  split
  · simp only [Option.some.injEq]
    omega
  · constructor
    · intro contra
      contradiction
    · intro h
      omega

theorem max_width {each free nodes : Nat} (positive : 0 < each) (nonempty : 0 < nodes) :
    attach each nodes free = some (each * nodes) ↔ nodes ≤ free / each := by
  rw [attach_exact, Nat.le_div_iff_mul_le positive, Nat.mul_comm nodes each]
  simp [Nat.mul_pos positive nonempty]

theorem conserves {each nodes count used capacity : Nat} (fits : used ≤ capacity)
    (ok : attach each nodes (capacity - used) = some count) :
    used + count ≤ capacity ∧ (capacity - (used + count)) + count = capacity - used := by
  have h := attach_exact.mp ok
  omega

theorem split_grant (base extra wanted : Nat) (fits : wanted ≤ base + extra) :
    min wanted base + (wanted - base) = wanted ∧ wanted - base ≤ extra := by
  omega

end Purr.Equipment
