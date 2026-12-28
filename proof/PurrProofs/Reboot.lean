/-!
# Maintenance across reconnects

A durable receipt on the issuing boot is a high-water mark. A crash may
lose a command, never its receipt. This proves the per-boot exclusion and
deadline rules under that persistence assumption. The controller also
requires a different nonempty boot ID and a separate health response.
-/
namespace Purr.Reboot

def changed (old current : Nat) (now untilMs : Int) : Bool :=
  decide (old ≠ 0 ∧ current ≠ 0 ∧ old ≠ current ∧ now < untilMs)

theorem changed_iff {old current : Nat} {now untilMs : Int} :
    changed old current now untilMs = true ↔
      old ≠ 0 ∧ current ≠ 0 ∧ old ≠ current ∧ now < untilMs := by
  simp [changed]

theorem replay_fails (boot : Nat) (now untilMs : Int) :
    changed boot boot now untilMs = false := by simp [changed]

theorem stale_stays_stale (old current : Nat) {now later untilMs : Int}
    (expired : untilMs ≤ now) (elapsed : now ≤ later) :
    changed old current later untilMs = false := by
  simp [changed]
  omega

def advance (saved incoming : Nat) : Nat × Bool :=
  if saved < incoming then (incoming, true) else (saved, false)

def recover (saved : Nat) (attempts : List Nat) : Nat :=
  attempts.foldl (fun last ticket => (advance last ticket).1) saved

theorem monotone (saved : Nat) (attempts : List Nat) :
    saved ≤ recover saved attempts := by
  induction attempts generalizing saved with
  | nil => simp [recover]
  | cons head tail ih =>
    change saved ≤ recover (advance saved head).1 tail
    apply Nat.le_trans _ (ih _)
    unfold advance
    split <;> simp <;> omega

theorem no_repeat {saved ticket : Nat} (later : List Nat)
    (accepted : (advance saved ticket).2 = true) :
    (advance (recover (advance saved ticket).1 later) ticket).2 = false := by
  have lt : saved < ticket := by
    unfold advance at accepted
    split at accepted <;> simp_all
  have h := monotone ticket later
  have ge : ¬recover ticket later < ticket := by omega
  simp [advance, lt, ge]

def blocks (asap force waiting : Bool) : Bool := asap || force || !waiting

theorem available_iff {asap force waiting : Bool} :
    blocks asap force waiting = false ↔
      asap = false ∧ force = false ∧ waiting = true := by
  cases asap <;> cases force <;> cases waiting <;> decide

end Purr.Reboot
