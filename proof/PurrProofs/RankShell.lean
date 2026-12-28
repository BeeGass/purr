/-!
# Rank-shell admission

A PID is a description rather than an authorization. A usable observation
identifies one live task and its exact scheduled attempt on one node.
The step tag uses zero for a batch wrapper and n+1 for numbered step n.
-/

namespace Purr.RankShell

structure Slot where
  job : Nat
  attempt : Nat
  node : Nat
  step : Nat
  serial : Nat
  started : Nat
  rank : Nat
  pid : Nat
  deriving DecidableEq

def accepts (seen current : Slot) (owner live : Bool) : Bool :=
  owner && live && decide (seen = current)

theorem admission {seen current : Slot} {owner live : Bool} :
    accepts seen current owner live = true ↔
      owner = true ∧ live = true ∧ seen = current := by
  simp [accepts, and_assoc]

theorem retry_fenced {seen current : Slot} (h : seen.attempt ≠ current.attempt)
    (owner live : Bool) : accepts seen current owner live = false := by
  have ne : seen ≠ current := fun eq => h (congrArg Slot.attempt eq)
  simp [accepts, ne]

theorem same_pid_is_insufficient {seen current : Slot}
    (different : seen.serial ≠ current.serial ∨ seen.started ≠ current.started)
    (owner live : Bool) : accepts seen current owner live = false := by
  have ne : seen ≠ current := by
    intro eq
    subst current
    simp at different
  simp [accepts, ne]

theorem task_must_be_live (seen current : Slot) (owner : Bool) :
    accepts seen current owner false = false := by simp [accepts]

theorem caller_must_own (seen current : Slot) (live : Bool) :
    accepts seen current false live = false := by simp [accepts]

/-! The all-ones UID denotes an unmapped caller. A runtime observation is an
opaque equality token, independent of the independently checked authority. -/

def debugPolicy (owner : Bool) (uid : Nat) (system isolated hooks : Bool) : Bool :=
  owner && decide (0 < uid ∧ uid < 4294967295) && system && !isolated && !hooks

def exact (seen current : Slot) (pin observed uid : Nat)
    (owner system isolated hooks live : Bool) : Bool :=
  debugPolicy owner uid system isolated hooks && accepts seen current owner live &&
    decide (pin = observed)

theorem exact_admission {seen current : Slot} {pin observed uid : Nat}
    {owner system isolated hooks live : Bool} :
    exact seen current pin observed uid owner system isolated hooks live = true ↔
    owner = true ∧ 0 < uid ∧ uid < 4294967295 ∧ system = true ∧ isolated = false ∧
      hooks = false ∧ live = true ∧ seen = current ∧ pin = observed := by
  simp only [exact, debugPolicy, Bool.and_eq_true, Bool.not_eq_true',
    decide_eq_true_eq, admission]
  grind

theorem changed_runtime_fenced (seen current : Slot) {pin observed : Nat}
    (h : pin ≠ observed) (uid : Nat) (owner system isolated hooks live : Bool) :
    exact seen current pin observed uid owner system isolated hooks live = false := by
  simp [exact, h]

theorem isolated_refused (seen current : Slot) (pin observed uid : Nat)
    (owner system hooks live : Bool) :
    exact seen current pin observed uid owner system true hooks live = false := by
  simp [exact, debugPolicy]

end Purr.RankShell
