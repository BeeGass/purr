/-!
# A whole-device clearance gate

The trusted readback program supplies the physical counts. The scheduler
checks the complete identity, zeroed memory, mappings and remaining clients
before releasing a node. These predicates assume honest measured counts.
-/
namespace Purr.GpuScrub

def cleared (capacity examined dirty clients mappings : Nat) : Bool :=
  decide (0 < capacity ∧ examined = capacity ∧ dirty = 0 ∧ clients = 0 ∧ mappings = 0)

structure Identity where
  machine : Nat
  node : Nat
  device : Nat
  major : Nat
  minor : Nat
  uid : Nat
  job : Nat
  attempt : Nat
  generation : Nat
  action : Nat
  challenge : Nat
  deriving DecidableEq

structure Proof where
  identity : Identity
  examined : Nat
  dirty : Nat
  clients : Nat
  mappings : Nat

def permit (want : Identity) (capacity : Nat) (p : Proof) : Bool :=
  decide (want = p.identity) && cleared capacity p.examined p.dirty p.clients p.mappings

theorem requires_whole_device {want : Identity} {capacity : Nat} {p : Proof}
    (h : permit want capacity p = true) :
    want = p.identity ∧ 0 < capacity ∧ p.examined = capacity ∧ p.dirty = 0 ∧
    p.clients = 0 ∧ p.mappings = 0 := by
  simpa [permit, cleared] using h

theorem other_generation {want : Identity} {p : Proof}
    (h : want.generation ≠ p.identity.generation) (size : Nat) :
    permit want size p = false := by
  have ne : want ≠ p.identity := fun eq => h (congrArg Identity.generation eq)
  simp [permit, ne]

theorem other_user {want : Identity} {p : Proof}
    (h : want.uid ≠ p.identity.uid) (size : Nat) :
    permit want size p = false := by
  have ne : want ≠ p.identity := fun eq => h (congrArg Identity.uid eq)
  simp [permit, ne]

theorem partial_coverage {capacity examined : Nat} (h : examined < capacity)
    (dirty clients mappings : Nat) :
    cleared capacity examined dirty clients mappings = false := by
  simp [cleared, Nat.ne_of_lt h]

theorem retained_mapping {mappings : Nat} (h : 0 < mappings)
    (capacity examined dirty clients : Nat) :
    cleared capacity examined dirty clients mappings = false := by
  simp [cleared, Nat.ne_of_gt h]

end Purr.GpuScrub
