/-!
# Commits that are kept in memory until the log has them

`crates/store/src/front.rs`. Two files are used in turn. A commit is kept only if everything before
it is kept or on disk, and a file is emptied only once the disk has all that is in it. From that
follows, for any order of commits, flushes and turns:

* what was kept and is not on disk is in one of the two files (`Good.keep`, `Good.settle`), so a
  start that reads them after the log has every commit that was counted (`nothing_is_lost`),
* if another program has gone on with the log in the meantime, either the files are refused or they
  add nothing (`one_past`). Without the rule on gaps that is false (`a_gap_mixes_two_pasts`).

The program `conform` runs `keep` on the sequences that the Rust test makes up (`front-files`).
`proof/tla/StoreFiles.tla` puts this together with the log, the history and snapshots.
-/

namespace Purr.FrontFiles

structure Half where
  /-- The numbers of the commits in it. -/
  commits : List Nat
  size : Nat
  last : Nat
  deriving Repr

structure Front where
  /-- The one that is being written to. -/
  now : Half
  other : Half
  /-- Which of the two files that is. -/
  second : Bool
  deriving Repr

/-- The size of a file with nothing in it. -/
def header : Nat := 24

def empty : Front :=
  { now := ⟨[], header, 0⟩, other := ⟨[], header, 0⟩, second := false }

/-- True if the other file is used from now on. -/
def turns (limit durable : Nat) (front : Front) : Bool :=
  decide (limit ≤ front.now.size) && decide (front.other.last ≤ durable)

/-- `Front::keep`: commit `n` of this size is added. -/
def keep (limit durable n size : Nat) (front : Front) : Front :=
  if turns limit durable front then
    { now := ⟨[n], header + size, n⟩, other := front.now, second := !front.second }
  else
    { front with now := ⟨n :: front.now.commits, front.now.size + size, n⟩ }

def Front.has (front : Front) (n : Nat) : Prop :=
  n ∈ front.now.commits ∨ n ∈ front.other.commits

/-- What holds between any two steps, if the disk has the commits up to `durable` and those up to
`kept` are counted. -/
structure Good (front : Front) (durable kept : Nat) : Prop where
  nowLast : ∀ n ∈ front.now.commits, n ≤ front.now.last
  otherLast : ∀ n ∈ front.other.commits, n ≤ front.other.last
  within : ∀ n, front.has n → n ≤ kept
  whole : ∀ n, durable < n → n ≤ kept → front.has n

theorem Good.empty (n : Nat) : Good empty n n where
  nowLast := by simp [FrontFiles.empty]
  otherLast := by simp [FrontFiles.empty]
  within := by simp [FrontFiles.empty, Front.has]
  whole := by intro m above upto; omega

/-- The disk gets on, also past what was kept. -/
theorem Good.settle {front : Front} {durable kept later : Nat} (good : Good front durable kept)
    (more : durable ≤ later) : Good front later (max kept later) where
  nowLast := good.nowLast
  otherLast := good.otherLast
  within := fun n has => Nat.le_trans (good.within n has) (Nat.le_max_left _ _)
  whole := by
    intro n above upto
    exact good.whole n (by omega) (by omega)

/-- `Store::keep` gives a commit to the front files only if it is the next one. -/
theorem Good.keep {front : Front} {durable kept n size limit : Nat}
    (good : Good front durable kept) (next : n = kept + 1) :
    Good (keep limit durable n size front) durable n := by
  unfold FrontFiles.keep
  by_cases turn : turns limit durable front = true
  · have gone : front.other.last ≤ durable := by
      simp [turns] at turn
      exact turn.2
    simp only [turn, ite_true]
    refine ⟨by simp, good.nowLast, ?_, ?_⟩
    · intro m has
      rcases has with here | there
      · simp at here; omega
      · have := good.within m (.inl there); omega
    · intro m above upto
      by_cases new : m = n
      · exact .inl (by simp [new])
      · rcases good.whole m above (by omega) with here | there
        · exact .inr here
        · have := good.otherLast m there; omega
  · rw [Bool.not_eq_true] at turn
    simp only [turn, Bool.false_eq_true, ite_false]
    refine ⟨?_, good.otherLast, ?_, ?_⟩
    · intro m member
      simp at member
      rcases member with rfl | member
      · exact Nat.le_refl _
      · have := good.within m (.inl member)
        show m ≤ n
        omega
    · intro m has
      rcases has with here | there
      · simp at here
        rcases here with rfl | here
        · omega
        · have := good.within m (.inl here); omega
      · have := good.within m (.inr there); omega
    · intro m above upto
      by_cases new : m = n
      · exact .inl (by simp [new])
      · rcases good.whole m above (by omega) with here | there
        · exact .inl (by simp [here])
        · exact .inr there

/-! ## A start -/

/-- `Left::after`: the log goes up to `last`, and is continued as long as the next commit is
there. -/
def continued (has : Nat → Bool) (last : Nat) : Nat → Nat
  | 0 => last
  | fuel + 1 => if has (last + 1) then continued has (last + 1) fuel else last

theorem continued_ge (has : Nat → Bool) (last fuel : Nat) : last ≤ continued has last fuel := by
  induction fuel generalizing last with
  | zero => simp [continued]
  | succ fuel ih =>
    unfold continued
    split
    · exact Nat.le_trans (Nat.le_succ last) (ih (last + 1))
    · exact Nat.le_refl last

