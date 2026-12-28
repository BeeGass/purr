/-!
# The bounds of an isolated site policy

Resource charges are natural numbers. The byte count is already checked
before subtraction. Every program output except the exact word one has no
authority to grant admission.
-/
namespace Purr.Policy

def fits (slots bytes count used more : Nat) : Bool :=
  decide (count < slots ∧ used ≤ bytes ∧ more ≤ bytes - used)

theorem fits_exact (slots bytes count used more : Nat) :
    fits slots bytes count used more = true ↔
    count + 1 ≤ slots ∧ used + more ≤ bytes := by
  simp [fits]
  omega

theorem no_wrap {slots bytes count used more maxWord : Nat}
    (bounded : bytes ≤ maxWord)
    (accepted : fits slots bytes count used more = true) :
    used + more ≤ maxWord := by
  have h := (fits_exact _ _ _ _ _).mp accepted
  omega

theorem charge_rewrite {slots bytes count used small large : Nat}
    (grows : small ≤ large) (full : fits slots bytes count used small = false) :
    fits slots bytes count used large = false := by
  simp [fits] at *
  omega

def decision (word : Int) : Option Bool :=
  if word = 1 then some true else if word = 0 then some false else none

theorem only_one (word : Int) : decision word = some true ↔ word = 1 := by
  by_cases h : word = 1 <;> by_cases z : word = 0 <;> simp_all [decision]

theorem explicit_zero (word : Int) : decision word = some false ↔ word = 0 := by
  by_cases h : word = 1 <;> by_cases z : word = 0 <;> simp_all [decision]

theorem malformed {word : Int} (h : word ≠ 1) (z : word ≠ 0) :
    decision word = none := by
  simp [decision, h, z]

/-- The profile stands for all four static fields together. -/
def eligible (mask : Option (List (Nat × Nat))) (node profile : Nat) : Bool :=
  match mask with
  | none => true
  | some permits => decide ((node,profile) ∈ permits)

theorem filtering_only_narrows (pool : List (Nat × Nat)) (test : Nat × Nat → Bool)
    (node profile : Nat) :
    eligible (some (pool.filter test)) node profile = true ↔
    eligible (some pool) node profile = true ∧ test (node,profile) = true := by
  simp [eligible]

theorem excluded_stays_out (pool : List (Nat × Nat)) (test : Nat × Nat → Bool)
    {node profile : Nat} (denied : (node,profile) ∉ pool) :
    eligible (some (pool.filter test)) node profile = false := by
  simp [eligible, denied]

theorem static_and_live (pool : List (Nat × Nat)) (node profile : Nat)
    (available satisfies : Bool)
    (placed : (eligible (some pool) node profile && available && satisfies) = true) :
    (node,profile) ∈ pool ∧ available = true ∧ satisfies = true := by
  simp [eligible] at placed
  exact ⟨placed.1.1, placed.1.2, placed.2⟩

end Purr.Policy
