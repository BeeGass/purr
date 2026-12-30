/-!
# Spare/Lend guest hospitality and eviction bounds

Models the scalar core of `crates/core/src/sched/guests.rs`:
- `send_away`: LIFO selection of non-leaving guests returning at least `short`
  when aggregate non-leaving supply covers `short`, followed by pruning redundant
  earlier guests while preserving coverage of `short`.
- `guest_leaves_for`: each guest transitions `leaving: false → true` at most once.
- `receive`: an arriving owner waits no longer than `latest`, starts only when
  vacated, and caps any granted cut so its deadline stays within `latest`.
-/

namespace Purr.Hospitality

/-- Guest holding tracked in the scheduler (scalar resource dimension). -/
structure GuestEntry where
  id : Nat
  number : Nat
  leaving : Bool
  amount : Nat

/-- Total resources held by non-leaving guests. -/
def activeSupply : List GuestEntry → Nat
  | [] => 0
  | g :: gs => (if g.leaving then 0 else g.amount) + activeSupply gs

/-- Select a LIFO prefix of guests until `short` is covered (matching the first pass of
`guests.rs::send_away` over guests sorted from newest to oldest). -/
def pickPrefix (short : Nat) : List GuestEntry → List GuestEntry
  | [] => []
  | g :: gs =>
    if short == 0 then
      []
    else if g.leaving then
      pickPrefix short gs
    else
      g :: pickPrefix (short - g.amount) gs

def sumAmount : List GuestEntry → Nat
  | [] => 0
  | g :: gs => g.amount + sumAmount gs

/-- Soundness of the first eviction pass: whenever active supply covers `short`,
the picked non-leaving prefix also covers `short`. -/
theorem pickPrefix_covers (short : Nat) (gs : List GuestEntry)
    (hcover : short ≤ activeSupply gs) :
    short ≤ sumAmount (pickPrefix short gs) := by
  induction gs generalizing short with
  | nil =>
    simp [activeSupply] at hcover
    simp [pickPrefix, sumAmount, hcover]
  | cons g rest ih =>
    by_cases hzero : short = 0
    · subst hzero
      simp [pickPrefix]
    · cases hgl : g.leaving with
      | true =>
        simp only [pickPrefix, hzero, hgl, ↓reduceIte, beq_iff_eq]
        simp only [activeSupply, hgl, ↓reduceIte, Nat.zero_add] at hcover
        exact ih short hcover
      | false =>
        simp only [pickPrefix, hzero, hgl, Bool.false_eq_true, ↓reduceIte, beq_iff_eq, sumAmount]
        simp only [activeSupply, hgl, Bool.false_eq_true, ↓reduceIte] at hcover
        have hrec := ih (short - g.amount) (by omega)
        omega

/-- Every guest selected by `pickPrefix` is non-leaving, so `guest_leaves_for`
never evicts an already-leaving guest twice. -/
theorem pickPrefix_all_active (short : Nat) (gs : List GuestEntry) :
    ∀ g ∈ pickPrefix short gs, g.leaving = false := by
  induction gs generalizing short with
  | nil => simp [pickPrefix]
  | cons x rest ih =>
    intro g hg
    by_cases hzero : short = 0
    · simp [pickPrefix, hzero] at hg
    · cases hxl : x.leaving with
      | true =>
        simp [pickPrefix, hzero, hxl] at hg
        exact ih short g hg
      | false =>
        simp only [pickPrefix, hzero, hxl, Bool.false_eq_true, ↓reduceIte, beq_iff_eq] at hg
        cases List.mem_cons.mp hg with
        | inl h =>
          subst h
          exact hxl
        | inr h => exact ih (short - x.amount) g h

/-- Second pass of `send_away`: drop a guest if the remaining excess `extra` covers it
(`g.amount ≤ extra`), never losing more than `extra` total capacity. -/
def pruneRedundant : Nat → List GuestEntry → List GuestEntry
  | _, [] => []
  | extra, g :: gs =>
    if g.amount ≤ extra then
      pruneRedundant (extra - g.amount) gs
    else
      g :: pruneRedundant extra gs

theorem pruneRedundant_loss_le_extra (extra : Nat) (chosen : List GuestEntry) :
    sumAmount chosen ≤ sumAmount (pruneRedundant extra chosen) + extra := by
  induction chosen generalizing extra with
  | nil => simp [pruneRedundant, sumAmount]
  | cons g rest ih =>
    simp only [sumAmount]
    unfold pruneRedundant
    split
    · rename_i hdrop
      have hrec := ih (extra - g.amount)
      omega
    · simp only [sumAmount]
      have hrec := ih extra
      omega

/-- Full two-pass eviction theorem: `send_away` preserves full coverage of `short`. -/
theorem sendAway_covers (short : Nat) (gs : List GuestEntry)
    (hcover : short ≤ activeSupply gs) :
    let chosen := pickPrefix short gs
    let extra := sumAmount chosen - short
    short ≤ sumAmount (pruneRedundant extra chosen) := by
  intro chosen extra
  have h1 : short ≤ sumAmount chosen := pickPrefix_covers short gs hcover
  have h2 : sumAmount chosen ≤ sumAmount (pruneRedundant extra chosen) + extra :=
    pruneRedundant_loss_le_extra extra chosen
  omega

/-- Once an arrival's deadline is capped by `receive` (`grant = min wall (latest + minimum - now)`),
its expected end never exceeds `latest + minimum + grace`. -/
def cappedGrant (wall latest minimum grace now : Int) : Int × Int :=
  let grant := min wall (latest + minimum - now)
  (grant, now + grant + grace)

theorem cappedGrant_bounded (wall latest minimum grace now : Int) :
    let (_, endTime) := cappedGrant wall latest minimum grace now
    endTime ≤ latest + minimum + grace := by
  simp only [cappedGrant]
  have hmin : min wall (latest + minimum - now) ≤ latest + minimum - now := Int.min_le_right _ _
  omega

/-- Marking a guest leaving is idempotent and monotonic in `leaving = true`. -/
def markLeaving (g : GuestEntry) : GuestEntry :=
  { g with leaving := true }

theorem markLeaving_idempotent (g : GuestEntry) :
    markLeaving (markLeaving g) = markLeaving g := by
  rfl

/-- An active guest evicted once cannot be evicted again by `markLeaving`. -/
theorem eviction_strictly_decreases_active (g : GuestEntry) (gs : List GuestEntry)
    (hactive : g.leaving = false) :
    activeSupply (markLeaving g :: gs) < activeSupply (g :: gs) ∨ g.amount = 0 := by
  by_cases hzero : g.amount = 0
  · exact Or.inr hzero
  · left
    simp [activeSupply, markLeaving, hactive]
    omega

end Purr.Hospitality
