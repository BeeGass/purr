/-!
# A checkpoint move

One dimension of two nodes. The source holds a movable amount m, plus s
which must stay. The destination already holds d. Job h needs the source.
These lemmas use integral amounts and assume no concurrent changes. The
live scheduler must still grant the actual destination after cleanup.
-/
namespace Purr.Relocation

def eligible (previous current now untilMs : Nat) : Bool :=
  decide (previous + 1 = current ∧ now < untilMs)

theorem no_wrap {n t limit : Nat} :
    eligible n 0 t limit = false := by
  simp [eligible]

theorem expires {n k t limit : Nat} (past : limit ≤ t) :
    eligible n k t limit = false := by
  simp [eligible]
  omega

theorem only_successor {n k t limit : Nat} (effective : eligible n k t limit) :
    n + 1 = k ∧ t < limit := by
  simpa [eligible] using effective

def fits (capA capB s d m h : Nat) : Prop :=
  s + m ≤ capA ∧ d ≤ capB ∧ capA < s + m + h ∧
    s + h ≤ capA ∧ d + m ≤ capB

theorem gain {a b s d m h : Nat} (ok : fits a b s d m h) :
    0 < m ∧ 0 < h ∧ a - (s+m) < h ∧ h ≤ a - s ∧ m ≤ b - d := by
  unfold fits at ok
  omega

theorem capacity_conserved {a b s d m h : Nat} (ok : fits a b s d m h) :
    (a - (s+m)) + (b-d) = (a - (s+h)) + (b - (d+m)) + h := by
  unfold fits at ok
  omega

theorem on_one_node_impossible {cap s d m h : Nat}
    (ok : fits cap cap s d m h) : cap < s + d + m + h := by
  unfold fits at ok
  omega

end Purr.Relocation
