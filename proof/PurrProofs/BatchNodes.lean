/-!
# Node eligibility and readiness

Each requested dimension is a lower bound on a single configured node.
Ready observations are tied to an attempt, separately from these bounds.
-/

namespace Purr.BatchNodes

structure Limits where
  sockets : Nat
  cores : Nat
  threads : Nat
  disk : Nat

def fits (minimum capacity : Limits) : Bool :=
  decide (minimum.sockets ≤ capacity.sockets ∧ minimum.cores ≤ capacity.cores ∧
    minimum.threads ≤ capacity.threads ∧ minimum.disk ≤ capacity.disk)

theorem dimensions {req node : Limits} :
    fits req node = true ↔ req.sockets ≤ node.sockets ∧ req.cores ≤ node.cores ∧
      req.threads ≤ node.threads ∧ req.disk ≤ node.disk := by
  simp [fits]

theorem monotone {req node larger : Limits}
    (accepted : fits req node = true) (more : fits node larger = true) :
    fits req larger = true := by
  simp only [dimensions] at *
  omega

theorem every_node {req : Limits} {nodes : List Limits}
    (ok : nodes.all (fits req) = true) (node : Limits) (selected : node ∈ nodes) :
    req.sockets ≤ node.sockets ∧ req.cores ≤ node.cores ∧
    req.threads ≤ node.threads ∧ req.disk ≤ node.disk :=
  dimensions.mp (List.all_eq_true.mp ok node selected)

/-- One slot per node. A missing reply, stale generation or terminal
attempt cannot satisfy the client-side readiness decision. -/
def ready (observed current : Nat) (live : Bool) (answers : List (Option Nat)) : Bool :=
  live && observed == current && !answers.isEmpty && answers.all (· == some observed)

theorem all_current {observed current : Nat} {live : Bool} {answers : List (Option Nat)}
    (ok : ready observed current live answers = true) :
    live = true ∧ observed = current ∧ answers ≠ [] ∧ ∀ a ∈ answers, a = some current := by
  simp [ready] at ok
  obtain ⟨⟨⟨running, same⟩, nonempty⟩, all⟩ := ok
  exact ⟨running,same,nonempty,same ▸ all⟩

def coresFor (tasks devices minimum threads : Nat) : Nat :=
  (max (max tasks devices) minimum + threads - 1) / threads

/-- The computed whole-core floor is necessary and sufficient. The input
    bounds are logical CPU counts, after any task or GPU multiplication. -/
theorem processor_floor {tasks devices minimum threads k : Nat} (positive : threads > 0) :
    coresFor tasks devices minimum threads ≤ k ↔
    tasks ≤ k * threads ∧ devices ≤ k * threads ∧ minimum ≤ k * threads := by
  have h : (max (max tasks devices) minimum + threads - 1) / threads < k + 1 ↔
      max (max tasks devices) minimum + threads - 1 < (k + 1) * threads :=
    Nat.div_lt_iff_lt_mul positive
  rw [Nat.add_mul, Nat.one_mul] at h
  unfold coresFor
  omega

end Purr.BatchNodes
