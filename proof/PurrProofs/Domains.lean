/-!
# Hard domain bounds

A layer partitions the eligible nodes by a unique feature. To search for
a grant using at most k groups out of n, enumerate maximal k-subsets.
Any smaller feasible set can be extended by taking exactly the missing
number of groups from its complement. Repeat for each requested layer.
-/
namespace Purr.Domains

def width (groups maximum : Nat) : Nat := min groups maximum

theorem no_relaxation {groups maximum selected : Nat}
    (in_alternative : selected ≤ width groups maximum) :
    selected ≤ groups ∧ selected ≤ maximum := by
  unfold width at *
  omega

theorem covers {α : Type} (chosen remaining : List α) (cap : Nat)
    (fits : chosen.length ≤ cap) :
    let n := width (chosen.length + remaining.length) cap
    let extension := chosen ++ remaining.take (n - chosen.length)
    extension.length = n ∧ chosen.Sublist extension := by
  dsimp only
  constructor
  · simp only [List.length_append, List.length_take, width]
    omega
  · exact List.sublist_append_left _ _

theorem intersection {α β : Type} (nodes : List α) (classify : α → Option β)
    (groups : List β) [DecidableEq β] (granted : List α)
    (inside : ∀ x ∈ granted, x ∈ nodes.filter (fun a =>
      (classify a).any (fun v => groups.contains v))) :
    ∀ x ∈ granted, x ∈ nodes ∧ ∃ v ∈ groups, classify x = some v := by
  intro x hx
  obtain ⟨mem,ok⟩ := List.mem_filter.mp (inside x hx)
  refine ⟨mem, ?_⟩
  cases status : classify x with
  | none => simp [status] at ok
  | some v =>
    refine ⟨v, ?_, rfl⟩
    simpa [status] using ok

end Purr.Domains