theorem continued_reaches {has : Nat → Bool} {last kept fuel : Nat}
    (whole : ∀ n, last < n → n ≤ kept → has n = true) (enough : kept ≤ last + fuel) :
    kept ≤ continued has last fuel := by
  induction fuel generalizing last with
  | zero => simpa [continued] using enough
  | succ fuel ih =>
    unfold continued
    by_cases more : last < kept
    · rw [ite_eq_left (whole (last + 1) (by omega) (by omega))]
      exact ih (fun n above upto => whole n (by omega) upto) (by omega)
    · split
      · exact Nat.le_trans (by omega) (continued_ge has (last + 1) fuel)
      · omega

/-- The process may end at any time. The log then goes up to `last`, which is at least what the
disk had. Everything that was counted is there again. -/
theorem nothing_is_lost {front : Front} {durable kept last fuel : Nat} {has : Nat → Bool}
    (good : Good front durable kept) (reads : ∀ n, front.has n → has n = true)
    (log : durable ≤ last) (enough : kept ≤ last + fuel) :
    kept ≤ continued has last fuel :=
  continued_reaches (fun n above upto => reads n (good.whole n (by omega) upto)) enough

/-! ## Independent backups and restarts

An owner represents a boot, device and persistent directory inode. The environment must
distinguish independent live directories. A fresh generation is selected on every open.
No runtime state from another owner may contribute to the recovered prefix. -/

def recovered (sameOwner intact : Bool) (last : Nat) (kept : List Nat) : Option Nat :=
  if !sameOwner then some last
  else if intact then some (continued kept.contains last kept.length)
  else none

theorem independent_copy (intact : Bool) (last : Nat) (kept : List Nat) :
    recovered false intact last kept = some last := by
  simp [recovered]

theorem broken_owned_log_stops (last : Nat) (kept : List Nat) :
    recovered true false last kept = none := by
  simp [recovered]

theorem owned_recovery_covers_prefix (last upto : Nat) (kept : List Nat)
    (covered : ∀ n, last < n → n ≤ upto → kept.contains n = true)
    (enough : upto ≤ last + kept.length) :
    ∃ n, recovered true true last kept = some n ∧ upto ≤ n := by
  exact ⟨continued kept.contains last kept.length, rfl, continued_reaches covered enough⟩

def mayDelete (sameOwner sameGeneration : Bool) : Bool := sameOwner && sameGeneration

theorem no_foreign_retirement (sameOwner sameGeneration : Bool)
    (unrelated : sameOwner = false ∨ sameGeneration = false) :
    mayDelete sameOwner sameGeneration = false := by
  rcases unrelated with h | h <;> simp [mayDelete, h]

/-! ## Another program in between -/

/-- `Left::compare`: where both have a commit, it is the same. -/
def Fits {C : Type} (has : Nat → Bool) (past log : Nat → C) (last : Nat) : Prop :=
  ∀ n, has n = true → n ≤ last → past n = log n

/-- A program that knows nothing of the front files has gone on with the log from commit `from_`,
and its first commit is not the one that is kept under that number. Then the files are refused, or
there is nothing in them that could be added. -/
theorem one_past {C : Type} {front : Front} {durable kept from_ last fuel : Nat}
    {has : Nat → Bool} {past log : Nat → C} (good : Good front durable kept)
    (reads : ∀ n, has n = true ↔ front.has n) (log_ : durable ≤ from_) (more : from_ < last)
    (differs : past (from_ + 1) ≠ log (from_ + 1)) :
    ¬ Fits has past log last ∨ continued has last fuel = last := by
  by_cases reached : from_ + 1 ≤ kept
  · refine .inl fun fits => differs ?_
    exact fits (from_ + 1) ((reads _).2 (good.whole _ (by omega) reached)) (by omega)
  · refine .inr ?_
    cases fuel with
    | zero => rfl
    | succ fuel =>
      unfold continued
      split
      · rename_i there
        have := good.within _ ((reads _).1 there)
        omega
      · rfl

/-- Kept: commit 2, after the attempt to keep commit 1 had failed. The process ends, and another
program makes its own commit 1. Nothing contradicts it, and commit 2 of the one past is put behind
commit 1 of the other. TLC found this in the first version of `StoreFiles.tla`. -/
theorem a_gap_mixes_two_pasts :
    ∃ (has : Nat → Bool) (past log : Nat → Nat),
      Fits has past log 1 ∧ past 1 ≠ log 1 ∧ continued has 1 1 = 2 :=
  ⟨fun n => n == 2, fun n => n, fun n => n + 10,
    by intro n there upto; simp at there; omega, by decide, by decide⟩

/-! ## For the comparison with the program -/

/-- The file in use, its size and its last commit after each step; a step is how far the disk is
and how long the commit. -/
def trace (limit : Nat) : Front → Nat → List (Nat × Nat) → List (Bool × Nat × Nat)
  | _, _, [] => []
  | front, n, (durable, size) :: rest =>
    let front := keep limit durable n size front
    (front.second, front.now.size, front.now.last) :: trace limit front (n + 1) rest

end Purr.FrontFiles
