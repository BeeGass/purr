/-!
# Pressure ranking
All preferences compare feasible alternatives only. Lower is better. The
network term combines overlapping observations and reservations by maximum.
-/
namespace Purr.Pressure

def load (reserved measured capacity : Nat) : Nat :=
  if capacity = 0 then 0 else min 10000 (max reserved measured * 1000 / capacity)

def score (miss : Bool) (path watts inlet gpu queue : Nat) : Nat :=
  (if miss then 1048576 else 0) + min path 10000 * 10 +
    min watts 1000000 / 100 + min inlet 150 * 50 + min gpu 150 * 25 +
    min queue 100000 / 10

theorem load_mono {r R m M : Nat} (c : Nat) (hr : r ≤ R) (hm : m ≤ M) :
    load r m c ≤ load R M c := by
  unfold load
  split
  · exact .refl
  · have h : max r m * 1000 / c ≤ max R M * 1000 / c :=
      Nat.div_le_div_right (by omega)
    omega

theorem max_not_sum (r m c : Nat) : load r m c = load (max r m) 0 c := by
  simp [load]

theorem bounded (p w i g q : Nat) : score false p w i g q ≤ 131250 := by
  simp [score]
  omega

theorem cache_first (p w i g q a b c d e : Nat) :
    score false p w i g q + 150000 < score true a b c d e := by
  have h := bounded p w i g q
  simp only [score] at *
  split <;> simp_all <;> omega

theorem hotter_never_better {a b c d e f g h i j : Nat}
    (miss : Bool) (p : a ≤ f) (w : b ≤ g) (t : c ≤ h) (u : d ≤ i) (v : e ≤ j) :
    score miss a b c d e ≤ score miss f g h i j := by
  unfold score
  omega

end Purr.Pressure
