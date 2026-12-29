/-!
# Internal scheduling credits

One reservation covers one attempt. At settlement only active allocation
seconds are billed, rounded up and capped at the reservation. A repeat
requires enough uncommitted credit for the additional debit.
-/

namespace Purr.Credits

def available (total spent reserved : Nat) : Nat := total - spent - reserved

def debit (rate reserved milliseconds : Nat) : Nat :=
  min reserved (rate * ((milliseconds + 999) / 1000))

theorem bounded (rate reserved milliseconds : Nat) :
    debit rate reserved milliseconds ≤ reserved := by
  unfold debit
  omega

theorem cancelled_before_start (rate reserved : Nat) : debit rate reserved 0 = 0 := by
  simp [debit]

theorem admit {total spent reserved amount : Nat}
    (funded : spent + reserved ≤ total)
    (fits : amount ≤ available total spent reserved) :
    spent + (reserved + amount) ≤ total ∧
    available total spent reserved = available total spent (reserved + amount) + amount := by
  unfold available at *
  omega

theorem settle {total spent reserved amount : Nat} (rate milliseconds : Nat)
    (funded : spent + reserved ≤ total) (held : amount ≤ reserved) :
    let due := debit rate amount milliseconds
    spent + due + (reserved - amount) ≤ total ∧
    available total (spent + due) (reserved - amount) =
      available total spent reserved + (amount - due) := by
  have h := bounded rate amount milliseconds
  dsimp
  unfold available
  omega

theorem retry {total spent reserved amount : Nat} (rate milliseconds : Nat)
    (funded : spent + reserved ≤ total)
    (fits : debit rate amount milliseconds ≤ available total spent reserved) :
    (spent + debit rate amount milliseconds) + reserved ≤ total := by
  unfold available at fits
  omega

end Purr.Credits
