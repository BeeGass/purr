/-!
# Pre-zeroed `FS_NOCOW_FL` in-place WAL and adaptive group-commit durability

Models and verifies pre-zeroed `FS_NOCOW_FL` WAL segments overwritten in-place together
with adaptive group-commit batching:

1. `WalSegment` and `recoverPrefix`:
   - `prezeroed_tail_never_valid_frame`: an unwritten `zeroSlot` or a torn partial overwrite
     (`crcValid = false`) terminates recovery and never decodes trailing slots.
   - `nocow_inplace_crash_prefix_monotone`: crashing at overwrite index `k` recovers the exact
     contiguous prefix `frames.take k`, monotone under `k1 ≤ k2`, and bounded by `syncedTicket`
     when recovery stops at the sync barrier.
2. Adaptive group-commit state machine (`submit`, `coalesceNonUrgent`, `flushAndSync`, `ackReady`):
   - `coalesce_absorbs_contiguous_tickets`: absorbing `Batch(t1..t2)` and `Batch(t2+1..t3)`
     yields `Batch(t1..t3)` with exact concatenated event sequence `b1.events ++ b2.events`.
   - `groupCommit_preserves_invariant`: preserves `∀ t ∈ ackedTickets, t ≤ syncedTicket` and
     durable WAL coverage across arbitrary traces.
   - `acked_ticket_survives_crash`: zero acknowledged commits are ever lost across a clean
     crash or a torn in-place overwrite into the next zero slot.
-/

namespace Purr.NocowGroupCommit

/-! ## 1. Pre-zeroed `FS_NOCOW_FL` WAL segment and recovery prefix -/

/-- Sealed WAL frame covering an inclusive ticket range `[firstTicket, lastTicket]`. -/
structure SealedFrame where
  firstTicket : Nat
  lastTicket : Nat
  events : List Nat
  crcValid : Bool
  hRange : firstTicket ≤ lastTicket
  deriving DecidableEq, Repr

/-- Slot inside a pre-zeroed `FS_NOCOW_FL` WAL segment. -/
inductive WalSlot where
  | zeroSlot
  | written (frame : SealedFrame)
  deriving DecidableEq, Repr

/-- Fixed-capacity WAL segment represented as a list of slots. -/
abbrev WalSegment := List WalSlot

/-- Create a pre-zeroed segment of `cap` slots. -/
def WalSegment.prezeroed (cap : Nat) : WalSegment :=
  List.replicate cap .zeroSlot

/-- Recover the contiguous CRC-valid prefix of frames starting at slot 0, halting at the
first unwritten `zeroSlot` or torn frame (`crcValid = false`). -/
def recoverPrefix : WalSegment → List SealedFrame
  | [] => []
  | .zeroSlot :: _ => []
  | .written f :: rest =>
    if f.crcValid then f :: recoverPrefix rest else []

private theorem recoverPrefix_map_written_valid (frames : List SealedFrame)
    (hvalid : ∀ f ∈ frames, f.crcValid = true) :
    recoverPrefix (frames.map .written) = frames := by
  induction frames with
  | nil => rfl
  | cons f rest ih =>
    have hf : f.crcValid = true := hvalid f List.mem_cons_self
    have hrest : ∀ g ∈ rest, g.crcValid = true :=
      fun g hg => hvalid g (List.mem_cons_of_mem f hg)
    simp only [List.map_cons, recoverPrefix]
    rw [ite_eq_left hf]
    exact congrArg (List.cons f) (ih hrest)

private theorem recoverPrefix_append_zero (pre tail : WalSegment) :
    recoverPrefix (pre ++ .zeroSlot :: tail) = recoverPrefix pre := by
  induction pre with
  | nil => rfl
  | cons slot rest ih =>
    cases slot with
    | zeroSlot => rfl
    | written f =>
      simp only [List.cons_append, recoverPrefix]
      cases f.crcValid with
      | false => simp only [Bool.false_eq_true, ite_false]
      | true => rw [ite_eq_left rfl, ite_eq_left rfl, ih]

private theorem recoverPrefix_append_invalid (pre tail : WalSegment) (torn : SealedFrame)
    (htorn : torn.crcValid = false) :
    recoverPrefix (pre ++ .written torn :: tail) = recoverPrefix pre := by
  induction pre with
  | nil =>
    simp only [List.nil_append, recoverPrefix]
    rw [ite_eq_right (by rw [htorn]; decide)]
  | cons slot rest ih =>
    cases slot with
    | zeroSlot => rfl
    | written f =>
      simp only [List.cons_append, recoverPrefix]
      cases f.crcValid with
      | false => simp only [Bool.false_eq_true, ite_false]
      | true => rw [ite_eq_left rfl, ite_eq_left rfl, ih]

