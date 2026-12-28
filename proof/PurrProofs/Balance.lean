/-!
# Elastic batch allocation

Work is divisible into whole items. Each active rank must take at least one.
Rate is measured in thousandths of an item per second. A rank with constant
rate r can finish floor(r * t / 1000000) items in t milliseconds. The
saturation point is the greatest global batch accepted by the protocol.
-/
namespace Purr.Balance

def capacity (rate ms : Nat) : Nat := min 4294967295 (rate * ms / 1000000)

def caps (rates : List Nat) (ms : Nat) : List Nat :=
  rates.map (fun r => capacity r ms)

/-- A witness is one positive item count per worker bounded by its capacity. -/
inductive Fits : List Nat → List Nat → Prop
  | nil : Fits [] []
  | cons {x c : Nat} {xs cs : List Nat}
      (pos : 0 < x) (le : x ≤ c) (next : Fits xs cs) : Fits (x::xs) (c::cs)

def Enough (cs : List Nat) (total : Nat) : Prop :=
  (∀ c ∈ cs, 0 < c) ∧ cs.length ≤ total ∧ total ≤ cs.sum

theorem necessary {xs cs : List Nat} (h : Fits xs cs) : Enough cs xs.sum := by
  induction h with
  | nil => simp [Enough]
  | @cons x c xs cs pos le _ ih =>
    obtain ⟨hp,hl,hs⟩ := ih
    refine ⟨?_, ?_, ?_⟩
    · intro y hy
      rcases List.mem_cons.mp hy with rfl | hy
      · omega
      · exact hp _ hy
    · simp only [List.length_cons, List.sum_cons]
      omega
    · simp only [List.sum_cons]
      omega

/-- Leave at least one item for each remaining worker. -/
def allocate : List Nat → Nat → List Nat
  | [], _ => []
  | c::cs, n =>
    let x := min c (n - cs.length)
    x :: allocate cs (n - x)

theorem positive_sum {cs : List Nat} (h : ∀ c ∈ cs, 0 < c) :
    cs.length ≤ cs.sum := by
  induction cs with
  | nil => exact Nat.le_refl 0
  | cons c cs ih =>
    have hc := h c (by simp)
    have rest := ih (fun y hy => h y (List.mem_cons_of_mem c hy))
    simp only [List.length_cons, List.sum_cons]
    omega

theorem covers {cs : List Nat} {n : Nat} (h : Enough cs n) :
    Fits (allocate cs n) cs ∧ (allocate cs n).sum = n := by
  induction cs generalizing n with
  | nil =>
    have zero := h.2.2
    simp only [List.sum_nil] at zero
    exact ⟨.nil, by simp [allocate, Nat.eq_zero_of_le_zero zero]⟩
  | cons c cs ih =>
    obtain ⟨positive,hl,hs⟩ := h
    have hc := positive c (by simp)
    simp only [List.length_cons, List.sum_cons] at hl hs
    let x := min c (n - cs.length)
    have enough := positive_sum (cs := cs) (fun y hy => positive y (List.mem_cons_of_mem c hy))
    have tail : Enough cs (n - x) := by
      refine ⟨fun y hy => positive y (List.mem_cons_of_mem c hy), ?_, ?_⟩ <;> unfold x <;> omega
    obtain ⟨ok, total⟩ := ih tail
    change Fits (x :: allocate cs (n - x)) (c :: cs) ∧
      (x :: allocate cs (n - x)).sum = n
    refine ⟨.cons (by unfold x; omega) (by unfold x; omega) ok, ?_⟩
    rw [List.sum_cons, total]
    unfold x
    omega

theorem capacity_mono (r : Nat) {s t : Nat} (h : s ≤ t) :
    capacity r s ≤ capacity r t := by
  have hm : r * s / 1000000 ≤ r * t / 1000000 :=
    Nat.div_le_div_right (Nat.mul_le_mul_left r h)
  unfold capacity
  omega

theorem later {xs rates : List Nat} {s t : Nat} (h : s ≤ t)
    (ok : Fits xs (caps rates s)) : Fits xs (caps rates t) := by
  induction rates generalizing xs with
  | nil => exact ok
  | cons r rs ih =>
    simp only [caps, List.map_cons] at ok ⊢
    cases ok with
    | cons pos le tail => exact .cons pos (Nat.le_trans le (capacity_mono r h)) (ih tail)

/-- Certificate for a search result. No positive integral assignment of the
    same total can finish earlier, including a different greedy ordering. -/
theorem optimal {rates xs : List Nat} {n t s : Nat}
    (ok : Enough (caps rates t) n)
    (boundary : ¬ Enough (caps rates (t-1)) n)
    (alt : Fits xs (caps rates s)) (total : xs.sum = n) :
    Fits (allocate (caps rates t) n) (caps rates t) ∧
    (allocate (caps rates t) n).sum = n ∧ t ≤ s := by
  refine ⟨(covers ok).1, (covers ok).2, ?_⟩
  apply Classical.byContradiction
  intro early
  have le : s ≤ t - 1 := by omega
  exact boundary (total ▸ necessary (later le alt))

end Purr.Balance
