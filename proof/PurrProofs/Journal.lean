/-!
# Resuming a bounded feed

Positions are transaction-log offsets, so two visible positions need not
be consecutive. A follower remembers a cursor, a server remembers a suffix,
and a scope predicate limits what the follower can see.
-/

namespace Purr.Journal

def resume (oldest latest seen : Nat) : Nat :=
  min latest (max oldest seen)

theorem bounded {oldest latest : Nat} (ordered : oldest ≤ latest) (seen : Nat) :
    oldest ≤ resume oldest latest seen ∧ resume oldest latest seen ≤ latest := by
  unfold resume
  omega

theorem exact_iff {oldest latest seen : Nat} (ordered : oldest ≤ latest) :
    resume oldest latest seen = seen ↔ oldest ≤ seen ∧ seen ≤ latest := by
  unfold resume
  omega

/-- The cut-off is the position of the last dropped event. -/
def visible (allowed : Nat → Bool) (lo hi : Nat) (history : List Nat) : List Nat :=
  history.filter fun p => decide (lo < p ∧ p ≤ hi) && allowed p

theorem delivered {allowed : Nat → Bool} {lo hi p : Nat} {history : List Nat} :
    p ∈ visible allowed lo hi history ↔
      p ∈ history ∧ (lo < p ∧ p ≤ hi) ∧ allowed p = true := by
  simp [visible]

theorem suffix_exact (allowed : Nat → Bool) (old new : List Nat) {floor seen last : Nat}
    (trimmed : ∀ p ∈ old, p ≤ floor) (inRange : floor ≤ seen) (stored : seen ≤ last) :
    visible allowed (resume floor last seen) last new =
      visible allowed seen last (old ++ new) := by
  rw [(exact_iff (Nat.le_trans inRange stored)).mpr ⟨inRange, stored⟩]
  unfold visible
  rw [List.filter_append]
  have none : (old.filter fun p => decide (seen < p ∧ p ≤ last) && allowed p) = [] := by
    apply List.eq_nil_iff_forall_not_mem.mpr
    intro p member
    obtain ⟨past, after, _⟩ := delivered.mp member
    have bound := trimmed p past
    omega
  rw [none, List.nil_append]

theorem no_repeat {allowed : Nat → Bool} {history : List Nat} {a b c p : Nat}
    (sent : p ∈ visible allowed a b history) : p ∉ visible allowed b c history := by
  intro again
  exact Nat.not_lt_of_ge (delivered.mp sent).2.1.2 (delivered.mp again).2.1.1

end Purr.Journal