private theorem recoverPrefix_append_replicate_zero (frames : List SealedFrame) (n : Nat)
    (hvalid : ∀ f ∈ frames, f.crcValid = true) :
    recoverPrefix (frames.map .written ++ List.replicate n .zeroSlot) = frames := by
  cases n with
  | zero =>
    simp only [List.replicate_zero, List.append_nil]
    exact recoverPrefix_map_written_valid frames hvalid
  | succ m =>
    simp only [List.replicate_succ]
    rw [recoverPrefix_append_zero]
    exact recoverPrefix_map_written_valid frames hvalid

private theorem recoverPrefix_append_torn_zero (frames : List SealedFrame) (torn : SealedFrame)
    (n : Nat) (hvalid : ∀ f ∈ frames, f.crcValid = true) (htorn : torn.crcValid = false) :
    recoverPrefix (frames.map .written ++ .written torn :: List.replicate n .zeroSlot) =
      frames := by
  rw [recoverPrefix_append_invalid _ _ torn htorn]
  exact recoverPrefix_map_written_valid frames hvalid

/-- Neither an unwritten `zeroSlot` nor a torn partial overwrite (`crcValid = false`) is ever
decoded as a committed frame, and recovery halts before any trailing slot. -/
theorem prezeroed_tail_never_valid_frame (pre tail : WalSegment)
    (torn : SealedFrame) (htorn : torn.crcValid = false) :
    recoverPrefix (pre ++ .zeroSlot :: tail) = recoverPrefix pre ∧
      recoverPrefix (pre ++ .written torn :: tail) = recoverPrefix pre :=
  ⟨recoverPrefix_append_zero pre tail, recoverPrefix_append_invalid pre tail torn htorn⟩

/-- Overwrite consecutive slots starting at `offset` in `seg`. -/
def overwriteFrom (seg : WalSegment) (offset : Nat) : List SealedFrame → WalSegment
  | [] => seg
  | f :: rest => overwriteFrom (seg.set offset (.written f)) (offset + 1) rest

/-- Resulting pre-zeroed segment after overwriting the first `k` frames in-place, optionally
leaving a torn partial frame at index `k`. -/
def crashAt (frames : List SealedFrame) (cap k : Nat) (torn : Option SealedFrame) : WalSegment :=
  let base := overwriteFrom (WalSegment.prezeroed cap) 0 (frames.take k)
  match torn with
  | none => base
  | some t => base.set k (.written t)

private theorem set_append_cons {α : Type} (xs ys : List α) (x v : α) :
    (xs ++ x :: ys).set xs.length v = xs ++ v :: ys := by
  induction xs with
  | nil => rfl
  | cons a rest ih =>
    simp only [List.length_cons, List.cons_append]
    exact congrArg (List.cons a) ih

private theorem set_of_length_le {α : Type} (xs : List α) (i : Nat) (v : α)
    (h : xs.length ≤ i) :
    xs.set i v = xs := by
  induction xs generalizing i with
  | nil => rfl
  | cons a rest ih =>
    cases i with
    | zero =>
      simp only [List.length_cons] at h
      omega
    | succ j =>
      exact congrArg (List.cons a) (ih j (by simp only [List.length_cons] at h; omega))

private theorem mem_of_mem_take_local {α : Type} {xs : List α} {k : Nat} {x : α}
    (h : x ∈ xs.take k) : x ∈ xs := by
  induction xs generalizing k with
  | nil => simp at h
  | cons a rest ih =>
    cases k with
    | zero => simp at h
    | succ j =>
      cases List.mem_cons.mp h with
      | inl heq => subst heq; exact List.mem_cons_self
      | inr htail => exact List.mem_cons_of_mem a (ih htail)

