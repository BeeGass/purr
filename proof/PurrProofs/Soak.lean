/-!
# Node qualification

`unanimous` is the controller's per-stage rank gate. `certified` checks
a history of four stages per round with a fresh ticket for each stage.
A receipt is a pair of ticket and rank, after the measurement checks.
This model assumes those checks, authenticated membership and distinct
dispatch tickets. It does not assume the receipt list has no duplicates.
-/
namespace Purr.Soak

def unanimous (peers : Nat) (votes : List Nat) : Bool :=
  decide (0 < peers) && (List.range peers).all fun r => votes.contains r

theorem unanimous_iff (peers : Nat) (votes : List Nat) :
    unanimous peers votes = true ↔
    0 < peers ∧ ∀ r, r < peers → r ∈ votes := by
  simp [unanimous, List.all_eq_true, List.mem_range]

theorem repeated (peers r : Nat) (votes : List Nat) :
    unanimous peers (r :: r :: votes) = unanimous peers (r :: votes) := by
  apply Bool.eq_iff_iff.mpr
  simp [unanimous_iff]

abbrev Receipt := Nat × Nat
abbrev Stage := Nat × List Receipt

def counted (s : Stage) : List Nat :=
  (s.2.filter fun a => a.1 == s.1).map Prod.snd

theorem counted_iff (s : Stage) (r : Nat) :
    r ∈ counted s ↔ (s.1, r) ∈ s.2 := by
  simp [counted, List.mem_map]

def certified (peers rounds : Nat) (history : List Stage) : Bool :=
  decide (0 < rounds ∧ history.length = 4 * rounds) &&
    history.all fun s => unanimous peers (counted s)

theorem each_stage {peers rounds : Nat} {history : List Stage}
    (pass : certified peers rounds history = true) :
    0 < rounds ∧ history.length = 4 * rounds ∧
    ∀ s ∈ history, ∀ r, r < peers → (s.1, r) ∈ s.2 := by
  simp only [certified, Bool.and_eq_true, decide_eq_true_eq, List.all_eq_true,
    unanimous_iff, counted_iff] at pass
  exact ⟨pass.1.1, pass.1.2, fun s hs => (pass.2 s hs).2⟩

theorem stale_cannot_replace_missing {peers rounds r : Nat} {history : List Stage}
    {s : Stage} (occurs : s ∈ history) (inside : r < peers) (absent : (s.1, r) ∉ s.2) :
    certified peers rounds history = false := by
  cases h : certified peers rounds history with
  | false => rfl
  | true => exact False.elim (absent ((each_stage h).2.2 s occurs r inside))

theorem restart_needs_all_stages (peers rounds : Nat) :
    certified peers rounds [] = false := by
  simp [certified]
  omega

end Purr.Soak
