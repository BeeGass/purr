/-!
# Priority age

One clock per attempt, nonnegative millisecond times below the duration
sentinel. Check all affected counters before granting or incrementing any.
-/

namespace Purr.Accrual

abbrev Counter := Nat × Option Nat

def available (c : Counter) : Bool :=
  match c.2 with
  | none => true
  | some cap => decide (c.1 < cap)

def room (groups : List Counter) : Bool := groups.all available

theorem every_limit {groups : List Counter} (accepted : room groups = true)
    {used cap : Nat} (member : (used, some cap) ∈ groups) : used + 1 ≤ cap := by
  have h := List.all_eq_true.mp accepted _ member
  simp [available] at h
  omega

structure Clock where
  banked : Nat
  since : Option Nat
  waiting : Option Nat

def earned (clock : Clock) (now : Nat) : Nat :=
  clock.banked + clock.since.elim 0 (fun s => now - s)

def update (clock : Clock) (now : Nat) (eligible grant : Bool) : Clock :=
  if eligible && grant then
    ⟨clock.banked, some (clock.since.getD now), some (clock.waiting.getD now)⟩
  else
    ⟨earned clock now, none, if eligible then some (clock.waiting.getD now) else none⟩

theorem conserve (clock : Clock) (now : Nat) (eligible grant : Bool) :
    earned (update clock now eligible grant) now = earned clock now := by
  obtain ⟨banked, since, waiting⟩ := clock
  cases eligible <;> cases grant <;> cases since <;> simp [update, earned]

theorem paused (clock : Clock) (now later : Nat) (eligible grant : Bool)
    (off : (eligible && grant) = false) :
    earned (update clock now eligible grant) later = earned clock now := by
  simp [update, off, earned]

theorem no_backdating (banked now later : Nat) (waiting : Option Nat) :
    earned (update ⟨banked, none, waiting⟩ now true true) later = banked + (later - now) := by
  simp [update, earned]

theorem repeat_decision (clock : Clock) (now : Nat) (eligible grant : Bool) :
    update (update clock now eligible grant) now eligible grant =
      update clock now eligible grant := by
  cases eligible <;> cases grant <;> simp [update, earned]

def eligibleSince (submitted previous now : Int) : Int := max now (max submitted previous)

/-- A restart can move the wall clock backwards. Choose the least timestamp
    that is at least the submission, the persisted lower bound and the
    observed release. No elapsed time before that point can be credited. -/
theorem eligibility_minimal (submitted previous now candidate : Int) :
    eligibleSince submitted previous now ≤ candidate ↔
    submitted ≤ candidate ∧ previous ≤ candidate ∧ now ≤ candidate := by
  unfold eligibleSince
  omega

theorem replay_idempotent (submitted previous now : Int) :
    eligibleSince submitted (eligibleSince submitted previous now) now =
    eligibleSince submitted previous now := by
  unfold eligibleSince
  omega

end Purr.Accrual
