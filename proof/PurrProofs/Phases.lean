/-!
# Bounded attempt measurements and OTLP clocks

The kept count concerns valid intervals. The cancellation of an older
generation is handled by the controller before it reaches this operation.
The omissions here count the excess before saturation of the diagnostic
counter. Time origins in the model are nonnegative milliseconds.
-/

namespace Purr.Phases

def kept (cap before offered : Nat) : Nat := min cap (before + offered)
def dropped (cap before offered : Nat) : Nat := before + offered - kept cap before offered

theorem bounded (cap before offered : Nat) : kept cap before offered ≤ cap := by
  unfold kept
  omega

theorem conserved (cap before offered : Nat) :
    kept cap before offered + dropped cap before offered = before + offered := by
  unfold dropped kept
  omega

theorem split_offer (cap before a b : Nat) :
    kept cap (kept cap before a) b = kept cap before (a + b) := by
  unfold kept
  omega

theorem split_drops (cap before a b : Nat) :
    dropped cap before a + dropped cap (kept cap before a) b =
    dropped cap before (a + b) := by
  unfold dropped kept
  omega

def startNs (top ms : Nat) : Nat := min top (ms * 1000000)
def endNs (top ms us : Nat) : Nat := min top (ms * 1000000 + us * 1000)

theorem ordered (top ms us : Nat) :
    startNs top ms ≤ endNs top ms us ∧ endNs top ms us ≤ top := by
  unfold startNs endNs
  omega

theorem elapsed_exact {top ms us : Nat} (fits : ms * 1000000 + us * 1000 ≤ top) :
    endNs top ms us - startNs top ms = us * 1000 := by
  unfold startNs endNs
  omega

theorem saturating_steps (top ms us : Nat) :
    min top (startNs top ms + min top (us * 1000)) = endNs top ms us := by
  unfold startNs endNs
  omega

end Purr.Phases
