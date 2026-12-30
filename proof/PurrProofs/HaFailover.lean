/-!
# High-availability failover, quorum safety, fencing, and bounded redirects

Models and verifies five HA safety and termination mechanisms in Purr:
1. **Unbounded majority quorum intersection** (`crates/ctld/src/ha.rs`):
   `quorum`, `quorum_majority_sum`, `majority_quorum_intersection`,
   `single_leader_per_epoch`, `single_leader_per_epoch_fn`.
2. **2-node + witness arbiter** (`crates/ctld/src/ha/runtime.rs`):
   `WitnessArbiter.vote`, `witness_rejects_stale_epoch`,
   `witness_highestEpoch_monotone`, `witness_votes_preserved`,
   `witness_single_winner_per_epoch`, `witness_two_node_no_split_brain`.
3. **Monotonic `EpochCursor` & durable node `LeaderFence`**
   (`crates/store/src/ha.rs`, `crates/node/src/daemon/epoch.rs`):
   `EpochCursor.accept`, `epochCursor_strict_lex`, `epochCursor_acceptAll_strict_lex`,
   `LeaderFence.load`, `LeaderFence.accept`, `leaderFence_rejects_stale`,
   `leaderFence_monotone`, `leaderFence_survives_reload`.
4. **Standby WAL truncation floor** (`crates/store/src/ha.rs`):
   `truncationFloor`, `truncationFloor_le_snapshot`,
   `truncationFloor_preserves_every_standby`, `truncationFloor_is_greatest`.
5. **Bounded client `RedirectTracker`** (`crates/net/src/retry.rs`):
   `RedirectTracker.follow`, `redirect_epoch_monotone`, `redirect_no_revisit`,
   `redirect_progress_rank_decreases`, `redirect_termination_bound`,
   `redirect_exceeds_maxHops_rejected`.

Each section also includes concrete `#guard` checks mirroring the Rust unit tests and
negative counterexamples showing why dropping the corresponding safety hypothesis fails.
-/

namespace Purr.HaFailover

/-! ## 1. Unbounded Majority Quorum Intersection -/

/-- Strict majority quorum size for `n` voters, matching `ElectionState::quorum`
and `QuorumTracker::committed_seq`. -/
def quorum (n : Nat) : Nat :=
  n / 2 + 1

/-- Any two strict majorities sum strictly above `n`. -/
theorem quorum_majority_sum (n : Nat) : n < quorum n + quorum n := by
  simp only [quorum]
  omega

/-- Helper: erasing a member strictly decreases list length by 1. -/
private theorem length_erase_succ {α : Type} [DecidableEq α] {a : α} {xs : List α}
    (ha : a ∈ xs) : xs.length = (xs.erase a).length + 1 := by
  induction xs with
  | nil => cases ha
  | cons x rest ih =>
    by_cases hxa : x = a
    · subst hxa
      simp [List.erase_cons_head]
    · have hrest : a ∈ rest := by
        cases List.mem_cons.mp ha with
        | inl h => exact absurd h.symm hxa
        | inr h => exact h
      have hxne : (x == a) = false := beq_false_of_ne hxa
      have hlen := ih hrest
      simp only [List.erase_cons, hxne, Bool.false_eq_true, ↓reduceIte, List.length_cons]
      omega

/-- Helper: distinct elements of `xs` remain in `ys.erase a`. -/
private theorem mem_erase_of_mem_of_ne {α : Type} [DecidableEq α] {a x : α} {ys : List α}
    (hne : x ≠ a) (hx : x ∈ ys) : x ∈ ys.erase a := by
  induction ys with
  | nil => cases hx
  | cons y rest ih =>
    by_cases hya : y = a
    · subst hya
      rw [List.erase_cons_head]
      cases List.mem_cons.mp hx with
      | inl h => exact absurd h hne
      | inr h => exact h
    · have hyne : (y == a) = false := beq_false_of_ne hya
      simp only [List.erase_cons, hyne, Bool.false_eq_true, ↓reduceIte, List.mem_cons]
      cases List.mem_cons.mp hx with
      | inl h => exact Or.inl h
      | inr h => exact Or.inr (ih h)

/-- Pigeonhole length bound: a duplicate-free list contained in `ys` has length at most
`ys.length`. -/
theorem nodup_length_le_of_subset {α : Type} [DecidableEq α] {xs ys : List α}
    (hxs : xs.Nodup) (hsub : ∀ x ∈ xs, x ∈ ys) :
    xs.length ≤ ys.length := by
  induction xs generalizing ys with
  | nil => simp
  | cons a rest ih =>
    have ⟨ha, hrest⟩ := List.nodup_cons.mp hxs
    have haMem : a ∈ ys := hsub a (List.mem_cons_self ..)
    have hrestSub : ∀ x ∈ rest, x ∈ ys.erase a := by
      intro x hx
      have hne : x ≠ a := fun h => ha (h ▸ hx)
      exact mem_erase_of_mem_of_ne hne (hsub x (List.mem_cons_of_mem a hx))
    have hrec := ih hrest hrestSub
    have hlen := length_erase_succ haMem
    simp only [List.length_cons]
    omega

/-- Concatenating two disjoint duplicate-free lists stays duplicate-free. -/
theorem nodup_append_of_disjoint {α : Type} {xs ys : List α}
    (hxs : xs.Nodup) (hys : ys.Nodup) (hdisj : ∀ x ∈ xs, x ∉ ys) :
    (xs ++ ys).Nodup := by
  induction xs with
  | nil => simpa using hys
  | cons a rest ih =>
    have ⟨ha, hrest⟩ := List.nodup_cons.mp hxs
    have hrestDisj : ∀ x ∈ rest, x ∉ ys :=
      fun x hx => hdisj x (List.mem_cons_of_mem a hx)
    have haNotYs : a ∉ ys := hdisj a (List.mem_cons_self ..)
    simp only [List.cons_append]
    exact List.nodup_cons.mpr ⟨by
      intro hmem
      cases List.mem_append.mp hmem with
      | inl h => exact ha h
      | inr h => exact haNotYs h,
      ih hrest hrestDisj⟩

/-- Unbounded majority quorum intersection: any two duplicate-free subsets of `voters`
whose sizes sum above `voters.length` share at least one voter. -/
theorem majority_quorum_intersection (voters q1 q2 : List Nat)
    (_hvn : voters.Nodup) (hq1n : q1.Nodup) (hq2n : q2.Nodup)
    (hsub1 : ∀ x ∈ q1, x ∈ voters) (hsub2 : ∀ x ∈ q2, x ∈ voters)
    (hmaj : voters.length < q1.length + q2.length) :
    ∃ v, v ∈ q1 ∧ v ∈ q2 := by
  apply Classical.byContradiction
  intro hno
  have hdisj : ∀ x ∈ q1, x ∉ q2 := fun x hx1 hx2 => hno ⟨x, hx1, hx2⟩
  have happNodup : (q1 ++ q2).Nodup := nodup_append_of_disjoint hq1n hq2n hdisj
  have happSub : ∀ x ∈ q1 ++ q2, x ∈ voters := by
    intro x hx
    cases List.mem_append.mp hx with
    | inl h => exact hsub1 x h
    | inr h => exact hsub2 x h
  have hle := nodup_length_le_of_subset happNodup happSub
  rw [List.length_append] at hle
  omega

