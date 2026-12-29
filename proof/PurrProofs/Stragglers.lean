/-!
# Live delay warnings

For a fixed job attempt, reporting node and device, a clock must be known,
low, and busy in at least three distinct reporting intervals. A duplicate
does not move the interval boundary. A rollback or long gap starts over.
-/
namespace Purr.Stragglers

def slow (clock : Bool) (threshold reading : Nat) : Bool :=
  if clock then decide (0 < reading ∧ reading ≤ threshold)
  else decide (0 < threshold ∧ threshold ≤ reading)

def tick (now atMs n : Nat) : Nat × Nat :=
  if now < atMs ∨ atMs + 15000 < now then (now, 1)
  else if now < atMs + 1000 then (atMs, n)
  else (now, min 255 (n+1))

theorem zero_disables (kind : Bool) (reading : Nat) :
    slow kind 0 reading = false := by
  cases kind <;> simp [slow] <;> omega

theorem unknown_clock (threshold : Nat) : slow true threshold 0 = false := by
  simp [slow]

theorem duplicate {now atMs n : Nat} (after : atMs ≤ now) (early : now < atMs + 1000) :
    tick now atMs n = (atMs,n) := by
  unfold tick
  split
  · omega
  · rfl

theorem first_alarm {now atMs n : Nat}
    (before : n < 3) (alarm : (tick now atMs n).2 ≥ 3) :
    n = 2 ∧ atMs + 1000 ≤ now ∧ now ≤ atMs + 15000 := by
  unfold tick at alarm
  split at alarm
  · simp at alarm
  · split at alarm <;> simp only at alarm <;> omega

theorem two_intervals {t₁ t₂ t₃ : Nat}
    (alarm : (tick t₃ (tick t₂ t₁ 1).1 (tick t₂ t₁ 1).2).2 ≥ 3) :
    t₁ + 2000 ≤ t₃ ∧ t₃ ≤ t₁ + 30000 := by
  have small : (tick t₂ t₁ 1).2 < 3 := by
    unfold tick
    split
    · simp
    · split <;> simp
  obtain ⟨two,a,b⟩ := first_alarm small alarm
  have bounds : t₁ + 1000 ≤ t₂ ∧ t₂ ≤ t₁ + 15000 := by
    unfold tick at two
    split at two
    · simp at two
    · split at two
      · simp at two
      · omega
  have exactTime : (tick t₂ t₁ 1).1 = t₂ := by
    unfold tick
    split
    · rfl
    · split
      · omega
      · rfl
  omega

def idle (age interval : Int) (busy : Nat) (frozen : Bool) : Option Int :=
  if 0 ≤ age ∧ age ≤ 15000 ∧ interval ≥ 0 ∧ busy = 0 ∧ !frozen
  then some interval else none

theorem idle_evidence {age interval n : Int} {busy : Nat} {frozen : Bool}
    (ok : idle age interval busy frozen = some n) :
    0 ≤ age ∧ age ≤ 15000 ∧ interval = n ∧ 0 ≤ n ∧ busy = 0 ∧ frozen = false := by
  unfold idle at ok
  split at ok
  · simp_all
  · contradiction

def common : List (Option Int) → Option Int
  | [] => none
  | [x] => x
  | x::y::xs => do return min (← x) (← common (y::xs))

theorem all_observed {reports : List (Option Int)} {n cutoff : Int}
    (ok : common reports = some n) (due : cutoff ≤ n) :
    reports ≠ [] ∧ ∀ x ∈ reports, ∃ t, x = some t ∧ cutoff ≤ t := by
  induction reports generalizing n with
  | nil => simp [common] at ok
  | cons x xs ih =>
    refine ⟨by simp, ?_⟩
    cases xs with
    | nil => simp [common] at ok; simp [ok, due]
    | cons y ys =>
      cases x with
      | none => simp [common] at ok
      | some a =>
        cases tail : common (y::ys) with
        | none => simp [common, tail] at ok
        | some b =>
          have eq : min a b = n := by
            rw [common] at ok
            simpa [tail] using ok
          intro z hz
          rcases List.mem_cons.mp hz with rfl | hz
          · exact ⟨a, rfl, by omega⟩
          · exact (ih tail (by omega)).2 z hz

end Purr.Stragglers
