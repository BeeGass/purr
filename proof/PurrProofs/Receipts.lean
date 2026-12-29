/-!
# Publishing results and replaying retired segments

Input booleans mark LF bytes. The number of rows is the LF count plus
one for an unterminated final record. The second model accepts complete,
adjacent closed commit ranges and forbids a successor that would wrap.
-/
namespace Purr.Receipts

def rows (bytes : List Bool) : Nat :=
  bytes.count true + if bytes.getLast? = some false then 1 else 0

theorem empty : rows [] = 0 := by decide

theorem append_data (bytes : List Bool) :
    rows (bytes ++ [false]) = bytes.count true + 1 := by
  simp [rows, List.count_append]

theorem append_lf (bytes : List Bool) :
    rows (bytes ++ [true]) = bytes.count true + 1 := by
  simp [rows, List.count_append]

theorem bounded (bytes : List Bool) : rows bytes ≤ bytes.length := by
  induction bytes with
  | nil => exact Nat.le_refl _
  | cons b rest ih =>
      cases rest with
      | nil => cases b <;> decide
      | cons c xs =>
        cases b <;> simp [rows, List.count_cons] at * <;> omega

def next (expected first last : Nat) : Option Nat :=
  if first = expected ∧ first ≤ last ∧ last < 2^64-1 then some (last+1) else none

theorem exact {expected first last ticket : Nat} (ok : next expected first last = some ticket) :
    expected = first ∧ first ≤ last ∧ ticket = last+1 ∧ expected < ticket ∧ ticket < 2^64 := by
  unfold next at ok
  split at ok <;> simp_all <;> omega

theorem adjacent {i a b j c d k : Nat}
    (left : next i a b = some j) (right : next j c d = some k) :
    b+1 = c ∧ next i a d = some k := by
  have h := exact left
  have g := exact right
  refine ⟨by omega, ?_⟩
  unfold next
  rw [ite_eq_left (show a = i ∧ a ≤ d ∧ d < 2^64-1 by omega)]
  exact congrArg some (by omega)

theorem preserves_state {State Event : Type} (applyEvent : State → Event → State)
    (initial : State) (archived live : List Event) :
    (archived ++ live).foldl applyEvent initial =
      live.foldl applyEvent (archived.foldl applyEvent initial) := by
  exact List.foldl_append

end Purr.Receipts
