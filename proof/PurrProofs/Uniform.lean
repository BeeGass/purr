/-!
# Static fit on a uniform partition

All candidate nodes have the same empty-node task capacity. There are no
required nodes, exclusions, devices, placement constraints or topology rules.
The result concerns static admission only. Live placement uses the normal
calendar, reservation, device, licence and accounting tests.
-/

namespace Purr.Uniform

def needed (minimum tasks perNode : Nat) : Nat :=
  max minimum ((tasks + perNode - 1) / perNode)

theorem fits_iff {minimum tasks perNode nodes : Nat} (positive : 0 < perNode) :
    needed minimum tasks perNode ≤ nodes ↔
      minimum ≤ nodes ∧ tasks ≤ nodes * perNode := by
  have h : (tasks + perNode - 1) / perNode < nodes + 1 ↔
      tasks + perNode - 1 < (nodes + 1) * perNode := Nat.div_lt_iff_lt_mul positive
  rw [Nat.add_mul, Nat.one_mul] at h
  unfold needed
  omega

theorem minimal {minimum tasks perNode : Nat} (positive : 0 < perNode) :
    let k := needed minimum tasks perNode
    minimum ≤ k ∧ tasks ≤ k * perNode ∧
      ∀ n, minimum ≤ n → tasks ≤ n * perNode → k ≤ n := by
  let k := needed minimum tasks perNode
  have lo := (fits_iff (minimum := minimum) (tasks := tasks) positive).mp (Nat.le_refl k)
  exact ⟨lo.1, lo.2, fun n first room => (fits_iff positive).mpr ⟨first, room⟩⟩

theorem feasible_iff {minimum maximum tasks perNode available : Nat}
    (positive : 0 < perNode) :
    needed minimum tasks perNode ≤ min maximum available ↔
    ∃ k, minimum ≤ k ∧ tasks ≤ k * perNode ∧ k ≤ maximum ∧ k ≤ available := by
  constructor
  · intro h
    obtain ⟨lo, room, _⟩ := minimal (minimum := minimum) (tasks := tasks) positive
    exact ⟨_, lo, room, Nat.le_min.mp h⟩
  · rintro ⟨k, lo, room, hi, count⟩
    exact Nat.le_trans ((fits_iff positive).mpr ⟨lo, room⟩) (Nat.le_min.mpr ⟨hi, count⟩)

end Purr.Uniform