/-- Single leader per epoch (relational form): if every voter casts at most one vote in
epoch `e`, at most one candidate can gather a strict majority quorum in epoch `e`. -/
theorem single_leader_per_epoch (voters q1 q2 : List Nat)
    (votedFor : Nat → Nat → Nat → Prop)
    (e c1 c2 : Nat)
    (hvn : voters.Nodup) (hq1n : q1.Nodup) (hq2n : q2.Nodup)
    (hsub1 : ∀ v ∈ q1, v ∈ voters) (hsub2 : ∀ v ∈ q2, v ∈ voters)
    (hvotes1 : ∀ v ∈ q1, votedFor e v c1)
    (hvotes2 : ∀ v ∈ q2, votedFor e v c2)
    (hsingle : ∀ v a b, votedFor e v a → votedFor e v b → a = b)
    (hm1 : quorum voters.length ≤ q1.length)
    (hm2 : quorum voters.length ≤ q2.length) :
    c1 = c2 := by
  have hsum := quorum_majority_sum voters.length
  have hmaj : voters.length < q1.length + q2.length := by omega
  obtain ⟨v, hv1, hv2⟩ := majority_quorum_intersection voters q1 q2 hvn hq1n hq2n hsub1 hsub2 hmaj
  exact hsingle v c1 c2 (hvotes1 v hv1) (hvotes2 v hv2)

/-- Single leader per epoch (functional vote-map form matching `voted_for: Option<String>`). -/
theorem single_leader_per_epoch_fn (voters q1 q2 : List Nat)
    (voteOf : Nat → Nat → Option Nat)
    (e c1 c2 : Nat)
    (hvn : voters.Nodup) (hq1n : q1.Nodup) (hq2n : q2.Nodup)
    (hsub1 : ∀ v ∈ q1, v ∈ voters) (hsub2 : ∀ v ∈ q2, v ∈ voters)
    (hvotes1 : ∀ v ∈ q1, voteOf e v = some c1)
    (hvotes2 : ∀ v ∈ q2, voteOf e v = some c2)
    (hm1 : quorum voters.length ≤ q1.length)
    (hm2 : quorum voters.length ≤ q2.length) :
    c1 = c2 := by
  apply single_leader_per_epoch voters q1 q2 (fun ep v c => voteOf ep v = some c) e c1 c2
    hvn hq1n hq2n hsub1 hsub2 hvotes1 hvotes2
  · intro _ _ _ ha hb
    rw [ha] at hb
    exact Option.some.inj hb
  · exact hm1
  · exact hm2

/-- Negative witness: without strict majority (`n / 2` instead of `n / 2 + 1`),
4 voters split cleanly into two disjoint sets `[0, 1]` and `[2, 3]`. -/
theorem refuted_split_without_majority :
    let voters := [0, 1, 2, 3]
    let q1 := [0, 1]
    let q2 := [2, 3]
    voters.Nodup ∧ q1.Nodup ∧ q2.Nodup ∧
      (∀ x ∈ q1, x ∈ voters) ∧ (∀ x ∈ q2, x ∈ voters) ∧
      q1.length = voters.length / 2 ∧ q2.length = voters.length / 2 ∧
      ¬ ∃ v, v ∈ q1 ∧ v ∈ q2 := by
  decide

/-- Negative witness: if even one voter double-votes in epoch `1` (`vote 1 1 10` and `vote 1 1 20`),
two distinct candidates can both gather majority quorums among 3 voters. -/
theorem refuted_dual_leader_with_double_vote :
    let voters := [0, 1, 2]
    let q1 := [0, 1]
    let q2 := [1, 2]
    let doubleVote : Nat → Nat → Nat → Prop := fun e v c =>
      e = 1 ∧ ((v = 0 ∧ c = 10) ∨ (v = 1 ∧ (c = 10 ∨ c = 20)) ∨ (v = 2 ∧ c = 20))
    quorum voters.length ≤ q1.length ∧ quorum voters.length ≤ q2.length ∧
      (∀ v ∈ q1, doubleVote 1 v 10) ∧ (∀ v ∈ q2, doubleVote 1 v 20) ∧ (10 : Nat) ≠ 20 := by
  refine ⟨by decide, by decide, ?_, ?_, by decide⟩
  · intro v hv
    simp only [List.mem_cons, List.not_mem_nil, or_false] at hv
    rcases hv with rfl | rfl <;> simp
  · intro v hv
    simp only [List.mem_cons, List.not_mem_nil, or_false] at hv
    rcases hv with rfl | rfl <;> simp

#guard quorum 1 == 1
#guard quorum 2 == 2
#guard quorum 3 == 2
#guard quorum 4 == 3
#guard quorum 5 == 3

/-! ## 2. 2-Node + Witness Arbiter (`crates/ctld/src/ha/runtime.rs`) -/

/-- Election vote request sent to the witness arbiter. -/
structure VoteRequest where
  epoch : Nat
  candidate : Nat
  lastSeq : Nat
deriving Repr, DecidableEq

/-- Vote reply returned by the witness arbiter. -/
structure VoteReply where
  epoch : Nat
  granted : Bool
deriving Repr, DecidableEq

/-- Durable witness arbiter state matching `WitnessArbiter` in `crates/ctld/src/ha/runtime.rs`.
Note that `WitnessArbiter::vote` ignores `lastSeq` and enforces epoch monotonicity plus at most
one granted candidate per epoch. -/
structure WitnessArbiter where
  highestEpoch : Nat := 0
  votes : List (Nat × Nat) := []
deriving Repr, DecidableEq

/-- Lookup the recorded winner for `epoch` in an association list. -/
def lookupVote : List (Nat × Nat) → Nat → Option Nat
  | [], _ => none
  | (e, c) :: rest, target =>
    if e = target then some c else lookupVote rest target

/-- Process one vote request identically to `WitnessArbiter::vote`. -/
def WitnessArbiter.vote (w : WitnessArbiter) (req : VoteRequest) :
    WitnessArbiter × VoteReply :=
  if req.epoch < w.highestEpoch then
    (w, { epoch := w.highestEpoch, granted := false })
  else
    match lookupVote w.votes req.epoch with
    | some winner =>
      (w, { epoch := req.epoch, granted := decide (winner = req.candidate) })
    | none =>
      ({ highestEpoch := req.epoch, votes := (req.epoch, req.candidate) :: w.votes },
       { epoch := req.epoch, granted := true })

/-- Apply a sequence of vote requests in order. -/
def WitnessArbiter.run : WitnessArbiter → List VoteRequest → WitnessArbiter
  | w, [] => w
  | w, r :: rs => (w.vote r).1.run rs

/-- Structural well-formedness: every recorded vote lies at or below `highestEpoch` and
epoch keys are unique. -/
def WitnessArbiter.wf (w : WitnessArbiter) : Prop :=
  (∀ p ∈ w.votes, p.1 ≤ w.highestEpoch) ∧ (w.votes.map Prod.fst).Nodup

