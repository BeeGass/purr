/-!
# Resource vectors

One amount for every dimension of a node: cores, memory, each counted resource and
each device. Any number of dimensions. An entry past the end is zero, so that no
statement below has to mention lengths.

The Rust code uses `&[u32]` of one length per node; the operations here agree with it
on vectors of equal length.
-/

namespace Purr

/-- Free or wanted amounts, by dimension. -/
abbrev Vec := List Nat

/-- The amount in dimension `d`. -/
def amt (v : Vec) (d : Nat) : Nat := v.getD d 0

@[simp] theorem amt_nil (d : Nat) : amt [] d = 0 := by simp [amt]

@[simp] theorem amt_cons_zero (x : Nat) (v : Vec) : amt (x :: v) 0 = x := by simp [amt]

@[simp] theorem amt_cons_succ (x : Nat) (v : Vec) (d : Nat) : amt (x :: v) (d + 1) = amt v d := by
  simp [amt]

/-- Pointwise order. -/
def VLe (a b : Vec) : Prop := ∀ d, amt a d ≤ amt b d

theorem VLe.refl (a : Vec) : VLe a a := fun _ => Nat.le_refl _

theorem VLe.trans {a b c : Vec} (h : VLe a b) (g : VLe b c) : VLe a c :=
  fun d => Nat.le_trans (h d) (g d)

/-- `saturating_sub` in every dimension. -/
def vsub : Vec → Vec → Vec
  | [], _ => []
  | x :: xs, [] => x :: xs
  | x :: xs, y :: ys => (x - y) :: vsub xs ys

/-- Addition in every dimension. -/
def vadd : Vec → Vec → Vec
  | [], ys => ys
  | x :: xs, [] => x :: xs
  | x :: xs, y :: ys => (x + y) :: vadd xs ys

/-- The smaller amount in every dimension: `lower` in `skyline.rs`. -/
def vmin : Vec → Vec → Vec
  | [], _ => []
  | _ :: _, [] => []
  | x :: xs, y :: ys => min x y :: vmin xs ys

@[simp] theorem amt_vsub (a b : Vec) (d : Nat) : amt (vsub a b) d = amt a d - amt b d := by
  induction a, b using vsub.induct generalizing d with
  | case1 => simp [vsub]
  | case2 => simp [vsub]
  | case3 x xs y ys ih => cases d <;> simp [vsub, ih]

@[simp] theorem amt_vadd (a b : Vec) (d : Nat) : amt (vadd a b) d = amt a d + amt b d := by
  induction a, b using vadd.induct generalizing d with
  | case1 => simp [vadd]
  | case2 => simp [vadd]
  | case3 x xs y ys ih => cases d <;> simp [vadd, ih]

@[simp] theorem amt_vmin (a b : Vec) (d : Nat) : amt (vmin a b) d = min (amt a d) (amt b d) := by
  induction a, b using vmin.induct generalizing d with
  | case1 => simp [vmin]
  | case2 => simp [vmin]
  | case3 x xs y ys ih => cases d <;> simp [vmin, ih]

theorem vmin_le_left (a b : Vec) : VLe (vmin a b) a := fun d => by
  simp only [amt_vmin]; omega

theorem vmin_le_right (a b : Vec) : VLe (vmin a b) b := fun d => by
  simp only [amt_vmin]; omega

theorem le_vmin {x a b : Vec} (h : VLe x a) (g : VLe x b) : VLe x (vmin a b) := fun d => by
  have := h d; have := g d; simp only [amt_vmin]; omega

theorem amt_replicate_zero (n d : Nat) : amt (List.replicate n 0) d = 0 := by
  simp only [amt, List.getD_eq_getElem?_getD, List.getElem?_replicate]
  split <;> simp

theorem amt_set (v : Vec) (i x d : Nat) :
    amt (v.set i x) d = if i = d ∧ i < v.length then x else amt v d := by
  simp only [amt, List.getD_eq_getElem?_getD, List.getElem?_set]
  by_cases h : i = d
  · subst h
    by_cases g : i < v.length
    · simp [g]
    · simp [g]
  · simp [h]

/-- The largest of some numbers is at least each of them, and what it began with. -/
theorem le_foldl_max {α : Type} (f : α → Nat) (l : List α) (a : Nat) :
    a ≤ l.foldl (fun m x => max m (f x)) a ∧ ∀ x ∈ l, f x ≤ l.foldl (fun m x => max m (f x)) a := by
  induction l generalizing a with
  | nil => exact ⟨Nat.le_refl _, fun _ h => by cases h⟩
  | cons y l ih =>
    obtain ⟨base, each⟩ := ih (max a (f y))
    refine ⟨Nat.le_trans (Nat.le_max_left _ _) base, fun x hx => ?_⟩
    rcases List.mem_cons.mp hx with rfl | hx
    · exact Nat.le_trans (Nat.le_max_right _ _) base
    · exact each x hx

end Purr
