/-!
# An undo window measured from cancellation

The timestamp must be known. The upper bound is exclusive, and the
representable clock endpoint is also excluded. These statements concern
the time condition only. A token, a stopped scope, account policy and an
administrator hold can separately rule out a restoration.
-/
namespace Purr.Undo

def inWindow (far now : Nat) (stamp : Option Nat) (width : Nat) : Bool :=
  match stamp with
  | none => false
  | some t => decide (t ≤ now ∧ now < min far (t + width))

theorem exact_window {far now stamp width : Nat} (realTime : now < far) :
    inWindow far now (some stamp) width = true ↔
    stamp ≤ now ∧ now - stamp < width := by
  simp [inWindow]
  omega

theorem unknown_refused (far now width : Nat) :
    inWindow far now none width = false := rfl

theorem zero_disables (far now : Nat) (stamp : Option Nat) :
    inWindow far now stamp 0 = false := by
  cases stamp <;> simp [inWindow] <;> omega

theorem expired_stays_expired {far now later stamp width : Nat}
    (past : stamp + width ≤ now) (advances : now ≤ later) :
    inWindow far later (some stamp) width = false := by
  simp [inWindow]
  omega

theorem cleanup_cannot_extend {far cancelled cleanup now width : Nat}
    (expired : cancelled + width ≤ now) :
    inWindow far (max cleanup now) (some cancelled) width = false := by
  apply expired_stays_expired expired
  omega

end Purr.Undo
