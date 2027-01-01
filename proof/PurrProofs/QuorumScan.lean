/-!
# Quorum wait generations in the controller's HA store scanner

The worker captures a target under the notification lock, releases the lock
for file I/O, then publishes a result for that target. A generation names
a notification or wait. It need not equal a WAL offset.

The scan inputs describe observed I/O. A complete traversal accounts for
every expected entry, including successful metadata and regular-file checks.
For each selected file, coverage requires quorum confirmation of its bytes,
either in this scan or from a matching, previously confirmed transfer in
the same store. These are premises supplied by the replication layer.
The results below concern eligibility to acknowledge a quorum wait. They
do not guarantee eventual delivery, continued leadership or a timely wakeup.
-/

namespace Purr.QuorumScan

structure File where
  wal : Bool
  bytes : Nat
  covered : Bool

structure Scan where
  target : Nat
  opened : Bool
  traversed : Bool
  sameStore : Bool
  leader : Bool
  stopped : Bool
  files : List File

def Scan.complete (s : Scan) : Bool :=
  s.opened && s.traversed && s.sameStore && s.leader && !s.stopped &&
    s.files.any (fun f => f.wal && decide (0 < f.bytes)) && s.files.all (·.covered)

/-- The evidence required for a scan to discharge a new wait. -/
def Scan.valid (s : Scan) : Prop :=
  s.opened = true ∧ s.traversed = true ∧ s.sameStore = true ∧ s.leader = true ∧
    s.stopped = false ∧ (∃ f ∈ s.files, f.wal = true ∧ 0 < f.bytes) ∧
    ∀ f ∈ s.files, f.covered = true

theorem complete_iff (s : Scan) : s.complete = true ↔ s.valid := by
  simp [Scan.complete, Scan.valid, List.any_eq_true, List.all_eq_true, and_assoc]

/-- The generation update in `ha/daemon_bridge.rs`, compared by `conform`.
For inputs representable as u64 the result is one of the two inputs. -/
def confirmedGeneration (previous target : Nat) (complete : Bool) : Nat :=
  if complete then max previous target else previous

def finish (previous : Nat) (s : Scan) : Nat :=
  confirmedGeneration previous s.target s.complete

theorem incomplete_unchanged (previous : Nat) (s : Scan) (bad : ¬s.valid) :
    finish previous s = previous := by
  simp [finish, confirmedGeneration, complete_iff, bad]

theorem stale_unchanged (previous : Nat) (s : Scan) (stale : s.target ≤ previous) :
    finish previous s = previous := by
  simp [finish, confirmedGeneration, Nat.max_eq_left stale]

/-- Both directions matter. An incomplete scan preserves old confirmations,
and a successful retry can confirm only through its captured target. -/
theorem covered_iff (previous wanted : Nat) (s : Scan) :
    wanted ≤ finish previous s ↔ wanted ≤ previous ∨ (s.valid ∧ wanted ≤ s.target) := by
  by_cases h : s.valid
  · simp only [finish, confirmedGeneration, (complete_iff s).mpr h, ite_true, h, true_and]
    omega
  · simp [incomplete_unchanged previous s h, h]

theorem retry_confirms {previous : Nat} {failed retry : Scan}
    (bad : ¬failed.valid) (ok : retry.valid) (pending : previous < retry.target) :
    finish (finish previous failed) retry = retry.target := by
  rw [incomplete_unchanged previous failed bad]
  simp [finish, confirmedGeneration, (complete_iff retry).mpr ok,
    Nat.max_eq_right (Nat.le_of_lt pending)]

/-- Exact authorization after any finite prefix, even with out-of-order
targets, duplicate scans and an arbitrary number of failed retries. -/
theorem prefix_coverage (previous wanted : Nat) (scans : List Scan) :
    wanted ≤ scans.foldl finish previous ↔
      wanted ≤ previous ∨ ∃ s ∈ scans, s.valid ∧ wanted ≤ s.target := by
  induction scans generalizing previous with
  | nil => simp
  | cons s rest ih =>
    rw [List.foldl_cons, ih, covered_iff, or_assoc]
    simp

/-- Natural generations represent fresh u64 wait tickets only while a
successor exists. At exhaustion a new wait receives no ticket. -/
def nextTicket (dirty : Nat) : Option Nat :=
  if dirty < 2 ^ 64 - 1 then some (dirty + 1) else none

theorem exhausted : nextTicket (2 ^ 64 - 1) = none := by decide

theorem fresh_ticket {previous dirty wanted : Nat} (ordered : previous ≤ dirty)
    (issued : nextTicket dirty = some wanted) :
    previous < wanted ∧ dirty < wanted ∧ wanted < 2 ^ 64 := by
  unfold nextTicket at issued
  split at issued <;> simp_all <;> omega

/-- A writer notification or wait arriving after target capture remains
unconfirmed even if the in-flight scan eventually succeeds. -/
theorem later_notification {previous dirty wanted : Nat} {s : Scan}
    (ordered : previous ≤ dirty) (captured : s.target ≤ dirty) (newer : dirty < wanted) :
    finish previous s < wanted := by
  apply Nat.lt_of_not_ge
  intro allowed
  rcases (covered_iff previous wanted s).mp allowed with old | ⟨_, scan⟩ <;> omega

/-- The initial confirmed generation is at most the dirty counter at wait
creation. A fresh waiter needs an actual covering scan before it can pass. -/
theorem fresh_quorum_iff {previous dirty wanted : Nat} (scans : List Scan)
    (ordered : previous ≤ dirty) (issued : nextTicket dirty = some wanted) :
    wanted ≤ scans.foldl finish previous ↔ ∃ s ∈ scans, s.valid ∧ wanted ≤ s.target := by
  rw [prefix_coverage, or_iff_right (Nat.not_le.mpr (fresh_ticket ordered issued).1)]

/-- Before the repair, failing to open the store directory returned success.
The first waiter could pass with no WAL and no file acknowledgements. -/
theorem failed_open_witness :
    let s : Scan := ⟨1, false, false, true, true, false, []⟩
    nextTicket 0 = some 1 ∧ s.complete = false ∧
      confirmedGeneration 0 s.target (!s.opened || s.complete) = 1 ∧ finish 0 s = 0 := by
  decide

end Purr.QuorumScan