theorem witness_default_wf : WitnessArbiter.wf {} := by
  simp [WitnessArbiter.wf]

/-- Helper: `lookupVote` returning `none` means the key is absent from `votes.map Prod.fst`. -/
private theorem not_mem_fst_of_lookupVote_none {votes : List (Nat × Nat)} {e : Nat}
    (h : lookupVote votes e = none) : e ∉ votes.map Prod.fst := by
  induction votes with
  | nil => simp
  | cons p rest ih =>
    simp only [lookupVote] at h
    split at h
    · cases h
    · rename_i hne
      simp only [List.map_cons, List.mem_cons]
      intro hmem
      cases hmem with
      | inl heq => exact hne heq.symm
      | inr hr => exact ih h hr

/-- Any stale vote request (`req.epoch < w.highestEpoch`) is refused without mutating state. -/
theorem witness_rejects_stale_epoch (w : WitnessArbiter) (req : VoteRequest)
    (hstale : req.epoch < w.highestEpoch) :
    (w.vote req).2.granted = false ∧
      (w.vote req).1 = w ∧
      (w.vote req).2.epoch = w.highestEpoch := by
  simp [WitnessArbiter.vote, hstale]

/-- `WitnessArbiter.highestEpoch` is monotonically non-decreasing across every `vote` call. -/
theorem witness_highestEpoch_monotone (w : WitnessArbiter) (req : VoteRequest) :
    w.highestEpoch ≤ (w.vote req).1.highestEpoch := by
  unfold WitnessArbiter.vote
  split
  · exact Nat.le_refl _
  · split
    · exact Nat.le_refl _
    · dsimp only
      omega

/-- Multi-step monotonicity of `WitnessArbiter.highestEpoch`. -/
theorem witness_run_highestEpoch_monotone (w : WitnessArbiter) (reqs : List VoteRequest) :
    w.highestEpoch ≤ (w.run reqs).highestEpoch := by
  induction reqs generalizing w with
  | nil => exact Nat.le_refl _
  | cons r rest ih =>
    exact Nat.le_trans (witness_highestEpoch_monotone w r) (ih (w.vote r).1)

/-- `WitnessArbiter.vote` preserves well-formedness. -/
theorem witness_vote_preserves_wf (w : WitnessArbiter) (req : VoteRequest)
    (hwf : w.wf) : (w.vote req).1.wf := by
  obtain ⟨hbound, hnodup⟩ := hwf
  unfold WitnessArbiter.vote
  split
  · exact ⟨hbound, hnodup⟩
  · rename_i hge
    cases hlook : lookupVote w.votes req.epoch with
    | some _ => exact ⟨hbound, hnodup⟩
    | none =>
      constructor
      · intro p hp
        cases List.mem_cons.mp hp with
        | inl heq =>
          subst heq
          exact Nat.le_refl _
        | inr hmem =>
          have hle := hbound p hmem
          dsimp only
          omega
      · simp only [List.map_cons]
        exact List.nodup_cons.mpr ⟨not_mem_fst_of_lookupVote_none hlook, hnodup⟩

/-- Any recorded vote is never overwritten or erased by subsequent `vote` calls. -/
theorem witness_votes_preserved (w : WitnessArbiter) (req : VoteRequest)
    (e c : Nat) (hrec : lookupVote w.votes e = some c) :
    lookupVote (w.vote req).1.votes e = some c := by
  unfold WitnessArbiter.vote
  split
  · exact hrec
  · cases hlook : lookupVote w.votes req.epoch with
    | some _ => exact hrec
    | none =>
      have hne : req.epoch ≠ e := by
        intro heq
        subst heq
        rw [hlook] at hrec
        cases hrec
      simp [lookupVote, hne, hrec]

/-- Any recorded vote persists across arbitrary sequences of later requests. -/
theorem witness_run_preserves_vote (w : WitnessArbiter) (reqs : List VoteRequest)
    (e c : Nat) (hrec : lookupVote w.votes e = some c) :
    lookupVote (w.run reqs).votes e = some c := by
  induction reqs generalizing w with
  | nil => exact hrec
  | cons r rest ih =>
    exact ih (w.vote r).1 (witness_votes_preserved w r e c hrec)

/-- Whenever `WitnessArbiter.vote` grants a vote, the winner is recorded in `votes`. -/
theorem witness_grant_records_vote (w : WitnessArbiter) (req : VoteRequest)
    (hgrant : (w.vote req).2.granted = true) :
    lookupVote (w.vote req).1.votes req.epoch = some req.candidate := by
  unfold WitnessArbiter.vote at hgrant ⊢
  split at hgrant
  · cases hgrant
  · rename_i hge
    simp only [hge, ↓reduceIte]
    cases hlook : lookupVote w.votes req.epoch with
    | some winner =>
      simp only [hlook] at hgrant
      have heq : winner = req.candidate := of_decide_eq_true hgrant
      subst heq
      exact hlook
    | none =>
      simp [lookupVote]

/-- Single winner per epoch: once the witness grants epoch `e` to `r1.candidate`, no later
request in epoch `e` (even after arbitrary intervening requests `mid`) can be granted to a
different candidate. -/
theorem witness_single_winner_per_epoch (w : WitnessArbiter)
    (r1 r2 : VoteRequest) (mid : List VoteRequest)
    (heq : r2.epoch = r1.epoch)
    (hg1 : (w.vote r1).2.granted = true)
    (hg2 : (((w.vote r1).1.run mid).vote r2).2.granted = true) :
    r2.candidate = r1.candidate := by
  have h1 := witness_grant_records_vote w r1 hg1
  have hmid := witness_run_preserves_vote (w.vote r1).1 mid r1.epoch r1.candidate h1
  generalize hw2 : (w.vote r1).1.run mid = w2 at hmid hg2
  rw [← heq] at hmid
  unfold WitnessArbiter.vote at hg2
  by_cases hlt : r2.epoch < w2.highestEpoch
  · simp [hlt] at hg2
  · simp only [hlt, ↓reduceIte, hmid] at hg2
    exact (of_decide_eq_true hg2).symm

/-- End-to-end 2-node + witness safety theorem: in a 3-voter cluster (`ctl-a = 0`, `ctl-b = 1`,
`witness = 2`), if `witness` grants at most one candidate per epoch and each controller only
self-votes, `ctl-a` and `ctl-b` cannot both form a strict majority quorum (size 2) in epoch `e`. -/
theorem witness_two_node_no_split_brain (w : WitnessArbiter)
    (rA rB : VoteRequest) (mid : List VoteRequest)
    (heq : rB.epoch = rA.epoch)
    (hgA : (w.vote rA).2.granted = true)
    (hgB : (((w.vote rA).1.run mid).vote rB).2.granted = true)
    (hdist : rA.candidate ≠ rB.candidate) :
    False :=
  hdist (witness_single_winner_per_epoch w rA rB mid heq hgA hgB).symm

