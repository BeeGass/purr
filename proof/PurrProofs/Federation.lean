/-!
# Delivery after authentication

One immutable binding fixes a target. A local receipt is retained across
restarts and job purges. This decision is downstream of authentication and
the payload and login checks. Clock readings are nonnegative milliseconds.
-/

namespace Purr.Federation

inductive Admission where
  | refuse
  | admit
  | known (id : Nat)

def deliver (target site now expiry : Nat) (cancelled : Bool)
    (receipt : Option Nat) : Admission :=
  if target = site ∧ now < expiry ∧ cancelled = false then
    match receipt with
    | none => .admit
    | some id => .known id
  else .refuse

theorem admission_iff {target site now expiry : Nat} {cancelled : Bool} {receipt : Option Nat} :
    deliver target site now expiry cancelled receipt = .admit ↔
      target = site ∧ now < expiry ∧ cancelled = false ∧ receipt = none := by
  cases receipt <;> simp [deliver] <;> split <;> simp_all

theorem only_one_site {target a b ta tb ea eb : Nat} {ca cb : Bool} {ra rb : Option Nat}
    (left : deliver target a ta ea ca ra = .admit)
    (right : deliver target b tb eb cb rb = .admit) : a = b :=
  (admission_iff.mp left).1.symm.trans (admission_iff.mp right).1

theorem no_second_admission (target site now expiry id : Nat) (cancelled : Bool) :
    deliver target site now expiry cancelled (some id) ≠ .admit := by
  simp [admission_iff]

theorem retry (site now expiry id : Nat) (fresh : now < expiry) :
    deliver site site now expiry false (some id) = .known id := by
  simp [deliver, fresh]

theorem cancelled (target site now expiry : Nat) (receipt : Option Nat) :
    deliver target site now expiry true receipt = .refuse := by
  simp [deliver]

theorem expired (target site now expiry : Nat) (cancelled : Bool) (receipt : Option Nat)
    (late : expiry ≤ now) : deliver target site now expiry cancelled receipt = .refuse := by
  simp [deliver, Nat.not_lt.mpr late]

end Purr.Federation
