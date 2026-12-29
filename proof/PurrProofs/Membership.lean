/-!
# Service membership fences

A worker identifier encodes both job and attempt. A generation changes
atomically with a new active set. Elastic ranks first quiesce, then join
a new barrier. This rule authorizes a request at one controller log
position. An external data store must validate the same fence itself.
-/
namespace Purr.Membership

def formed (desired : Nat) (active joined : List Nat) : Bool :=
  decide (desired ≠ 0 ∧ joined.length = desired ∧ active.length = desired) &&
    active.all (fun w => joined.contains w)

def permits (elastic : Bool) (epoch requested worker desired : Nat)
    (active joined : List Nat) : Bool :=
  epoch == requested && active.contains worker && joined.contains worker &&
    (!elastic || formed desired active joined)

theorem stale {e r : Nat} (h : e ≠ r) (elastic : Bool) (worker desired : Nat)
    (active joined : List Nat) :
    permits elastic e r worker desired active joined = false := by
  simp [permits, h]

theorem removed {worker : Nat} {active : List Nat} (h : worker ∉ active)
    (elastic : Bool) (epoch requested desired : Nat) (joined : List Nat) :
    permits elastic epoch requested worker desired active joined = false := by
  simp [permits, h]

theorem barrier {epoch requested worker desired : Nat} {active joined : List Nat}
    (ok : permits true epoch requested worker desired active joined) :
    requested = epoch ∧ worker ∈ active ∧ active.length = desired ∧
      ∀ w ∈ active, w ∈ joined := by
  simp [permits, formed] at ok
  exact ⟨ok.1.1.1.symm, ok.1.1.2, ok.2.1.2.2, ok.2.2⟩

theorem ready {epoch worker : Nat} {active : List Nat} (member : worker ∈ active) :
    permits true epoch epoch worker active.length active active := by
  have positive := List.length_pos_of_mem member
  simp [permits, formed, member, Nat.ne_of_gt positive]

/-- Grow, shrink, and failure all use the same epoch advance. -/
theorem rollover {epoch requested : Nat} (old : requested ≤ epoch)
    (worker desired : Nat) (active joined : List Nat) :
    permits true (epoch+1) requested worker desired active joined = false :=
  stale (by omega) true worker desired active joined

/-- Retrying a slot cannot create a duplicate attempt ID. -/
theorem distinct {a b x y : Nat} (hx : x < 2^32) (hy : y < 2^32)
    (h : a * 2^32 + x = b * 2^32 + y) : a = b ∧ x = y := by
  omega

end Purr.Membership