/-- Negative witness: a stateless witness that drops recorded votes grants both `ctl-a` (10)
and `ctl-b` (20) in the same epoch `1`, allowing split-brain. -/
theorem refuted_witness_without_epoch_record :
    let forgetfulVote : Nat → VoteRequest → VoteReply :=
      fun hi req => { epoch := max hi req.epoch, granted := decide (req.epoch ≥ hi) }
    (forgetfulVote 0 { epoch := 1, candidate := 10, lastSeq := 5 }).granted = true ∧
      (forgetfulVote 1 { epoch := 1, candidate := 20, lastSeq := 5 }).granted = true ∧
      (10 : Nat) ≠ 20 := by
  decide

private def witnessCheck1 : WitnessArbiter × VoteReply :=
  WitnessArbiter.vote {} { epoch := 1, candidate := 10, lastSeq := 10 }
private def witnessCheck2 : WitnessArbiter × VoteReply :=
  witnessCheck1.1.vote { epoch := 1, candidate := 20, lastSeq := 10 }
private def witnessCheck3 : WitnessArbiter × VoteReply :=
  witnessCheck2.1.vote { epoch := 2, candidate := 20, lastSeq := 10 }
private def witnessCheck4 : WitnessArbiter × VoteReply :=
  witnessCheck3.1.vote { epoch := 1, candidate := 10, lastSeq := 99 }

#guard witnessCheck1.2 == { epoch := 1, granted := true }
#guard witnessCheck2.2 == { epoch := 1, granted := false }
#guard witnessCheck3.2 == { epoch := 2, granted := true }
#guard witnessCheck4.2 == { epoch := 2, granted := false }

/-! ## 3. Monotonic `EpochCursor` & Durable Node `LeaderFence` -/

/-- Replicated WAL frame envelope (`crates/store/src/ha.rs`). -/
structure HaWalEnvelope where
  epoch : Nat
  termIndex : Nat
  seq : Nat
deriving Repr, DecidableEq

/-- Monotonic `(epoch, termIndex)` cursor (`crates/store/src/ha.rs`). -/
structure EpochCursor where
  epoch : Nat := 0
  termIndex : Nat := 0
deriving Repr, DecidableEq

/-- Rejection reason matching `HaWalError` epoch/cursor variants. -/
inductive EpochError where
  | staleEpoch (got observed : Nat)
  | nonMonotonic (got prev : Nat × Nat)
deriving Repr, DecidableEq

/-- Strict lexicographic order on `(epoch, termIndex)`. -/
def lexLt (a b : Nat × Nat) : Prop :=
  a.1 < b.1 ∨ (a.1 = b.1 ∧ a.2 < b.2)

/-- Non-strict lexicographic order on `(epoch, termIndex)`. -/
def lexLe (a b : Nat × Nat) : Prop :=
  a.1 < b.1 ∨ (a.1 = b.1 ∧ a.2 ≤ b.2)

theorem lexLt_irrefl (a : Nat × Nat) : ¬ lexLt a a := by
  intro h
  rcases h with h1 | ⟨_, h2⟩ <;> omega

theorem lexLt_trans {a b c : Nat × Nat} (h1 : lexLt a b) (h2 : lexLt b c) : lexLt a c := by
  unfold lexLt at *
  omega

theorem lexLe_refl (a : Nat × Nat) : lexLe a a :=
  Or.inr ⟨rfl, Nat.le_refl _⟩

theorem lexLe_trans {a b c : Nat × Nat} (h1 : lexLe a b) (h2 : lexLe b c) : lexLe a c := by
  unfold lexLe at *
  omega

theorem lexLt_of_lexLt_of_lexLe {a b c : Nat × Nat} (h1 : lexLt a b) (h2 : lexLe b c) :
    lexLt a c := by
  unfold lexLt lexLe at *
  omega

theorem lexLe_of_lexLt {a b : Nat × Nat} (h : lexLt a b) : lexLe a b := by
  unfold lexLt lexLe at *
  omega

/-- Validate and advance an `EpochCursor`, matching `EpochCursor::accept`. -/
def EpochCursor.accept (cur : EpochCursor) (env : HaWalEnvelope) :
    Except EpochError EpochCursor :=
  if env.epoch < cur.epoch then
    .error (.staleEpoch env.epoch cur.epoch)
  else if env.epoch = cur.epoch ∧ env.termIndex ≤ cur.termIndex then
    .error (.nonMonotonic (env.epoch, env.termIndex) (cur.epoch, cur.termIndex))
  else
    .ok { epoch := env.epoch, termIndex := env.termIndex }

/-- Apply a sequence of envelopes, failing on the first rejected frame. -/
def EpochCursor.acceptAll : EpochCursor → List HaWalEnvelope → Except EpochError EpochCursor
  | cur, [] => .ok cur
  | cur, e :: es =>
    match cur.accept e with
    | .error err => .error err
    | .ok next => next.acceptAll es

theorem epochCursor_rejects_stale (cur : EpochCursor) (env : HaWalEnvelope)
    (hstale : env.epoch < cur.epoch) :
    cur.accept env = .error (.staleEpoch env.epoch cur.epoch) := by
  simp [EpochCursor.accept, hstale]

theorem epochCursor_rejects_nonMonotonic (cur : EpochCursor) (env : HaWalEnvelope)
    (hge : ¬ env.epoch < cur.epoch)
    (hnm : lexLe (env.epoch, env.termIndex) (cur.epoch, cur.termIndex)) :
    cur.accept env = .error (.nonMonotonic (env.epoch, env.termIndex) (cur.epoch, cur.termIndex)) := by
  unfold EpochCursor.accept
  simp only [hge, ↓reduceIte]
  have hcond : env.epoch = cur.epoch ∧ env.termIndex ≤ cur.termIndex := by
    unfold lexLe at hnm
    omega
  simp [hcond]

/-- Every accepted frame strictly advances `(epoch, termIndex)` lexicographically. -/
theorem epochCursor_strict_lex (cur next : EpochCursor) (env : HaWalEnvelope)
    (hok : cur.accept env = .ok next) :
    lexLt (cur.epoch, cur.termIndex) (next.epoch, next.termIndex) ∧
      next.epoch = env.epoch ∧ next.termIndex = env.termIndex := by
  unfold EpochCursor.accept at hok
  split at hok
  · cases hok
  · rename_i hge
    split at hok
    · cases hok
    · rename_i hnotLe
      cases hok
      refine ⟨?_, rfl, rfl⟩
      dsimp only
      unfold lexLt
      omega

/-- Exact characterization of `EpochCursor.accept` success. -/
theorem epochCursor_accept_iff (cur next : EpochCursor) (env : HaWalEnvelope) :
    cur.accept env = .ok next ↔
      lexLt (cur.epoch, cur.termIndex) (env.epoch, env.termIndex) ∧
        next = { epoch := env.epoch, termIndex := env.termIndex } := by
  constructor
  · intro hok
    obtain ⟨hlt, he, ht⟩ := epochCursor_strict_lex cur next env hok
    refine ⟨by rwa [he, ht] at hlt, ?_⟩
    cases next
    simp only at he ht
    subst he; subst ht
    rfl
  · rintro ⟨hlt, rfl⟩
    unfold EpochCursor.accept
    have hnotStale : ¬ env.epoch < cur.epoch := by unfold lexLt at hlt; omega
    have hnotLe : ¬ (env.epoch = cur.epoch ∧ env.termIndex ≤ cur.termIndex) := by
      unfold lexLt at hlt; omega
    simp [hnotStale, hnotLe]

