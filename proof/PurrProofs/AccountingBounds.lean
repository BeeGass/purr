import PurrProofs.Accrual
import PurrProofs.Node

/-!
# Checks for accounting observations

The CPU estimate is for the fault simulator's nonexclusive requests. It
generates positive task and CPU counts, no tasks-per-node override, and
at most two threads per core. There is no extra CPU charge for devices,
specialization or a partition memory adjustment in this fragment. Counts
and products in the generator fit the Rust accumulators.

The history and guest checks below concern a pending attempt's clock and
one three-node batch result, respectively.
-/

namespace Purr.AccountingBounds

/-- Node counts are additive within one feature expression. The preferred
expression replaces the ordinary constraint when trying another placement. -/
structure Request where
  minNodes : Nat
  maxNodes : Option Nat
  tasks : Option Nat
  cpus : Option Nat
  named : Nat
  exclusive : Bool
  ordinary : List Nat
  preferred : List Nat

def requested (r : Request) : Nat := max (r.tasks.getD r.minNodes) r.minNodes

def counted (r : Request) (counts : List Nat) : Nat :=
  if counts.sum ≤ r.maxNodes.getD counts.sum then counts.sum else 0

def totalTasks (r : Request) : Nat :=
  max (requested r) (max r.named (max (counted r r.ordinary) (counted r r.preferred)))

/-- Upper bounds for the entire allocation and for one node, in that order. -/
def cpuBounds (r : Request) : Option (Nat × Nat) :=
  if r.exclusive then none else
    let perTask := 2 * r.cpus.getD 1
    some (totalTasks r * perTask, requested r * perTask)

theorem counted_le (r : Request) (counts : List Nat) (k : Nat) :
    counted r counts ≤ k ↔ (counts.sum ≤ r.maxNodes.getD counts.sum → counts.sum ≤ k) := by
  unfold counted
  split <;> omega

/-- The smallest common upper bound covers either feasible count separately.
Adding the two counts would lose the reverse implication. -/
theorem totalTasks_le (r : Request) (k : Nat) :
    totalTasks r ≤ k ↔ requested r ≤ k ∧ r.named ≤ k ∧
      (r.ordinary.sum ≤ r.maxNodes.getD r.ordinary.sum → r.ordinary.sum ≤ k) ∧
      (r.preferred.sum ≤ r.maxNodes.getD r.preferred.sum → r.preferred.sum ≤ k) := by
  simp only [totalTasks, Nat.max_le, counted_le]

/-- Each other node requires at least one task. -/
private theorem other_tasks (xs : List Nat) (pos : ∀ x ∈ xs, 0 < x) :
    xs.length ≤ xs.sum ∧ ∀ x ∈ xs, x + xs.length ≤ xs.sum + 1 := by
  induction xs with
  | nil => simp
  | cons a xs ih =>
    have ha := pos a (by simp)
    obtain ⟨len, rest⟩ := ih fun x hx => pos x (List.mem_cons_of_mem _ hx)
    simp only [List.length_cons, List.sum_cons, List.mem_cons]
    refine ⟨by omega, ?_⟩
    rintro x (rfl | hx)
    · omega
    · have := rest x hx
      omega

/-- A task can cost a whole core even when it asks for only one CPU. -/
theorem node_charge (n : Node) (sh : Shape) (t : Nat)
    (threads : 1 ≤ n.threads ∧ n.threads ≤ 2) (shared : sh.exclusive = false)
    (pos : 0 < t) (cpu : 0 < sh.cpusPerTask) :
    n.coresFor sh t * n.threads ≤ t * (2 * sh.cpusPerTask) := by
  have needed := Nat.mul_pos pos cpu
  have bound : n.coresFor sh t ≤ t * sh.cpusPerTask := by
    have cases' : n.threads = 1 ∨ n.threads = 2 := by omega
    rcases cases' with h | h <;> cases ht : sh.oneThread <;>
      simp [Node.coresFor, shared, ht, divCeil, h, satMul] <;> omega
  rw [Nat.mul_comm 2, ← Nat.mul_assoc]
  exact Nat.mul_le_mul bound threads.2

