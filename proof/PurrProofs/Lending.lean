/-!
# The largest safe GPU offer

The unit charged by the supervisor is a whole MiB. Each job's allowance is
rounded down *after* multiplying by its number of shards. The controller
must support any division of the offer among guests, including one large job.
Theorems here concern a fixed budget after deductions, not future driver use.
-/

namespace Purr.Lending

/-- MiB allowed to one job on a card split into `parts` shards. -/
def cost (total parts count : Nat) : Nat := count * total / parts

/-- Largest aggregate number of shards consistent with the MiB budget. -/
def offer (total parts free : Nat) : Nat :=
  min parts (((free + 1) * parts - 1) / total)

theorem fits_iff {m p f k : Nat} (hm : 0 < m) (hp : 0 < p) :
    k ≤ offer m p f ↔ k ≤ p ∧ cost m p k ≤ f := by
  unfold offer cost
  rw [Nat.le_min, Nat.le_div_iff_mul_le hm]
  apply and_congr Iff.rfl
  have d : k * m / p < f + 1 ↔ k * m < (f + 1) * p := Nat.div_lt_iff_lt_mul hp
  have h : 0 < (f + 1) * p := Nat.mul_pos (Nat.succ_pos _) hp
  omega

theorem offer_safe {m p : Nat} (hm : 0 < m) (hp : 0 < p) (f : Nat) :
    cost m p (offer m p f) ≤ f :=
  ((fits_iff hm hp).mp (Nat.le_refl _)).2

theorem offer_maximal {m p f k : Nat} (hm : 0 < m) (hp : 0 < p)
    (more : offer m p f < k) (physical : k ≤ p) : f < cost m p k := by
  exact Nat.lt_of_not_ge fun fits =>
    Nat.not_le_of_lt more ((fits_iff hm hp).mpr ⟨physical, fits⟩)

/-- Splitting an allocation cannot increase its aggregate allowance. -/
theorem split_le {p : Nat} (hp : 0 < p) (m : Nat) (xs : List Nat) :
    (xs.map (cost m p)).sum ≤ cost m p xs.sum := by
  induction xs with
  | nil => simp [cost]
  | cons k xs ih =>
    simp only [List.map_cons, List.sum_cons]
    refine Nat.le_trans (Nat.add_le_add_left ih _) ?_
    unfold cost
    rw [Nat.le_div_iff_mul_le hp, Nat.add_mul, Nat.add_mul]
    exact Nat.add_le_add (Nat.div_mul_le_self _ _) (Nat.div_mul_le_self _ _)

theorem all_partitions_safe {m p f : Nat} (hm : 0 < m) (hp : 0 < p)
    (xs : List Nat) (fits : xs.sum ≤ offer m p f) :
    (xs.map (cost m p)).sum ≤ f :=
  Nat.le_trans (split_le hp m xs) ((fits_iff hm hp).mp fits).2

/-- A guest asked to leave remains charged until the node confirms it has left. -/
theorem admit_iff {m p f held want : Nat} (hm : 0 < m) (hp : 0 < p) (hw : 0 < want) :
    want ≤ offer m p f - held ↔
      held + want ≤ p ∧ cost m p (held + want) ≤ f := by
  rw [← fits_iff hm hp]
  omega

/-- The old per-shard truncation overcommits this card. -/
example : 6 / (11 / 4) = 3 ∧ cost 11 4 3 > 6 ∧ offer 11 4 6 = 2 := by decide

end Purr.Lending
