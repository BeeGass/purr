/-!
# Returning a worker to service

The transport and controller supply the observed identity. A positive
acknowledgement is evidence from a trusted backend, not a proof about
physical memory. Disposable applications never take the reuse transition.
-/

namespace Purr.WarmPool

structure Owner where
  uid : Nat
  scope : String
  account : String
  deriving DecidableEq

structure Fence where
  owner : Owner
  job : Nat
  attempt : Nat
  request : Nat
  challenge : Nat
  deriving DecidableEq

def permits (expected observed : Fence) (clean : Bool) : Bool :=
  clean && decide (expected = observed)

theorem permits_iff (expected observed : Fence) (clean : Bool) :
    permits expected observed clean = true ↔ clean = true ∧ expected = observed := by
  simp [permits]

theorem tenant_fence {expected observed : Fence} (other : expected.owner ≠ observed.owner)
    (clean : Bool) : permits expected observed clean = false := by
  have distinct : expected ≠ observed := fun h => other (congrArg Fence.owner h)
  simp [permits, distinct]

theorem stale_attempt {expected observed : Fence}
    (old : observed.attempt < expected.attempt) (clean : Bool) :
    permits expected observed clean = false := by
  have distinct : expected ≠ observed := by
    rintro rfl
    exact Nat.lt_irrefl _ old
  simp [permits, distinct]

theorem wrong_challenge {expected observed : Fence}
    (stale : expected.challenge ≠ observed.challenge) (clean : Bool) :
    permits expected observed clean = false := by
  have distinct : expected ≠ observed := fun h => stale (congrArg Fence.challenge h)
  simp [permits, distinct]

inductive State where
  | ready (owner : Owner)
  | pending (expected : Fence)
  | retired
  deriving DecidableEq

inductive Action where
  | call (stamp : Fence)
  | reset (observed : Fence) (ok : Bool)
  | fault

def step (s : State) (a : Action) : State :=
  match s, a with
  | .ready tenant, .call f => if tenant = f.owner then .pending f else .retired
  | .pending f, .reset g ok => if permits f g ok then .ready f.owner else .retired
  | _, _ => .retired

theorem reuse_iff (f g : Fence) (ok : Bool) :
    step (.pending f) (.reset g ok) = .ready f.owner ↔ ok = true ∧ f = g := by
  simp [step, permits]

theorem retired_stays (trace : List Action) :
    trace.foldl step .retired = .retired := by
  induction trace with
  | nil => rfl
  | cons a rest ih => cases a <;> exact ih

theorem failed_reset_quarantines (f g : Fence) (trace : List Action) :
    trace.foldl step (step (.pending f) (.reset g false)) = .retired := by
  simp [step, permits, retired_stays]

theorem crash_quarantines (s : State) (trace : List Action) :
    trace.foldl step (step s .fault) = .retired := by
  cases s <;> exact retired_stays trace

def belongs (tenant : Owner) : State → Prop
  | .ready who => who = tenant
  | .pending f => f.owner = tenant
  | .retired => True

theorem step_preserves_owner (tenant : Owner) (s : State) (a : Action)
    (owned : belongs tenant s) : belongs tenant (step s a) := by
  cases s <;> cases a <;> simp only [step]
  all_goals first | exact True.intro | split <;> simp_all [belongs]

theorem no_cross_tenant_reuse (tenant : Owner) (trace : List Action) :
    belongs tenant (trace.foldl step (.ready tenant)) := by
  suffices h : ∀ s, belongs tenant s → belongs tenant (trace.foldl step s) from
    h _ rfl
  induction trace with
  | nil => exact fun _ owned => owned
  | cons a rest ih =>
    intro s owned
    exact ih _ (step_preserves_owner tenant s a owned)

end Purr.WarmPool