def charge (sh : Shape) (p : Node × Nat) : Nat := p.1.coresFor sh p.2 * p.1.threads

private theorem sum_charge (sh : Shape) (ps : List (Node × Nat)) (u : Nat)
    (each : ∀ p ∈ ps, charge sh p ≤ p.2 * u) :
    (ps.map (charge sh)).sum ≤ (ps.map Prod.snd).sum * u := by
  induction ps with
  | nil => simp
  | cons a ps ih =>
    simp only [List.map_cons, List.sum_cons, Nat.add_mul]
    exact Nat.add_le_add (each a (by simp)) (ih fun p hp => each p (List.mem_cons_of_mem _ hp))

/-- A placement uses one of the two expressions. Its task count can exceed
the requested count only to put one task on every required node. Neither
the total nor the per-node estimate assumes a particular placement order. -/
theorem placement_sound (r : Request) (sh : Shape) (ps : List (Node × Nat)) (counts : List Nat)
    (shared : r.exclusive = false) (ordinary : sh.exclusive = false)
    (cpu : sh.cpusPerTask = r.cpus.getD 1) (cpuPos : 0 < sh.cpusPerTask)
    (positive : 0 < requested r) (choice : counts = r.ordinary ∨ counts = r.preferred)
    (cap : counts.sum ≤ r.maxNodes.getD counts.sum)
    (required : max r.named counts.sum ≤ ps.length)
    (tasks : (ps.map Prod.snd).sum ≤ max (requested r) (max r.named counts.sum))
    (valid : ∀ p ∈ ps, 0 < p.2 ∧ 1 ≤ p.1.threads ∧ p.1.threads ≤ 2) :
    ∃ all most, cpuBounds r = some (all, most) ∧ (ps.map (charge sh)).sum ≤ all ∧
      ∀ p ∈ ps, charge sh p ≤ most := by
  obtain ⟨request, names, left, right⟩ := (totalTasks_le r _).mp (Nat.le_refl _)
  have width : counts.sum ≤ totalTasks r := by
    rcases choice with rfl | rfl
    · exact left cap
    · exact right cap
  have enough : (ps.map Prod.snd).sum ≤ totalTasks r := by omega
  have unit : ∀ p ∈ ps, charge sh p ≤ p.2 * (2 * sh.cpusPerTask) := by
    intro p hp
    exact node_charge _ _ _ (valid p hp).2 ordinary (valid p hp).1 cpuPos
  simp only [cpuBounds, shared, Bool.false_eq_true, ↓reduceIte, ← cpu]
  refine ⟨_, _, rfl, Nat.le_trans (sum_charge sh ps _ unit) (Nat.mul_le_mul_right _ enough), ?_⟩
  have pos : ∀ t ∈ ps.map Prod.snd, 0 < t := by
    intro t ht
    obtain ⟨p, hp, rfl⟩ := List.mem_map.mp ht
    exact (valid p hp).1
  intro p hp
  have nonempty := List.length_pos_of_mem hp
  have rest := (other_tasks _ pos).2 p.2 (List.mem_map_of_mem hp)
  rw [List.length_map] at rest
  exact Nat.le_trans (unit p hp) (Nat.mul_le_mul_right _ (by omega))

/-- The two counted nodes in seed 75003619 may each charge one two-thread
core. An observer considering only the ordinary constraint would allow two. -/
theorem preferred_witness :
    cpuBounds ⟨1, none, some 1, some 1, 0, false, [], [1, 1]⟩ = some (4, 2) ∧
    cpuBounds ⟨1, some 1, some 1, some 1, 0, false, [], [1, 1]⟩ = some (2, 2) := by
  decide

/-- A visible pending task with an explicit age clock. The history query
uses a strict upper bound, while age uses the view's observation time. -/
def historyRow (submitted upper observed : Nat) (clock : Accrual.Clock) : Option Nat :=
  if submitted < upper then some (Accrual.earned clock observed / 1000) else none

