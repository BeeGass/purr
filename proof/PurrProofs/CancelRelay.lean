/-!
# Authority of a cancellation relay

The opening check is an input supplied by trusted code. This model says
when the result can be applied and what survives its consumption.
-/
namespace Purr.CancelRelay

structure Run where
  job : Nat
  attempt : Nat
  deriving DecidableEq

abbrev Slot := Option (Run × Nat)

def accept (slot : Slot) (offered : Run) (controller verified live : Bool) : Bool :=
  match slot with
  | none => false
  | some (bound, rank) =>
      decide (bound = offered ∧ (controller = true ↔ rank = 0) ∧
        verified = true ∧ live = true)

def next (slot : Slot) (offered : Run) (controller verified live : Bool) : Slot :=
  if accept slot offered controller verified live then none else slot

theorem exact {slot : Slot} {r : Run} {ctl proof live : Bool}
    (ok : accept slot r ctl proof live = true) :
    ∃ rank, slot = some (r, rank) ∧ (ctl = true ↔ rank = 0) ∧ proof = true ∧ live = true := by
  cases slot with
  | none => contradiction
  | some pair =>
    obtain ⟨bound, rank⟩ := pair
    simp only [accept, decide_eq_true_eq] at ok
    exact ⟨rank, by rw [ok.1], ok.2⟩

theorem oneUse {slot : Slot} {r : Run} {ctl proof live : Bool}
    (ok : accept slot r ctl proof live = true)
    (later : Run) (origin matching linked : Bool) :
    accept (next slot r ctl proof live) later origin matching linked = false := by
  unfold next
  rw [ite_eq_left ok]
  rfl

theorem disconnected (slot : Slot) (r : Run) (ctl proof : Bool) :
    accept slot r ctl proof false = false := by
  cases slot <;> simp [accept]

theorem invalid_preserves (slot : Slot) (r : Run) (ctl live : Bool) :
    next slot r ctl false live = slot := by
  cases slot <;> simp [accept, next]

theorem retry_is_distinct (job prior current rank : Nat) (changed : prior ≠ current)
    (ctl proof live : Bool) :
    accept (some (⟨job, prior⟩, rank)) ⟨job, current⟩ ctl proof live = false := by
  simp [accept, changed]

end Purr.CancelRelay
