/-!
# Restart after yielding

When the last node returns its resources, use the checkpoint recorded for this attempt.
An application acknowledgement is not proof that the application saved the right bytes.
The state predicate below is about durable controller records. The TLA+ model checks
delayed reports, cancellation and loss of volatile messages.
-/

namespace Purr.Checkpoint

inductive Decision where
  | stop | hold | resume
  deriving DecidableEq

def decideYield (attempt : Nat) (saved : Option Nat) (cancelled repeatable : Bool) :
    Decision :=
  if cancelled || !repeatable then .stop
  else if saved = some attempt then .resume
  else .hold

theorem resume_iff (a : Nat) (s : Option Nat) (cancel retry : Bool) :
    decideYield a s cancel retry = .resume ↔
      cancel = false ∧ retry = true ∧ s = some a := by
  cases cancel <;> cases retry <;> simp [decideYield]

theorem hold_iff (a : Nat) (s : Option Nat) (cancel retry : Bool) :
    decideYield a s cancel retry = .hold ↔
      cancel = false ∧ retry = true ∧ s ≠ some a := by
  cases cancel <;> cases retry <;> simp [decideYield]

theorem cancellation_wins (a : Nat) (s : Option Nat) (retry : Bool) :
    decideYield a s true retry = .stop := by simp [decideYield]

theorem earlier_attempt_never_suffices {a b : Nat} (h : a < b) :
    decideYield b (some a) false true = .hold := by
  rw [hold_iff]
  simp [Nat.ne_of_lt h]

/-- Each update in an accepted restart chain must supply fresh evidence. -/
inductive Chain : Nat → List (Option Nat) → Prop where
  | nil (a : Nat) : Chain a []
  | step {a s rest} (ready : decideYield a s false true = .resume)
      (next : Chain (a + 1) rest) : Chain a (s :: rest)

theorem chain_exact {a : Nat} {ids : List (Option Nat)} (h : Chain a ids) :
    ∀ i : Nat, i < ids.length → ids[i]? = some (some (a + i)) := by
  induction h with
  | nil => simp
  | @step a s rest ready _ ih =>
    have eq := ((resume_iff a s false true).mp ready).2.2
    intro i hi
    cases i with
    | zero => simp [eq]
    | succ i =>
      have lt : i < rest.length := by simpa using hi
      simpa [Nat.add_assoc, Nat.add_comm 1 i] using ih i lt

end Purr.Checkpoint
