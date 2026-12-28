/-!
# Which failure belongs to the final command result?

Error identities (code, message and detail) are abstract natural numbers.
Rendered option suggestions do not change the identity. The RPC register remembers
the most recent rejected operation until admission succeeds. A successful
auxiliary query is never proof that the original operation succeeded.
-/

namespace Purr.StructuredResult

def remember (saved : Option Nat) (admitted : Bool) (failure : Option Nat) : Option Nat :=
  if admitted then none else failure.or saved

theorem queries_preserve (saved : Option Nat) : remember saved false none = saved := by
  simp [remember]

theorem admission_clears (saved : Option Nat) : remember saved true none = none := rfl

theorem latest (saved : Option Nat) (code : Nat) :
    remember saved false (some code) = some code := rfl

/-- None on a nonzero exit means the local diagnostic must supply the error. -/
def selected (ok : Bool) (direct ended rpc : Option Nat) : Option Nat :=
  if ok then none else direct.or (ended.or rpc)

/-- Only a matching failed RPC may provide remediation or a cause sequence. -/
def linked (ok : Bool) (direct ended rpc : Option Nat) : Bool :=
  !ok && ended.isNone && rpc.isSome && decide (selected ok direct ended rpc = rpc)

theorem success (direct ended rpc : Option Nat) :
    selected true direct ended rpc = none ∧ linked true direct ended rpc = false := by
  simp [selected, linked]

theorem explicit_wins (code : Nat) (ended rpc : Option Nat) :
    selected false (some code) ended rpc = some code := rfl

theorem terminal_wins (code : Nat) (rpc : Option Nat) :
    selected false none (some code) rpc = some code ∧
      linked false none (some code) rpc = false := by
  simp [selected, linked]

theorem refusal_survives (code : Nat) :
    selected false none none (some code) = some code ∧
      linked false none none (some code) = true := by
  simp [selected, linked]

theorem linked_evidence (ok : Bool) (direct ended rpc : Option Nat)
    (h : linked ok direct ended rpc = true) :
    ok = false ∧ ended = none ∧ ∃ code, rpc = some code ∧
      selected ok direct ended rpc = some code := by
  cases ok <;> cases ended <;> cases rpc <;> simp [linked] at h ⊢
  exact h

end Purr.StructuredResult