/-- Transitivity across arbitrary accepted frame sequences. -/
theorem epochCursor_acceptAll_lexLe (cur next : EpochCursor) (envs : List HaWalEnvelope)
    (hok : cur.acceptAll envs = .ok next) :
    lexLe (cur.epoch, cur.termIndex) (next.epoch, next.termIndex) := by
  induction envs generalizing cur with
  | nil =>
    cases hok
    exact lexLe_refl _
  | cons e es ih =>
    unfold EpochCursor.acceptAll at hok
    cases hstep : cur.accept e with
    | error err => simp [hstep] at hok
    | ok mid =>
      simp [hstep] at hok
      have h1 := (epochCursor_strict_lex cur mid e hstep).1
      have h2 := ih mid hok
      exact lexLe_of_lexLt (lexLt_of_lexLt_of_lexLe h1 h2)

/-- Any non-empty accepted frame sequence strictly advances `(epoch, termIndex)`. -/
theorem epochCursor_acceptAll_strict_lex (cur next : EpochCursor) (envs : List HaWalEnvelope)
    (hne : envs ≠ []) (hok : cur.acceptAll envs = .ok next) :
    lexLt (cur.epoch, cur.termIndex) (next.epoch, next.termIndex) := by
  cases envs with
  | nil => exact absurd rfl hne
  | cons e es =>
    unfold EpochCursor.acceptAll at hok
    cases hstep : cur.accept e with
    | error err => simp [hstep] at hok
    | ok mid =>
      simp [hstep] at hok
      exact lexLt_of_lexLt_of_lexLe
        (epochCursor_strict_lex cur mid e hstep).1
        (epochCursor_acceptAll_lexLe mid next es hok)

theorem epochCursor_acceptAll_epoch_monotone (cur next : EpochCursor) (envs : List HaWalEnvelope)
    (hok : cur.acceptAll envs = .ok next) :
    cur.epoch ≤ next.epoch := by
  have hle := epochCursor_acceptAll_lexLe cur next envs hok
  unfold lexLe at hle
  omega

/-- Negative witness matching `cursor_rejects_stale_and_reordered_frames` in `store/src/ha.rs`. -/
theorem refuted_cursor_duplicate_and_stale :
    let c0 : EpochCursor := {}
    let e1 : HaWalEnvelope := { epoch := 2, termIndex := 1, seq := 1 }
    let stale : HaWalEnvelope := { epoch := 1, termIndex := 99, seq := 2 }
    (c0.accept e1 = .ok { epoch := 2, termIndex := 1 }) ∧
      (({ epoch := 2, termIndex := 1 } : EpochCursor).accept e1 =
        .error (.nonMonotonic (2, 1) (2, 1))) ∧
      (({ epoch := 2, termIndex := 1 } : EpochCursor).accept stale =
        .error (.staleEpoch 1 2)) := by
  exact ⟨rfl, rfl, rfl⟩

/-- Persisted `ha_epoch` file state in `spool_dir`. -/
structure FenceDisk where
  persisted : Option Nat := none
deriving Repr, DecidableEq

/-- Durable monotonic leader epoch guard matching `LeaderFence` in
`crates/node/src/daemon/epoch.rs`. -/
structure LeaderFence where
  observedEpoch : Nat := 0
deriving Repr, DecidableEq

/-- Error returned by `LeaderFence.accept`. -/
inductive FenceError where
  | permissionDenied (got observed : Nat)
  | ioFailure
deriving Repr, DecidableEq

/-- Load `LeaderFence` from `disk`, defaulting to `0` if `ha_epoch` is absent. -/
def LeaderFence.load (disk : FenceDisk) : LeaderFence :=
  { observedEpoch := disk.persisted.getD 0 }

/-- In-memory watermark matches the durable `ha_epoch` file. -/
def LeaderFence.synced (fence : LeaderFence) (disk : FenceDisk) : Prop :=
  disk.persisted.getD 0 = fence.observedEpoch

/-- Validate `incomingEpoch` against `fence`, persisting strictly higher epochs before
updating memory (`writeOk = false` models a spool write I/O error). -/
def LeaderFence.accept (fence : LeaderFence) (disk : FenceDisk) (incomingEpoch : Nat)
    (writeOk : Bool := true) :
    Except FenceError (LeaderFence × FenceDisk) :=
  if incomingEpoch < fence.observedEpoch then
    .error (.permissionDenied incomingEpoch fence.observedEpoch)
  else if incomingEpoch > fence.observedEpoch then
    if writeOk then
      .ok ({ observedEpoch := incomingEpoch }, { persisted := some incomingEpoch })
    else
      .error .ioFailure
  else
    .ok (fence, disk)

theorem leaderFence_load_synced (disk : FenceDisk) :
    LeaderFence.synced (LeaderFence.load disk) disk :=
  rfl

/-- Any strictly older controller epoch is refused with `permissionDenied`. -/
theorem leaderFence_rejects_stale (fence : LeaderFence) (disk : FenceDisk)
    (incomingEpoch : Nat) (writeOk : Bool)
    (hstale : incomingEpoch < fence.observedEpoch) :
    fence.accept disk incomingEpoch writeOk =
      .error (.permissionDenied incomingEpoch fence.observedEpoch) := by
  simp [LeaderFence.accept, hstale]

/-- An accepted epoch never decreases `observedEpoch` and equals `max observedEpoch incoming`. -/
theorem leaderFence_monotone (fence fence' : LeaderFence) (disk disk' : FenceDisk)
    (incomingEpoch : Nat) (writeOk : Bool)
    (hok : fence.accept disk incomingEpoch writeOk = .ok (fence', disk')) :
    fence.observedEpoch ≤ fence'.observedEpoch ∧
      fence'.observedEpoch = max fence.observedEpoch incomingEpoch := by
  unfold LeaderFence.accept at hok
  split at hok
  · cases hok
  · split at hok
    · split at hok
      · cases hok
        dsimp only
        omega
      · cases hok
    · cases hok
      omega

/-- A failed disk write never silently advances the fence. -/
theorem leaderFence_io_failure_no_advance (fence : LeaderFence) (disk : FenceDisk)
    (incomingEpoch : Nat) (hgt : incomingEpoch > fence.observedEpoch) :
    fence.accept disk incomingEpoch false = .error .ioFailure := by
  have hnotlt : ¬ incomingEpoch < fence.observedEpoch := by omega
  simp [LeaderFence.accept, hnotlt, hgt]