theorem row_iff (submitted upper observed seconds : Nat) (clock : Accrual.Clock) :
    historyRow submitted upper observed clock = some seconds ↔
      submitted < upper ∧ Accrual.earned clock observed / 1000 = seconds := by
  by_cases h : submitted < upper <;> simp [historyRow, h]

theorem same_tick (submitted observed : Nat) (clock : Accrual.Clock) :
    historyRow submitted submitted observed clock = none := by
  simp [historyRow]

/-- Advancing only the selection boundary by one second admits a same-tick
submission without giving the task one second of unearned priority. -/
theorem next_second (submitted client observed : Nat) (clock : Accrual.Clock)
    (ordered : submitted ≤ client) :
    historyRow submitted (client + 1000) observed clock =
      some (Accrual.earned clock observed / 1000) :=
  (row_iff ..).mpr ⟨by omega, rfl⟩

end Purr.AccountingBounds

namespace Purr.GuestReports

/- The guest example from seed 70047331, restricted to the script exiting
with code 2, a peer acknowledging a yield and another peer timing out.
An acknowledgement is provisional. The script's own exit replaces it,
and a peer's natural timeout has precedence over both. -/

inductive Report where
  | exitTwo | yielded | timeLimit
  deriving DecidableEq

inductive Result where
  | waiting | failed | preempted | timeout
  deriving DecidableEq

def receive (s : Result) (r : Report) : Result :=
  match s, r with
  | .timeout, _ | _, .timeLimit => .timeout
  | _, .exitTwo => .failed
  | .waiting, .yielded => .preempted
  | _, .yielded => s

/-- The old rule let a yield acknowledgement mask a later natural timeout. -/
def stickyYield (s : Result) (r : Report) : Result :=
  if s = .preempted ∧ r = .timeLimit then s else receive s r

def reports : List Report := [.exitTwo, .yielded, .timeLimit]

theorem old_order_witness :
    [.yielded, .timeLimit, .exitTwo].foldl stickyYield .waiting = .failed ∧
    [.timeLimit, .yielded, .exitTwo].foldl stickyYield .waiting = .timeout := by
  decide

theorem timeout_iff (xs : List Report) (s : Result) :
    xs.foldl receive s = .timeout ↔ s = .timeout ∨ Report.timeLimit ∈ xs := by
  induction xs generalizing s with
  | nil => simp
  | cons a xs ih =>
    have step : receive s a = .timeout ↔ s = .timeout ∨ Report.timeLimit = a := by
      cases s <;> cases a <;> decide
    rw [List.foldl_cons, ih, step, List.mem_cons, or_assoc]

/-- All six report orders give the same terminal class. -/
theorem timeout_of_order {xs : List Report} (order : xs.Perm reports) :
    xs.foldl receive .waiting = .timeout :=
  (timeout_iff ..).mpr (.inr (order.mem_iff.mpr (by simp [reports])))

end Purr.GuestReports

namespace Purr.ClientReports

/- Two reports from different nodes. ClientGone before an order establishes
cancellation. In answer to a disconnect order it merely acknowledges that
order and cannot erase the other node's independent timeout. -/

inductive Report where
  | clientGone | timeLimit

inductive Result where
  | waiting | cancelled | timeout
  deriving DecidableEq

def receive (ordered : Bool) (s : Result) (r : Report) : Result :=
  match s, r with
  | .waiting, .clientGone => if ordered then .waiting else .cancelled
  | .waiting, .timeLimit => .timeout
  | terminal, _ => terminal

def classify (ordered : Bool) : Result :=
  [.clientGone, .timeLimit].foldl (receive ordered) .waiting

theorem spontaneous_stays_cancelled (rest : List Report) :
    (Report.clientGone :: rest).foldl (receive false) .waiting = .cancelled := by
  change rest.foldl (receive false) .cancelled = .cancelled
  induction rest with
  | nil => rfl
  | cons _ _ ih => exact ih

theorem timeout_iff_ordered (ordered : Bool) :
    classify ordered = .timeout ↔ ordered = true := by
  cases ordered <;> decide

end Purr.ClientReports
