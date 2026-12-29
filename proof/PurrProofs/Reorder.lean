/-!
# Order and priority budget of a queue move

Higher priority wins, then the lower job ID. The caller supplies the
original rows once each. The identities and scope are checked in Rust.
-/
namespace Purr.Reorder

def bound (id other score : Nat) : Nat :=
  if id < other then score - 1 else score

def ceiling (id other score : Nat) (previous : Option (Nat × Nat)) : Option Nat :=
  let slot := bound id other score
  let cap := previous.elim slot fun p => min slot (bound id p.1 p.2)
  if cap = 0 then none else some cap

theorem respects {id other score actual : Nat}
    (positive : 0 < actual) (limited : actual ≤ bound id other score) :
    actual < score ∨ (actual = score ∧ other ≤ id) := by
  unfold bound at limited
  split at limited <;> omega

theorem order {id other score prior last cap : Nat}
    (ok : ceiling id other score (some (prior,last)) = some cap) :
    0 < cap ∧ cap ≤ bound id other score ∧ cap ≤ bound id prior last := by
  by_cases h : min (bound id other score) (bound id prior last) = 0
  · simp [ceiling, h] at ok
  · simp [ceiling, h] at ok
    omega

def proposed (nice priority base cap : Int) : Int :=
  let floor := max (min nice 0) (nice + priority - cap)
  if cap = 4294967294 then floor else max floor (base - cap)

def adjust (nice priority base cap : Int) : Option (Int × Int) :=
  let n := proposed nice priority base cap
  if 1 ≤ cap ∧ cap ≤ 4294967294 ∧ -2147483645 ≤ n ∧ n ≤ 2147483645 then
    some (n, min 4294967294 (max 1 (base - n)))
  else none

theorem guards {nice priority base cap n score : Int}
    (ok : adjust nice priority base cap = some (n, score)) :
    min nice 0 ≤ n ∧ nice + priority ≤ n + cap ∧ 1 ≤ score ∧ score ≤ cap := by
  simp only [adjust] at ok
  split at ok
  · by_cases h : cap = 4294967294 <;> simp [proposed, h] at ok <;> omega
  · contradiction

structure Row where
  oldNice : Int
  newNice : Int
  oldScore : Int
  cap : Int

theorem total (rs : List Row)
    (localBound : ∀ r ∈ rs, r.oldNice + r.oldScore ≤ r.newNice + r.cap) :
    (rs.map Row.oldNice).sum + (rs.map Row.oldScore).sum ≤
    (rs.map Row.newNice).sum + (rs.map Row.cap).sum := by
  induction rs with
  | nil => simp
  | cons a rs ih =>
    have head := localBound a (by simp)
    have tail := ih (fun b hb => localBound b (by simp [hb]))
    simp only [List.map_cons, List.sum_cons]
    omega

theorem no_nice_gain (rs : List Row)
    (localBound : ∀ r ∈ rs, r.oldNice + r.oldScore ≤ r.newNice + r.cap)
    (slots : (rs.map Row.cap).sum ≤ (rs.map Row.oldScore).sum) :
    (rs.map Row.oldNice).sum ≤ (rs.map Row.newNice).sum := by
  have h := total rs localBound
  omega

theorem floor_tie : ceiling 1 2 1 (some (2,1)) = none := by decide

end Purr.Reorder