private theorem overwriteFrom_zero_eq (done todo : List SealedFrame) (rem : Nat)
    (hfit : todo.length ≤ rem) :
    overwriteFrom (done.map .written ++ List.replicate rem .zeroSlot) done.length todo =
      (done ++ todo).map .written ++ List.replicate (rem - todo.length) .zeroSlot := by
  induction todo generalizing done rem with
  | nil =>
    simp only [overwriteFrom, List.append_nil, List.length_nil, Nat.sub_zero]
  | cons f rest ih =>
    cases rem with
    | zero =>
      simp only [List.length_cons] at hfit
      omega
    | succ m =>
      simp only [overwriteFrom, List.replicate_succ]
      have hlen : (done.map WalSlot.written).length = done.length := by
        simp only [List.length_map]
      rw [← hlen, set_append_cons, hlen]
      have hrew :
          done.map WalSlot.written ++ WalSlot.written f :: List.replicate m WalSlot.zeroSlot =
            (done ++ [f]).map WalSlot.written ++ List.replicate m WalSlot.zeroSlot := by
        simp only [List.map_append, List.map_cons, List.map_nil, List.append_assoc,
          List.cons_append, List.nil_append]
      rw [hrew]
      have hlen' : (done ++ [f]).length = done.length + 1 := by
        simp only [List.length_append, List.length_singleton]
      rw [← hlen']
      have hfit' : rest.length ≤ m := by
        simp only [List.length_cons] at hfit
        omega
      rw [ih (done ++ [f]) m hfit']
      have hsub : m - rest.length = m + 1 - (rest.length + 1) := by omega
      simp only [List.append_assoc, List.cons_append, List.nil_append, List.length_cons, hsub]

private theorem crashAt_recover_exact (frames : List SealedFrame) (cap k : Nat)
    (torn : Option SealedFrame)
    (hvalid : ∀ f ∈ frames, f.crcValid = true)
    (hcap : frames.length ≤ cap)
    (hk : k ≤ frames.length)
    (htorn : ∀ t, torn = some t → t.crcValid = false) :
    recoverPrefix (crashAt frames cap k torn) = frames.take k := by
  have htakeLen : (frames.take k).length = k := by
    rw [List.length_take]
    omega
  have htakeValid : ∀ f ∈ frames.take k, f.crcValid = true :=
    fun f hf => hvalid f (mem_of_mem_take_local hf)
  have hbase :
      overwriteFrom (WalSegment.prezeroed cap) 0 (frames.take k) =
        (frames.take k).map .written ++ List.replicate (cap - k) .zeroSlot := by
    have h := overwriteFrom_zero_eq [] (frames.take k) cap (by omega)
    simpa only [List.map_nil, List.nil_append, List.length_nil, WalSegment.prezeroed,
      htakeLen] using h
  unfold crashAt
  rw [hbase]
  cases torn with
  | none =>
    exact recoverPrefix_append_replicate_zero (frames.take k) (cap - k) htakeValid
  | some t =>
    dsimp only
    have ht : t.crcValid = false := htorn t rfl
    by_cases hlt : k < cap
    · have hrem : cap - k = (cap - k - 1) + 1 := by omega
      rw [hrem, List.replicate_succ]
      have hlen : ((frames.take k).map WalSlot.written).length = k := by
        rw [List.length_map, htakeLen]
      have hset := set_append_cons ((frames.take k).map WalSlot.written)
        (List.replicate (cap - k - 1) WalSlot.zeroSlot) WalSlot.zeroSlot (WalSlot.written t)
      rw [hlen] at hset
      rw [hset]
      exact recoverPrefix_append_torn_zero (frames.take k) t (cap - k - 1) htakeValid ht
    · have heq : cap - k = 0 := by omega
      rw [heq, List.replicate_zero, List.append_nil]
      have hlen : ((frames.take k).map WalSlot.written).length ≤ k := by
        rw [List.length_map, htakeLen]
        exact Nat.le_refl _
      rw [set_of_length_le _ _ _ hlen]
      exact recoverPrefix_map_written_valid (frames.take k) htakeValid

private theorem take_prefix_of_le {α : Type} (xs : List α) (k1 k2 : Nat) (h : k1 ≤ k2) :
    ∃ suffix : List α, xs.take k1 ++ suffix = xs.take k2 := by
  induction xs generalizing k1 k2 with
  | nil => exact ⟨[], by simp⟩
  | cons x rest ih =>
    cases k1 with
    | zero => exact ⟨(x :: rest).take k2, rfl⟩
    | succ j1 =>
      cases k2 with
      | zero => omega
      | succ j2 =>
        obtain ⟨suf, hsuf⟩ := ih j1 j2 (by omega)
        exact ⟨suf, congrArg (List.cons x) hsuf⟩

/-- Crash recovery over an in-place overwritten pre-zeroed `FS_NOCOW_FL` segment always
recovers the exact contiguous prefix `frames.take k`, is prefix-monotone in `k`, and keeps
every recovered frame's `lastTicket ≤ syncedTicket` whenever overwrite/sync barriers stop
at `k ≤ syncedCount`. -/
theorem nocow_inplace_crash_prefix_monotone (frames : List SealedFrame)
    (cap k1 k2 syncedTicket : Nat) (torn1 torn2 : Option SealedFrame)
    (hvalid : ∀ f ∈ frames, f.crcValid = true)
    (hcap : frames.length ≤ cap)
    (hk12 : k1 ≤ k2)
    (hk2 : k2 ≤ frames.length)
    (htorn1 : ∀ t, torn1 = some t → t.crcValid = false)
    (htorn2 : ∀ t, torn2 = some t → t.crcValid = false)
    (hsynced : ∀ f ∈ frames.take k2, f.lastTicket ≤ syncedTicket) :
    let r1 := recoverPrefix (crashAt frames cap k1 torn1)
    let r2 := recoverPrefix (crashAt frames cap k2 torn2)
    r1 = frames.take k1 ∧
      r2 = frames.take k2 ∧
      (∃ suffix : List SealedFrame, r1 ++ suffix = r2) ∧
      (∀ f ∈ r1, f.lastTicket ≤ syncedTicket) ∧
      (∀ f ∈ r2, f.lastTicket ≤ syncedTicket) := by
  dsimp only
  have hr1 := crashAt_recover_exact frames cap k1 torn1 hvalid hcap (Nat.le_trans hk12 hk2) htorn1
  have hr2 := crashAt_recover_exact frames cap k2 torn2 hvalid hcap hk2 htorn2
  have hpre := take_prefix_of_le frames k1 k2 hk12
  refine ⟨hr1, hr2, ?_, ?_, ?_⟩
  · rw [hr1, hr2]
    exact hpre
  · intro f hf
    rw [hr1] at hf
    obtain ⟨suf, hsuf⟩ := hpre
    have hf2 : f ∈ frames.take k2 := by
      rw [← hsuf]
      exact List.mem_append.mpr (Or.inl hf)
    exact hsynced f hf2
  · intro f hf
    rw [hr2] at hf
    exact hsynced f hf

/-! ## 2. Adaptive group-commit batching and acknowledged-ticket durability -/

/-- Contiguous batch of queued events spanning `[firstTicket, lastTicket]`. -/
structure CommitBatch where
  firstTicket : Nat
  lastTicket : Nat
  events : List Nat
  hRange : firstTicket ≤ lastTicket
  deriving DecidableEq, Repr

/-- Merge two adjacent commit batches iff `b1.lastTicket + 1 = b2.firstTicket`. -/
def coalesceBatches (b1 b2 : CommitBatch) : Option CommitBatch :=
  if h : b1.lastTicket + 1 = b2.firstTicket then
    some { firstTicket := b1.firstTicket
           lastTicket := b2.lastTicket
           events := b1.events ++ b2.events
           hRange := Nat.le_trans b1.hRange (Nat.le_trans (Nat.le_succ _) (by
             have := b2.hRange
             omega)) }
  else
    none

/-- Absorbing contiguous `Batch(t1..t2)` and `Batch(t2+1..t3)` yields `Batch(t1..t3)` with
the exact concatenated event sequence `b1.events ++ b2.events`. -/
theorem coalesce_absorbs_contiguous_tickets (b1 b2 : CommitBatch)
    (hcont : b1.lastTicket + 1 = b2.firstTicket) :
    ∃ merged : CommitBatch,
      coalesceBatches b1 b2 = some merged ∧
      merged.firstTicket = b1.firstTicket ∧
      merged.lastTicket = b2.lastTicket ∧
      merged.events = b1.events ++ b2.events := by
  unfold coalesceBatches
  rw [dite_eq_left hcont]
  exact ⟨_, rfl, rfl, rfl, rfl⟩

/-- Negative witness: non-contiguous batches (`lastTicket + 1 ≠ firstTicket`) refuse coalescing. -/
theorem refuted_coalesce_with_gap :
    let b1 : CommitBatch := { firstTicket := 1, lastTicket := 2, events := [10, 11], hRange := by decide }
    let b2 : CommitBatch := { firstTicket := 4, lastTicket := 5, events := [13, 14], hRange := by decide }
    coalesceBatches b1 b2 = none := by
  decide

/-- Absorb a single `(ticket, event)` pair into the optional coalesced batch. -/
def enqueueCoalesced (cur : Option CommitBatch) (expectedFirst ticket event : Nat) :
    Option CommitBatch × Bool :=
  match cur with
  | none =>
    if ticket == expectedFirst then
      (some { firstTicket := ticket
              lastTicket := ticket
              events := [event]
              hRange := Nat.le_refl ticket }, true)
    else
      (none, false)
  | some b =>
    if h : b.lastTicket + 1 = ticket then
      (some { firstTicket := b.firstTicket
              lastTicket := ticket
              events := b.events ++ [event]
              hRange := Nat.le_trans b.hRange (by omega) }, true)
    else
      (some b, false)

/-- Full adaptive group-commit queue state paired with a pre-zeroed `FS_NOCOW_FL` WAL segment. -/
structure GroupCommitState where
  nextTicket : Nat
  submitted : List (Nat × Nat)
  coalescedBatch : Option CommitBatch
  wal : WalSegment
  writeCursor : Nat
  syncedTicket : Nat
  ackedTickets : List Nat
  deriving DecidableEq, Repr

/-- Initial durable state with ticket counter starting at `1` and a pre-zeroed segment. -/
def GroupCommitState.init (cap : Nat) : GroupCommitState :=
  { nextTicket := 1
    submitted := []
    coalescedBatch := none
    wal := WalSegment.prezeroed cap
    writeCursor := 0
    syncedTicket := 0
    ackedTickets := [] }

/-- Enqueue a new commit event with the next monotonic ticket (unsynced, unacked). -/
def GroupCommitState.submit (st : GroupCommitState) (event : Nat) : GroupCommitState :=
  { st with
    nextTicket := st.nextTicket + 1
    submitted := st.submitted ++ [(st.nextTicket, event)] }

/-- Fold the oldest submitted non-urgent event into `coalescedBatch` when contiguous. -/
def GroupCommitState.coalesceNonUrgent (st : GroupCommitState) : GroupCommitState :=
  match st.submitted with
  | [] => st
  | (ticket, event) :: rest =>
    let (nextBatch, absorbed) :=
      enqueueCoalesced st.coalescedBatch (st.syncedTicket + 1) ticket event
    if absorbed then
      { st with submitted := rest, coalescedBatch := nextBatch }
    else
      st

/-- Write `coalescedBatch` into the next pre-zeroed slot in-place and issue a sync barrier
before advancing `syncedTicket`. If the segment is full, leaves state unchanged. -/
def GroupCommitState.flushAndSync (st : GroupCommitState) : GroupCommitState :=
  match st.coalescedBatch with
  | none => st
  | some b =>
    if st.writeCursor < st.wal.length then
      let frame : SealedFrame :=
        { firstTicket := b.firstTicket
          lastTicket := b.lastTicket
          events := b.events
          crcValid := true
          hRange := b.hRange }
      { st with
        coalescedBatch := none
        wal := st.wal.set st.writeCursor (.written frame)
        writeCursor := st.writeCursor + 1
        syncedTicket := b.lastTicket }
    else
      st

/-- Acknowledge ticket `t` strictly only after the sync barrier has reached `t`. -/
def GroupCommitState.ackReady (st : GroupCommitState) (t : Nat) : GroupCommitState :=
  if 1 ≤ t && t ≤ st.syncedTicket then
    { st with ackedTickets := t :: st.ackedTickets }
  else
    st

/-- Operations driving the adaptive group-commit queue. -/
inductive CommitOp where
  | submit (event : Nat)
  | coalesceNonUrgent
  | flushAndSync
  | ackReady (ticket : Nat)
  deriving DecidableEq, Repr

/-- Execute one operation on `GroupCommitState`. -/
def GroupCommitState.step (st : GroupCommitState) : CommitOp → GroupCommitState
  | .submit ev => st.submit ev
  | .coalesceNonUrgent => st.coalesceNonUrgent
  | .flushAndSync => st.flushAndSync
  | .ackReady t => st.ackReady t

/-- Execute a finite sequence of operations. -/
def GroupCommitState.runOps (st : GroupCommitState) : List CommitOp → GroupCommitState
  | [] => st
  | op :: rest => (st.step op).runOps rest

/-- Safety and WAL-backing invariant for `GroupCommitState`. -/
structure GroupCommitInvariant (st : GroupCommitState) : Prop where
  ackedPos : ∀ t ∈ st.ackedTickets, 1 ≤ t
  ackedLeSynced : ∀ t ∈ st.ackedTickets, t ≤ st.syncedTicket
  batchContig : ∀ b, st.coalescedBatch = some b → b.firstTicket = st.syncedTicket + 1
  walBacked :
    ∃ fs : List SealedFrame,
      st.wal = fs.map .written ++ List.replicate (st.wal.length - fs.length) .zeroSlot ∧
      fs.length = st.writeCursor ∧
      st.writeCursor ≤ st.wal.length ∧
      (∀ f ∈ fs, f.crcValid = true) ∧
      (∀ t, 1 ≤ t → t ≤ st.syncedTicket →
        ∃ f ∈ fs, f.firstTicket ≤ t ∧ t ≤ f.lastTicket)

theorem groupCommit_init_invariant (cap : Nat) :
    GroupCommitInvariant (GroupCommitState.init cap) where
  ackedPos := by intro _ ht; cases ht
  ackedLeSynced := by intro _ ht; cases ht
  batchContig := by intro _ hb; cases hb
  walBacked := by
    refine ⟨[], ?_, rfl, Nat.zero_le _, ?_, ?_⟩
    · simp only [GroupCommitState.init, List.map_nil, List.nil_append, List.length_nil,
        Nat.sub_zero, WalSegment.prezeroed, List.length_replicate]
    · intro _ hf
      cases hf
    · intro _ h1 h0
      simp only [GroupCommitState.init] at h0
      omega

theorem submit_preserves_invariant {st : GroupCommitState} (ev : Nat)
    (hinv : GroupCommitInvariant st) :
    GroupCommitInvariant (st.submit ev) where
  ackedPos := hinv.ackedPos
  ackedLeSynced := hinv.ackedLeSynced
  batchContig := hinv.batchContig
  walBacked := hinv.walBacked

theorem coalesceNonUrgent_preserves_invariant {st : GroupCommitState}
    (hinv : GroupCommitInvariant st) :
    GroupCommitInvariant st.coalesceNonUrgent := by
  unfold GroupCommitState.coalesceNonUrgent
  cases st.submitted with
  | nil => exact hinv
  | cons pair rest =>
    obtain ⟨ticket, event⟩ := pair
    cases hcur : st.coalescedBatch with
    | none =>
      dsimp only [enqueueCoalesced]
      by_cases hmatch : (ticket == st.syncedTicket + 1) = true
      · rw [ite_eq_left hmatch]
        dsimp only
        rw [ite_eq_left rfl]
        refine ⟨hinv.ackedPos, hinv.ackedLeSynced, ?_, hinv.walBacked⟩
        intro b hb
        have hbeq : ticket = st.syncedTicket + 1 := eq_of_beq hmatch
        have hb' := Option.some.inj hb
        subst hb'
        exact hbeq
      · rw [ite_eq_right hmatch]
        dsimp only
        simp only [Bool.false_eq_true, ite_false]
        exact hinv
    | some b0 =>
      dsimp only [enqueueCoalesced]
      by_cases hmatch : b0.lastTicket + 1 = ticket
      · rw [dite_eq_left hmatch]
        dsimp only
        rw [ite_eq_left rfl]
        refine ⟨hinv.ackedPos, hinv.ackedLeSynced, ?_, hinv.walBacked⟩
        intro b hb
        have hb' := Option.some.inj hb
        subst hb'
        exact hinv.batchContig b0 hcur
      · rw [dite_eq_right hmatch]
        dsimp only
        simp only [Bool.false_eq_true, ite_false]
        exact hinv

theorem flushAndSync_preserves_invariant {st : GroupCommitState}
    (hinv : GroupCommitInvariant st) :
    GroupCommitInvariant st.flushAndSync := by
  unfold GroupCommitState.flushAndSync
  cases hb : st.coalescedBatch with
  | none => exact hinv
  | some b =>
    dsimp only
    by_cases hroom : st.writeCursor < st.wal.length
    · rw [ite_eq_left hroom]
      have hfirst : b.firstTicket = st.syncedTicket + 1 := hinv.batchContig b hb
      have hmono : st.syncedTicket ≤ b.lastTicket := by
        have := b.hRange
        omega
      obtain ⟨fs, hwal, hlenFs, _, hvalidFs, hcovFs⟩ := hinv.walBacked
      refine ⟨hinv.ackedPos, ?_, ?_, ?_⟩
      · intro t ht
        exact Nat.le_trans (hinv.ackedLeSynced t ht) hmono
      · intro _ hnone
        cases hnone
      · let frame : SealedFrame :=
          { firstTicket := b.firstTicket
            lastTicket := b.lastTicket
            events := b.events
            crcValid := true
            hRange := b.hRange }
        have hmapLen : (fs.map WalSlot.written).length = st.writeCursor := by
          rw [List.length_map, hlenFs]
        have hwalExp :
            st.wal = fs.map WalSlot.written ++
              WalSlot.zeroSlot :: List.replicate (st.wal.length - fs.length - 1) WalSlot.zeroSlot := by
          have hrep :
              List.replicate (st.wal.length - fs.length) WalSlot.zeroSlot =
                WalSlot.zeroSlot :: List.replicate (st.wal.length - fs.length - 1) WalSlot.zeroSlot := by
            cases hm : st.wal.length - fs.length with
            | zero => omega
            | succ m =>
              simp only [List.replicate_succ, Nat.add_sub_cancel]
          exact hwal.trans (congrArg (fs.map WalSlot.written ++ ·) hrep)
        have hnewWal :
            st.wal.set st.writeCursor (WalSlot.written frame) =
              (fs ++ [frame]).map WalSlot.written ++
                List.replicate ((st.wal.set st.writeCursor (WalSlot.written frame)).length -
                  (fs ++ [frame]).length) WalSlot.zeroSlot := by
          rw [List.length_set]
          have hsub : st.wal.length - (fs ++ [frame]).length = st.wal.length - fs.length - 1 := by
            simp only [List.length_append, List.length_singleton]
            omega
          rw [hsub]
          calc
            st.wal.set st.writeCursor (WalSlot.written frame)
                = (fs.map WalSlot.written ++
                    WalSlot.zeroSlot :: List.replicate (st.wal.length - fs.length - 1) WalSlot.zeroSlot).set
                    (fs.map WalSlot.written).length (WalSlot.written frame) := by
                  rw [hmapLen, ← hwalExp]
            _ = fs.map WalSlot.written ++
                  WalSlot.written frame :: List.replicate (st.wal.length - fs.length - 1) WalSlot.zeroSlot :=
                set_append_cons _ _ _ _
            _ = (fs ++ [frame]).map WalSlot.written ++
                  List.replicate (st.wal.length - fs.length - 1) WalSlot.zeroSlot := by
                simp only [List.map_append, List.map_cons, List.map_nil, List.append_assoc,
                  List.cons_append, List.nil_append]
        refine ⟨fs ++ [frame], hnewWal, ?_, ?_, ?_, ?_⟩
        · dsimp only
          simp only [List.length_append, List.length_singleton, hlenFs]
        · dsimp only
          rw [List.length_set]
          omega
        · intro f hf
          cases List.mem_append.mp hf with
          | inl hOld => exact hvalidFs f hOld
          | inr hNew =>
            simp only [List.mem_cons, List.not_mem_nil, or_false] at hNew
            subst hNew
            rfl
        · intro t hpos hle
          by_cases hold : t ≤ st.syncedTicket
          · obtain ⟨f, hf, hlo, hhi⟩ := hcovFs t hpos hold
            exact ⟨f, List.mem_append.mpr (Or.inl hf), hlo, hhi⟩
          · refine ⟨frame, List.mem_append.mpr (Or.inr List.mem_cons_self), ?_, hle⟩
            change b.firstTicket ≤ t
            omega
    · rw [ite_eq_right hroom]
      exact hinv

theorem ackReady_preserves_invariant {st : GroupCommitState} (t : Nat)
    (hinv : GroupCommitInvariant st) :
    GroupCommitInvariant (st.ackReady t) := by
  unfold GroupCommitState.ackReady
  by_cases hcond : (decide (1 ≤ t) && decide (t ≤ st.syncedTicket)) = true
  · rw [ite_eq_left hcond]
    simp only [Bool.and_eq_true, decide_eq_true_eq] at hcond
    refine ⟨?_, ?_, hinv.batchContig, hinv.walBacked⟩
    · intro x hx
      cases List.mem_cons.mp hx with
      | inl heq => subst heq; exact hcond.1
      | inr htail => exact hinv.ackedPos x htail
    · intro x hx
      cases List.mem_cons.mp hx with
      | inl heq => subst heq; exact hcond.2
      | inr htail => exact hinv.ackedLeSynced x htail
  · rw [ite_eq_right hcond]
    exact hinv

/-- Every operation trace starting from `GroupCommitState.init cap` preserves
`GroupCommitInvariant`. -/
theorem groupCommit_runOps_invariant (cap : Nat) (ops : List CommitOp) :
    GroupCommitInvariant ((GroupCommitState.init cap).runOps ops) := by
  suffices h : ∀ (st : GroupCommitState) (os : List CommitOp),
      GroupCommitInvariant st → GroupCommitInvariant (st.runOps os) from
    h (GroupCommitState.init cap) ops (groupCommit_init_invariant cap)
  intro st os
  induction os generalizing st with
  | nil => exact id
  | cons op rest ih =>
    intro hinv
    apply ih
    cases op with
    | submit ev => exact submit_preserves_invariant ev hinv
    | coalesceNonUrgent => exact coalesceNonUrgent_preserves_invariant hinv
    | flushAndSync => exact flushAndSync_preserves_invariant hinv
    | ackReady t => exact ackReady_preserves_invariant t hinv

/-- Every acknowledged ticket stays `≤ syncedTicket` and survives both clean crashes and
torn in-place overwrites into the next pre-zeroed slot (zero acknowledged commits lost). -/
theorem acked_ticket_survives_crash (cap : Nat) (ops : List CommitOp)
    (torn : Option SealedFrame) (htorn : ∀ t, torn = some t → t.crcValid = false) :
    let st := (GroupCommitState.init cap).runOps ops
    let postCrashWal := match torn with
      | none => st.wal
      | some f => st.wal.set st.writeCursor (.written f)
    (∀ t ∈ st.ackedTickets, t ≤ st.syncedTicket) ∧
      (∀ t ∈ st.ackedTickets,
        ∃ f ∈ recoverPrefix postCrashWal, f.firstTicket ≤ t ∧ t ≤ f.lastTicket) := by
  have hinv := groupCommit_runOps_invariant cap ops
  obtain ⟨fs, hwal, hlenFs, hcurLe, hvalidFs, hcovFs⟩ := hinv.walBacked
  cases torn with
  | none =>
    dsimp only
    have hrec : recoverPrefix ((GroupCommitState.init cap).runOps ops).wal = fs := by
      rw [hwal]
      exact recoverPrefix_append_replicate_zero fs _ hvalidFs
    refine ⟨hinv.ackedLeSynced, ?_⟩
    intro t ht
    rw [hrec]
    exact hcovFs t (hinv.ackedPos t ht) (hinv.ackedLeSynced t ht)
  | some tf =>
    dsimp only
    have htf : tf.crcValid = false := htorn tf rfl
    have hrec :
        recoverPrefix
          (((GroupCommitState.init cap).runOps ops).wal.set
            ((GroupCommitState.init cap).runOps ops).writeCursor (.written tf)) = fs := by
      by_cases hlt : ((GroupCommitState.init cap).runOps ops).writeCursor <
          ((GroupCommitState.init cap).runOps ops).wal.length
      · have hmapLen : (fs.map WalSlot.written).length =
            ((GroupCommitState.init cap).runOps ops).writeCursor := by
          rw [List.length_map, hlenFs]
        have hrep :
            List.replicate (((GroupCommitState.init cap).runOps ops).wal.length - fs.length)
              WalSlot.zeroSlot =
              WalSlot.zeroSlot ::
                List.replicate (((GroupCommitState.init cap).runOps ops).wal.length -
                  fs.length - 1) WalSlot.zeroSlot := by
          cases hm : ((GroupCommitState.init cap).runOps ops).wal.length - fs.length with
          | zero => omega
          | succ m => simp only [List.replicate_succ, Nat.add_sub_cancel]
        have hwalExp :
            ((GroupCommitState.init cap).runOps ops).wal =
              fs.map WalSlot.written ++
                WalSlot.zeroSlot ::
                  List.replicate (((GroupCommitState.init cap).runOps ops).wal.length -
                    fs.length - 1) WalSlot.zeroSlot :=
          hwal.trans (congrArg (fs.map WalSlot.written ++ ·) hrep)
        have hset :
            ((GroupCommitState.init cap).runOps ops).wal.set
              ((GroupCommitState.init cap).runOps ops).writeCursor (WalSlot.written tf) =
            fs.map WalSlot.written ++
              WalSlot.written tf ::
                List.replicate (((GroupCommitState.init cap).runOps ops).wal.length -
                  fs.length - 1) WalSlot.zeroSlot := by
          calc
            ((GroupCommitState.init cap).runOps ops).wal.set
                ((GroupCommitState.init cap).runOps ops).writeCursor (WalSlot.written tf)
              = (fs.map WalSlot.written ++
                  WalSlot.zeroSlot ::
                    List.replicate (((GroupCommitState.init cap).runOps ops).wal.length -
                      fs.length - 1) WalSlot.zeroSlot).set
                  (fs.map WalSlot.written).length (WalSlot.written tf) := by
                  rw [hmapLen, ← hwalExp]
            _ = fs.map WalSlot.written ++
                  WalSlot.written tf ::
                    List.replicate (((GroupCommitState.init cap).runOps ops).wal.length -
                      fs.length - 1) WalSlot.zeroSlot :=
                set_append_cons _ _ _ _
        rw [hset]
        exact recoverPrefix_append_torn_zero fs tf _ hvalidFs htf
      · have heq : ((GroupCommitState.init cap).runOps ops).wal.length - fs.length = 0 := by omega
        have hlenGe : ((GroupCommitState.init cap).runOps ops).wal.length ≤
            ((GroupCommitState.init cap).runOps ops).writeCursor := by omega
        rw [set_of_length_le _ _ _ hlenGe, hwal, heq, List.replicate_zero, List.append_nil]
        exact recoverPrefix_map_written_valid fs hvalidFs
    refine ⟨hinv.ackedLeSynced, ?_⟩
    intro t ht
    rw [hrec]
    exact hcovFs t (hinv.ackedPos t ht) (hinv.ackedLeSynced t ht)

/-- Negative witness: acknowledging ticket `1` before `flushAndSync` is refused by
`ackReady`, and a crash before sync recovers zero committed frames. -/
theorem refuted_ack_before_sync_loses_ticket :
    let st := ((GroupCommitState.init 4).submit 42).coalesceNonUrgent
    st.syncedTicket = 0 ∧ (st.ackReady 1).ackedTickets = [] ∧ recoverPrefix st.wal = [] := by
  decide

-- Concrete end-to-end group-commit witness: submit 2 events, coalesce, flush+sync, ack both.
private example :
    let ops : List CommitOp :=
      [ .submit 100
      , .submit 101
      , .coalesceNonUrgent
      , .coalesceNonUrgent
      , .flushAndSync
      , .ackReady 1
      , .ackReady 2
      , .ackReady 3 ]
    let st := (GroupCommitState.init 4).runOps ops
    st.syncedTicket = 2 ∧
      st.ackedTickets = [2, 1] ∧
      (recoverPrefix st.wal).length = 1 := by
  decide

end Purr.NocowGroupCommit
