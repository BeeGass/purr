/-!
# Decimal durations and finite selectors

The clock input is the sum in millionths of seconds, after decoding
the components and before the flag maps zero to its own sentinel.
Resolution describes membership, independent of result order.
-/

namespace Purr.Selectors

def seconds (ticks : Nat) : Nat := (ticks + 999999) / 1000000

def minutes (ticks : Nat) : Nat := (seconds ticks + 59) / 60

theorem seconds_le_iff (ticks bound : Nat) :
    seconds ticks ≤ bound ↔ ticks ≤ bound * 1000000 := by
  unfold seconds
  omega

theorem minutes_le_iff (ticks bound : Nat) :
    minutes ticks ≤ bound ↔ ticks ≤ bound * 60000000 := by
  unfold minutes seconds
  omega

theorem minute_zero (ticks : Nat) : minutes ticks = 0 ↔ ticks = 0 := by
  have h := minutes_le_iff ticks 0
  omega

theorem round_after_summing : minutes (3600000 + 56400000) = 1 ∧
    (seconds 3600000 + seconds 56400000 + 59) / 60 = 2 := by decide

/-- Independent exhaustive semantics. The client uses iterative retry. -/
def wild : List Char → List Char → Bool
  | [], word => word.isEmpty
  | '*' :: ps, [] => wild ps []
  | '*' :: ps, c :: cs => wild ps (c :: cs) || wild ('*' :: ps) cs
  | _ :: _, [] => false
  | p :: ps, c :: cs => (p == '?' || p == c) && wild ps cs
termination_by ps cs => ps.length + cs.length

def hit (pattern word : String) : Bool := wild pattern.toList word.toList

def resolve (names patterns : List String) : Option (List String) :=
  if patterns.isEmpty || !(patterns.all fun p => names.any (hit p)) then none
  else some (names.filter fun n => patterns.any fun p => hit p n)

theorem coverage {names patterns accepted : List String}
    (ok : resolve names patterns = some accepted) :
    patterns ≠ [] ∧ ∀ p ∈ patterns, ∃ n ∈ names, hit p n = true := by
  unfold resolve at ok
  split at ok
  · contradiction
  · rename_i good
    simpa using good

theorem no_widening {names patterns accepted : List String}
    (ok : resolve names patterns = some accepted) (n : String) :
    n ∈ accepted ↔ n ∈ names ∧ ∃ p ∈ patterns, hit p n = true := by
  unfold resolve at ok
  split at ok
  · contradiction
  · cases ok
    simp

theorem empty_refused (names : List String) : resolve names [] = none := by
  simp [resolve]

/-- An array consumes consecutive IDs by ordinal, even when its task
    indices are sparse. The upper bound itself is excluded. -/
def inAllocation (base count id : Nat) : Bool :=
  decide (base ≤ id ∧ id < base + count)

theorem ordinal_iff (base count id : Nat) :
    inAllocation base count id = true ↔ ∃ i < count, id = base + i := by
  simp only [inAllocation, decide_eq_true_eq]
  constructor
  · intro bounds
    exact ⟨id - base, by omega, by omega⟩
  · rintro ⟨i, hi, rfl⟩
    omega

/-- Restricting the candidate IDs before applying the same selector
    and viewer preserves every row in order, even after arbitrary purges.
    The store supplies the ordinal invariant for each selected row. -/
theorem array_rows {α : Type} (base count : Nat) (id : α → Nat)
    (keep : α → Bool) (jobs : List α)
    (assigned : ∀ j ∈ jobs, keep j = true → ∃ i < count, id j = base + i) :
    ((jobs.filter fun j => inAllocation base count (id j)).filter keep) =
      jobs.filter keep := by
  induction jobs with
  | nil => rfl
  | cons j tail ih =>
    have rest := ih fun x hx => assigned x (List.mem_cons_of_mem j hx)
    by_cases h : keep j = true
    · have inside := (ordinal_iff base count (id j)).mpr (assigned j (by simp) h)
      simp [inside, h, rest]
    · cases hi : inAllocation base count (id j) <;> simp [hi, h, rest]

end Purr.Selectors