/-- Every successful `accept` preserves memory/disk synchronization. -/
theorem leaderFence_accept_preserves_synced (fence fence' : LeaderFence) (disk disk' : FenceDisk)
    (incomingEpoch : Nat) (writeOk : Bool)
    (hsync : LeaderFence.synced fence disk)
    (hok : fence.accept disk incomingEpoch writeOk = .ok (fence', disk')) :
    LeaderFence.synced fence' disk' := by
  unfold LeaderFence.accept at hok
  split at hok
  · cases hok
  · split at hok
    · split at hok
      · cases hok
        rfl
      · cases hok
    · cases hok
      exact hsync

/-- Durability across restart: reloading `disk'` after an accepted epoch restores the exact
same watermark and continues to reject every strictly older epoch. -/
theorem leaderFence_survives_reload (fence fence' : LeaderFence) (disk disk' : FenceDisk)
    (incomingEpoch : Nat) (writeOk : Bool)
    (hsync : LeaderFence.synced fence disk)
    (hok : fence.accept disk incomingEpoch writeOk = .ok (fence', disk')) :
    LeaderFence.load disk' = fence' ∧
      ∀ stale, stale < fence'.observedEpoch →
        (LeaderFence.load disk').accept disk' stale true =
          .error (.permissionDenied stale fence'.observedEpoch) := by
  have hsync' := leaderFence_accept_preserves_synced fence fence' disk disk'
    incomingEpoch writeOk hsync hok
  have hload : LeaderFence.load disk' = fence' := by
    cases fence'
    simp [LeaderFence.load, LeaderFence.synced] at hsync' ⊢
    exact hsync'
  refine ⟨hload, ?_⟩
  intro stale hstale
  rw [hload]
  exact leaderFence_rejects_stale fence' disk' stale true hstale

/-- Negative witness: a volatile fence that drops `ha_epoch` on restart forgets epoch `3`
and mistakenly accepts stale epoch `1`. -/
theorem refuted_volatile_fence_loses_epoch :
    let volatileReload : LeaderFence := {}
    let staleAccepted := volatileReload.accept {} 1 true
    let durableReload := LeaderFence.load { persisted := some 3 }
    let staleRefused := durableReload.accept { persisted := some 3 } 1 true
    (staleAccepted = .ok ({ observedEpoch := 1 }, { persisted := some 1 })) ∧
      (staleRefused = .error (.permissionDenied 1 3)) := by
  exact ⟨rfl, rfl⟩

#guard (LeaderFence.load {}).observedEpoch == 0
#guard ((LeaderFence.load {}).accept {} 0 true).isOk
#guard match (LeaderFence.load {}).accept {} 3 true with
  | .ok ({ observedEpoch := 3 }, { persisted := some 3 }) => true
  | _ => false
#guard match (LeaderFence.load { persisted := some 3 }).accept { persisted := some 3 } 2 true with
  | .error (.permissionDenied 2 3) => true
  | _ => false

/-! ## 4. Standby WAL Truncation Floor (`crates/store/src/ha.rs`) -/

/-- Minimum element of a list of standby ack sequences (`0` when empty). -/
def minList : List Nat → Nat
  | [] => 0
  | [x] => x
  | x :: y :: rest => min x (minList (y :: rest))

/-- Safe WAL truncation floor matching `QuorumTracker::truncation_floor`:
`min snapshotSeq (minList acks)` when `acks` is non-empty, `0` when empty. -/
def truncationFloor (snapshotSeq : Nat) (acks : List Nat) : Nat :=
  match acks with
  | [] => 0
  | _ => min snapshotSeq (minList acks)

theorem truncationFloor_eq_min (snapshotSeq : Nat) (acks : List Nat) :
    truncationFloor snapshotSeq acks = min snapshotSeq (minList acks) := by
  cases acks <;> simp [truncationFloor, minList]

theorem truncationFloor_empty (snapshotSeq : Nat) :
    truncationFloor snapshotSeq [] = 0 :=
  rfl

theorem minList_le_of_mem {acks : List Nat} {a : Nat} (ha : a ∈ acks) :
    minList acks ≤ a := by
  induction acks with
  | nil => cases ha
  | cons x rest ih =>
    cases rest with
    | nil =>
      simp only [List.mem_cons, List.not_mem_nil, or_false] at ha
      subst ha
      exact Nat.le_refl _
    | cons y tail =>
      simp only [minList]
      cases List.mem_cons.mp ha with
      | inl h =>
        subst h
        omega
      | inr h =>
        have hrec := ih h
        omega

theorem minList_mem_of_ne_nil {acks : List Nat} (hne : acks ≠ []) :
    minList acks ∈ acks := by
  induction acks with
  | nil => exact absurd rfl hne
  | cons x rest ih =>
    cases rest with
    | nil => simp [minList]
    | cons y tail =>
      simp only [minList]
      by_cases hle : x ≤ minList (y :: tail)
      · have hmin : min x (minList (y :: tail)) = x := by omega
        rw [hmin]
        exact List.mem_cons_self ..
      · have hmin : min x (minList (y :: tail)) = minList (y :: tail) := by omega
        rw [hmin]
        exact List.mem_cons_of_mem x (ih (by simp))

/-- The truncation floor never exceeds the leader's latest durable snapshot. -/
theorem truncationFloor_le_snapshot (snapshotSeq : Nat) (acks : List Nat) :
    truncationFloor snapshotSeq acks ≤ snapshotSeq := by
  rw [truncationFloor_eq_min]
  omega

/-- The truncation floor never truncates entries still needed by any acknowledged standby. -/
theorem truncationFloor_preserves_every_standby (snapshotSeq : Nat) (acks : List Nat)
    (a : Nat) (ha : a ∈ acks) :
    truncationFloor snapshotSeq acks ≤ a := by
  rw [truncationFloor_eq_min]
  have hle := minList_le_of_mem ha
  omega

/-- Tightness: among all floors bounded by `snapshotSeq` and every standby ack,
`truncationFloor` is the greatest safe floor. -/
theorem truncationFloor_is_greatest (snapshotSeq : Nat) (acks : List Nat)
    (hne : acks ≠ []) (f : Nat)
    (hsnap : f ≤ snapshotSeq) (hacks : ∀ a ∈ acks, f ≤ a) :
    f ≤ truncationFloor snapshotSeq acks := by
  rw [truncationFloor_eq_min]
  have hmin := hacks (minList acks) (minList_mem_of_ne_nil hne)
  omega

theorem truncationFloor_monotone_snapshot {s1 s2 : Nat} (acks : List Nat) (hle : s1 ≤ s2) :
    truncationFloor s1 acks ≤ truncationFloor s2 acks := by
  rw [truncationFloor_eq_min, truncationFloor_eq_min]
  omega

/-- Negative witness matching `quorum_commit_and_truncation_floor` in `crates/store/src/ha.rs`:
truncating at `snapshotSeq = 7` alone would prune entries still needed by lagging standby `n3`
(acked at `5`). -/
theorem refuted_snapshot_only_truncation :
    let snapshotSeq := 7
    let acks := [10, 8, 5]
    truncationFloor snapshotSeq acks = 5 ∧ ∃ a ∈ acks, a < snapshotSeq := by
  refine ⟨by decide, 5, by decide, by decide⟩

#guard truncationFloor 7 [] == 0
#guard truncationFloor 7 [10, 8, 5] == 5
#guard truncationFloor 7 [10, 8, 9] == 7

/-! ## 5. Bounded Client `RedirectTracker` (`crates/net/src/retry.rs`) -/

/-- Leader redirect returned by a standby (`leaderAddr = none` models an empty target string). -/
structure Redirect where
  epoch : Nat
  leaderAddr : Option Nat
deriving Repr, DecidableEq

/-- Rejection reasons matching `RedirectError` in `crates/net/src/retry.rs`. -/
inductive RedirectError where
  | emptyTarget
  | tooManyHops (maxHops : Nat)
  | loopDetected (addr : Nat)
  | staleEpoch (got observed : Nat)
deriving Repr, DecidableEq

/-- Client redirect tracker matching `RedirectTracker` in `crates/net/src/retry.rs`. -/
structure RedirectTracker where
  maxHops : Nat
  observedEpoch : Nat := 0
  visited : List Nat
  hops : Nat := 0
deriving Repr, DecidableEq

/-- Construct a tracker starting at `initialAddr` with hop budget `max maxHops 1`. -/
def RedirectTracker.init (initialAddr : Nat) (maxHops : Nat) : RedirectTracker :=
  { maxHops := max maxHops 1
    observedEpoch := 0
    visited := [initialAddr]
    hops := 0 }

/-- Bounded exponential backoff delay in milliseconds:
`min 1000 (25 * 2 ^ min hops 6)`, matching `retry.rs`. -/
def backoffMs (hops : Nat) : Nat :=
  min 1000 (25 * 2 ^ min hops 6)

theorem backoffMs_le_max (hops : Nat) : backoffMs hops ≤ 1000 := by
  simp only [backoffMs]
  omega

/-- Validate and follow one redirect target, matching `RedirectTracker::follow`. -/
def RedirectTracker.follow (t : RedirectTracker) (r : Redirect) :
    Except RedirectError (RedirectTracker × Nat) :=
  match r.leaderAddr with
  | none => .error .emptyTarget
  | some addr =>
    if r.epoch < t.observedEpoch then
      .error (.staleEpoch r.epoch t.observedEpoch)
    else if addr ∈ t.visited then
      .error (.loopDetected addr)
    else if t.hops ≥ t.maxHops then
      .error (.tooManyHops t.maxHops)
    else
      .ok ({ t with
               observedEpoch := r.epoch
               visited := addr :: t.visited
               hops := t.hops + 1 }, backoffMs t.hops)

/-- Follow a sequence of redirects, stopping on the first error. -/
def RedirectTracker.followAll : RedirectTracker → List Redirect → Except RedirectError RedirectTracker
  | t, [] => .ok t
  | t, r :: rs =>
    match t.follow r with
    | .error err => .error err
    | .ok (t', _) => t'.followAll rs

theorem redirect_init_invariants (initialAddr maxHops : Nat) :
    let t := RedirectTracker.init initialAddr maxHops
    1 ≤ t.maxHops ∧ t.hops = 0 ∧ t.visited.Nodup ∧ t.observedEpoch = 0 := by
  dsimp only [RedirectTracker.init]
  exact ⟨by omega, rfl, by simp, rfl⟩

/-- An empty redirect target fails closed. -/
theorem redirect_rejects_empty (t : RedirectTracker) (epoch : Nat) :
    t.follow { epoch := epoch, leaderAddr := none } = .error .emptyTarget :=
  rfl

/-- A stale redirect epoch fails closed without mutating the tracker. -/
theorem redirect_rejects_stale (t : RedirectTracker) (epoch addr : Nat)
    (hstale : epoch < t.observedEpoch) :
    t.follow { epoch := epoch, leaderAddr := some addr } =
      .error (.staleEpoch epoch t.observedEpoch) := by
  simp [RedirectTracker.follow, hstale]

/-- Revisiting any already-visited endpoint fails closed with `loopDetected`. -/
theorem redirect_rejects_visited (t : RedirectTracker) (epoch addr : Nat)
    (hge : ¬ epoch < t.observedEpoch) (hmem : addr ∈ t.visited) :
    t.follow { epoch := epoch, leaderAddr := some addr } = .error (.loopDetected addr) := by
  simp [RedirectTracker.follow, hge, hmem]

/-- Every accepted redirect advances `observedEpoch` monotonically. -/
theorem redirect_epoch_monotone (t t' : RedirectTracker) (r : Redirect) (delay : Nat)
    (hok : t.follow r = .ok (t', delay)) :
    t.observedEpoch ≤ t'.observedEpoch ∧ t'.observedEpoch = r.epoch := by
  unfold RedirectTracker.follow at hok
  cases haddr : r.leaderAddr with
  | none => simp [haddr] at hok
  | some addr =>
    simp only [haddr] at hok
    split at hok
    · cases hok
    · split at hok
      · cases hok
      · split at hok
        · cases hok
        · cases hok
          dsimp only
          omega

/-- Loop freedom: every accepted redirect targets an address not previously visited,
and records it in `visited`. -/
theorem redirect_no_revisit (t t' : RedirectTracker) (r : Redirect) (delay : Nat)
    (hok : t.follow r = .ok (t', delay)) :
    ∃ addr, r.leaderAddr = some addr ∧ addr ∉ t.visited ∧ t'.visited = addr :: t.visited := by
  unfold RedirectTracker.follow at hok
  cases haddr : r.leaderAddr with
  | none => simp [haddr] at hok
  | some addr =>
    simp only [haddr] at hok
    split at hok
    · cases hok
    · rename_i _
      split at hok
      · cases hok
      · rename_i hnotMem
        split at hok
        · cases hok
        · cases hok
          exact ⟨addr, rfl, hnotMem, rfl⟩

/-- Accepted redirects preserve duplicate-free `visited`, ensuring no address is visited twice
over any redirect chain. -/
theorem redirect_preserves_nodup (t t' : RedirectTracker) (r : Redirect) (delay : Nat)
    (hnodup : t.visited.Nodup) (hok : t.follow r = .ok (t', delay)) :
    t'.visited.Nodup := by
  obtain ⟨_, _, hnotMem, hvis⟩ := redirect_no_revisit t t' r delay hok
  rw [hvis]
  exact List.nodup_cons.mpr ⟨hnotMem, hnodup⟩

theorem redirect_visited_monotone (t t' : RedirectTracker) (r : Redirect) (delay : Nat)
    (hok : t.follow r = .ok (t', delay)) :
    ∀ x ∈ t.visited, x ∈ t'.visited := by
  obtain ⟨addr, _, _, hvis⟩ := redirect_no_revisit t t' r delay hok
  rw [hvis]
  exact fun x hx => List.mem_cons_of_mem addr hx

/-- Every accepted redirect returns a bounded backoff delay (`≤ 1000 ms`). -/
theorem redirect_delay_bounded (t t' : RedirectTracker) (r : Redirect) (delay : Nat)
    (hok : t.follow r = .ok (t', delay)) :
    delay ≤ 1000 := by
  unfold RedirectTracker.follow at hok
  cases haddr : r.leaderAddr with
  | none => simp [haddr] at hok
  | some addr =>
    simp only [haddr] at hok
    split at hok
    · cases hok
    · split at hok
      · cases hok
      · split at hok
        · cases hok
        · cases hok
          exact backoffMs_le_max t.hops

/-- Progress-rank descent: every accepted redirect strictly decreases the remaining hop budget
`maxHops - hops` while keeping `hops ≤ maxHops`. -/
theorem redirect_progress_rank_decreases (t t' : RedirectTracker) (r : Redirect) (delay : Nat)
    (hok : t.follow r = .ok (t', delay)) :
    t'.hops ≤ t.maxHops ∧
      t'.maxHops = t.maxHops ∧
      t'.maxHops - t'.hops < t.maxHops - t.hops := by
  unfold RedirectTracker.follow at hok
  cases haddr : r.leaderAddr with
  | none => simp [haddr] at hok
  | some addr =>
    simp only [haddr] at hok
    split at hok
    · cases hok
    · split at hok
      · cases hok
      · split at hok
        · cases hok
        · rename_i hlt
          cases hok
          dsimp only
          exact ⟨by omega, rfl, by omega⟩

/-- Multi-step invariant for `RedirectTracker.followAll`: exact hop accounting, budget bound,
monotonic epoch, and duplicate-free visited history. -/
theorem redirect_followAll_invariants (t t' : RedirectTracker) (rs : List Redirect)
    (hbudget : t.hops ≤ t.maxHops) (hnodup : t.visited.Nodup)
    (hok : t.followAll rs = .ok t') :
    t'.hops = t.hops + rs.length ∧
      t'.hops ≤ t.maxHops ∧
      t'.maxHops = t.maxHops ∧
      t.observedEpoch ≤ t'.observedEpoch ∧
      t'.visited.Nodup := by
  induction rs generalizing t with
  | nil =>
    cases hok
    exact ⟨by simp, hbudget, rfl, Nat.le_refl _, hnodup⟩
  | cons r rest ih =>
    unfold RedirectTracker.followAll at hok
    cases hstep : t.follow r with
    | error err => simp [hstep] at hok
    | ok pair =>
      obtain ⟨mid, delay⟩ := pair
      simp [hstep] at hok
      have ⟨hmidLe, hmEq, _⟩ := redirect_progress_rank_decreases t mid r delay hstep
      have hmidEpoch := (redirect_epoch_monotone t mid r delay hstep).1
      have hmidNodup := redirect_preserves_nodup t mid r delay hnodup hstep
      have hmidHops : mid.hops = t.hops + 1 := by
        unfold RedirectTracker.follow at hstep
        cases haddr : r.leaderAddr with
        | none => simp [haddr] at hstep
        | some addr =>
          simp only [haddr] at hstep
          split at hstep
          · cases hstep
          · split at hstep
            · cases hstep
            · split at hstep
              · cases hstep
              · cases hstep; rfl
      have ⟨h1, h2, h3, h4, h5⟩ := ih mid (by omega) hmidNodup hok
      simp only [List.length_cons]
      exact ⟨by omega, by omega, by omega, by omega, h5⟩

/-- Termination bound: starting from a valid tracker (`t.hops ≤ t.maxHops`), any accepted
redirect sequence has length at most `t.maxHops - t.hops`. -/
theorem redirect_termination_bound (t t' : RedirectTracker) (rs : List Redirect)
    (hbudget : t.hops ≤ t.maxHops) (hnodup : t.visited.Nodup)
    (hok : t.followAll rs = .ok t') :
    rs.length ≤ t.maxHops - t.hops := by
  induction rs generalizing t with
  | nil => simp
  | cons r rest ih =>
    unfold RedirectTracker.followAll at hok
    cases hstep : t.follow r with
    | error err => simp [hstep] at hok
    | ok pair =>
      obtain ⟨mid, delay⟩ := pair
      simp [hstep] at hok
      have ⟨hmidLe, hmEq, hrank⟩ := redirect_progress_rank_decreases t mid r delay hstep
      have hmidNodup := redirect_preserves_nodup t mid r delay hnodup hstep
      have hrec := ih mid (by omega) hmidNodup hok
      simp only [List.length_cons]
      omega

/-- Any redirect chain longer than the remaining hop budget must terminate with an error. -/
theorem redirect_exceeds_maxHops_rejected (t : RedirectTracker) (rs : List Redirect)
    (hbudget : t.hops ≤ t.maxHops) (hnodup : t.visited.Nodup)
    (htooLong : t.maxHops - t.hops < rs.length) :
    ∃ err, t.followAll rs = .error err := by
  cases hres : t.followAll rs with
  | error err => exact ⟨err, rfl⟩
  | ok t' =>
    have hle := redirect_termination_bound t t' rs hbudget hnodup hres
    omega

/-- Negative witness: omitting the `visited` check permits a `1 → 2 → 1` redirect cycle
within a 3-hop budget. -/
theorem refuted_redirect_without_visited_allows_loop :
    let noLoopCheck := fun (obs : Nat) (r : Redirect) =>
      match r.leaderAddr with
      | none => none
      | some addr => if r.epoch < obs then none else some (r.epoch, addr)
    noLoopCheck 0 { epoch := 2, leaderAddr := some 2 } = some (2, 2) ∧
      noLoopCheck 2 { epoch := 2, leaderAddr := some 1 } = some (2, 1) ∧
      ((RedirectTracker.init 1 3).follow { epoch := 2, leaderAddr := some 2 } >>=
        fun p => p.1.follow { epoch := 2, leaderAddr := some 1 }) = .error (.loopDetected 1) := by
  exact ⟨rfl, rfl, rfl⟩

private def redirectCheck0 : RedirectTracker := RedirectTracker.init 1 2
private def redirectCheck1 := redirectCheck0.follow { epoch := 2, leaderAddr := some 2 }
private def redirectCheck2 :=
  redirectCheck1.bind fun p => p.1.follow { epoch := 2, leaderAddr := some 1 }
private def redirectCheck3 :=
  redirectCheck1.bind fun p => p.1.follow { epoch := 1, leaderAddr := some 3 }
private def redirectCheck4 :=
  redirectCheck1.bind fun p => p.1.follow { epoch := 3, leaderAddr := some 3 }
private def redirectCheck5 :=
  redirectCheck4.bind fun p => p.1.follow { epoch := 3, leaderAddr := some 4 }

#guard match redirectCheck1.map Prod.snd with | .ok 25 => true | _ => false
#guard match redirectCheck2 with | .error (.loopDetected 1) => true | _ => false
#guard match redirectCheck3 with | .error (.staleEpoch 1 2) => true | _ => false
#guard match redirectCheck4.map Prod.snd with | .ok 50 => true | _ => false
#guard match redirectCheck5 with | .error (.tooManyHops 2) => true | _ => false
#guard backoffMs 6 == 1000
#guard backoffMs 10 == 1000

end Purr.HaFailover
