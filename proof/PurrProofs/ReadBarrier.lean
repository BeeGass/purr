/-!
# Bounded reader completions and durable race dispatch

The event loop admits one complete reply at a time. Both limits on
pending replies take precedence over a self-wake, which avoids spinning
while the disk is stalled. The store's ticket sequence is monotone.
-/

namespace Purr.ReadBarrier

inductive Action where
  | wait
  | wake
  | take
  deriving DecidableEq

def next (pending held count bytes : Nat) : Action :=
  if 8 ≤ pending ∨ 1048576 ≤ held then .wait
  else if 32 ≤ count ∨ 1048576 ≤ bytes then .wake
  else .take

theorem admits {pending held count bytes : Nat} :
    next pending held count bytes = .take ↔
      pending < 8 ∧ held < 1048576 ∧ count < 32 ∧ bytes < 1048576 := by
  unfold next
  split
  · simp
    omega
  · split <;> simp <;> omega

theorem bounded {pending held count bytes size : Nat}
    (accept : next pending held count bytes = .take)
    (frame : size ≤ 268435456 + 4) :
    pending + 1 ≤ 8 ∧ count + 1 ≤ 32 ∧
      held + size < 1048576 + 268435456 + 4 ∧
      bytes + size < 1048576 + 268435456 + 4 := by
  obtain ⟨_, _, _, _⟩ := admits.mp accept
  omega

theorem stalled {pending held count bytes : Nat}
    (full : 8 ≤ pending ∨ 1048576 ≤ held) :
    next pending held count bytes = .wait := by
  simp [next, full]

theorem wake {pending held count bytes : Nat} (p : pending < 8) (h : held < 1048576)
    (spent : 32 ≤ count ∨ 1048576 ≤ bytes) :
    next pending held count bytes = .wake := by
  simp [next, Nat.not_le.mpr p, Nat.not_le.mpr h, spent]

def ready (ticket durable : Nat) : Bool := decide (ticket ≤ durable)

theorem no_early_delivery {ticket durable : Nat} (stalled : durable < ticket) :
    ready ticket durable = false := by simp [ready, Nat.not_le.mpr stalled]

theorem ordered {prior ticket durable : Nat} (before : prior ≤ ticket)
    (released : ready ticket durable = true) : ready prior durable = true := by
  simp [ready] at *
  omega

theorem monotone {ticket old current : Nat} (advance : old ≤ current)
    (released : ready ticket old = true) : ready ticket current = true := by
  simp [ready] at *
  omega

end Purr.ReadBarrier
