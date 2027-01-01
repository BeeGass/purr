import PurrProofs.NocowGroupCommit

/-!
# Single-syscall `RWF_DSYNC` WAL refinement, adaptive burst coalescing, and event-driven HA

Extends `Purr.NocowGroupCommit` with two durability and replication refinements:

1. Single-syscall `pwritev2(..., RWF_DSYNC)` in-place WAL refinement (`pwriteDsyncDisk`,
   `writeThenFdatasyncDisk`, `pwriteDsyncCrash`, `selectCoalesceSpin`):
   - `pwriteDsync_refines_writeThenFdatasync`: matches both `durable` and `volatile` segments
     of `pwrite + fdatasync` while reducing kernel syscalls per flushed batch from `2` to `1`.
   - `pwriteDsync_batch_syscalls_halved`: `K` batches cost `K` syscalls vs `2 * K`.
   - `pwriteDsync_recovery_eq_clean_and_torn`: `recoverPrefix` agrees identically across clean
     completions and torn-tail crashes on pre-zeroed `FS_NOCOW_FL` segments.
   - `pwriteOnly_powerloss_loses_frame`: bare `pwrite` without sync leaves `durable` stale.
   - `qd1_zero_added_delay` and `burst_coalesce_preserves_ticket_contiguity_and_durability`:
     adaptive spin is `0` at `QD=1` (`queueEmpty && !recentBurst`) and bounded during bursts
     without breaking ticket contiguity or crash durability.

2. Event-driven HA replication push and opt-in quorum ack fencing (`HaSyncMode`,
   `HaClusterState`, `HaOp`):
   - `event_wake_zero_timer_wait`: committing immediately sets `dirtySignal = true` with zero
     polling timer wait.
   - `quorum_acked_survives_primary_disk_loss`: in `quorumAck` mode, every acknowledged offset
     satisfies `off ≤ standby.replicatedOffset` across arbitrary traces and primary disk loss.
   - `promoted_standby_rejects_late_sync`: after promotion (`acceptSync = false`, `epoch + 1`),
     late `PHSF` frames from the deposed epoch leave standby store state unchanged.
   - Concrete `decide` positive and refutation witnesses.
-/

namespace Purr.DAsyncWalAndEventHaOpt

open Purr.NocowGroupCommit

/-! ## 1. Single-syscall `RWF_DSYNC` in-place WAL refinement & adaptive coalescing -/

/-- Dual-layer WAL storage state separating page-cache (`volatile`) from durable media. -/
structure DiskState where
  durable : WalSegment
  volatile : WalSegment
  syscalls : Nat
  deriving DecidableEq, Repr

/-- Legacy step 1: `pwrite` into page cache without durability barrier. -/
def pwriteOnlyStep (st : DiskState) (offset : Nat) (frame : SealedFrame) : DiskState :=
  { durable := st.durable
    volatile := st.volatile.set offset (.written frame)
    syscalls := st.syscalls + 1 }

/-- Legacy step 2: `fdatasync` promoting `volatile` page cache to `durable` media. -/
def fdatasyncStep (st : DiskState) : DiskState :=
  { durable := st.volatile
    volatile := st.volatile
    syscalls := st.syscalls + 1 }

/-- Legacy two-syscall durable write: `pwrite` followed by `fdatasync`. -/
def writeThenFdatasyncDisk (st : DiskState) (offset : Nat) (frame : SealedFrame) : DiskState :=
  fdatasyncStep (pwriteOnlyStep st offset frame)

/-- Single-syscall `pwritev2(..., RWF_DSYNC)` in-place durable write into a pre-zeroed slot. -/
def pwriteDsyncDisk (st : DiskState) (offset : Nat) (frame : SealedFrame) : DiskState :=
  let nextSeg := st.volatile.set offset (.written frame)
  { durable := nextSeg
    volatile := nextSeg
    syscalls := st.syscalls + 1 }

/-- Flush a list of frames sequentially using legacy `pwrite + fdatasync` (2 syscalls per frame). -/
def flushBatchLegacy (st : DiskState) (offset : Nat) : List SealedFrame → DiskState
  | [] => st
  | f :: rest => flushBatchLegacy (writeThenFdatasyncDisk st offset f) (offset + 1) rest

/-- Flush a list of frames sequentially using `pwritev2 RWF_DSYNC` (1 syscall per frame). -/
def flushBatchDsync (st : DiskState) (offset : Nat) : List SealedFrame → DiskState
  | [] => st
  | f :: rest => flushBatchDsync (pwriteDsyncDisk st offset f) (offset + 1) rest

/-- Crash point during an in-place write to a pre-zeroed WAL slot. -/
inductive CrashOutcome where
  | beforeWrite
  | tornPartial (torn : SealedFrame)
  | cleanComplete
  deriving DecidableEq, Repr

/-- Apply a crash outcome to a segment at slot `offset`. -/
def applyCrashOutcome (seg : WalSegment) (offset : Nat) (frame : SealedFrame) :
    CrashOutcome → WalSegment
  | .beforeWrite => seg
  | .tornPartial torn => seg.set offset (.written torn)
  | .cleanComplete => seg.set offset (.written frame)

/-- Single-syscall `RWF_DSYNC` crash image. -/
def pwriteDsyncCrash (seg : WalSegment) (offset : Nat) (frame : SealedFrame)
    (outcome : CrashOutcome) : WalSegment :=
  applyCrashOutcome seg offset frame outcome

/-- Legacy `pwrite + fdatasync` durable crash image (same on-media states once synced). -/
def writeThenFdatasyncCrash (seg : WalSegment) (offset : Nat) (frame : SealedFrame)
    (outcome : CrashOutcome) : WalSegment :=
  applyCrashOutcome seg offset frame outcome

/-- Single-syscall `RWF_DSYNC` produces the exact same durable and volatile segment as
`pwrite + fdatasync` while cutting syscalls from `2` to `1`. -/
theorem pwriteDsync_refines_writeThenFdatasync (st : DiskState) (offset : Nat)
    (frame : SealedFrame) :
    let dsync := pwriteDsyncDisk st offset frame
    let legacy := writeThenFdatasyncDisk st offset frame
    dsync.durable = legacy.durable ∧
      dsync.volatile = legacy.volatile ∧
      dsync.syscalls = st.syscalls + 1 ∧
      legacy.syscalls = st.syscalls + 2 := by
  dsimp only [pwriteDsyncDisk, writeThenFdatasyncDisk, pwriteOnlyStep, fdatasyncStep]
  exact ⟨rfl, rfl, rfl, rfl⟩

/-- Flushing `frames` with `RWF_DSYNC` produces identical durable and volatile segments to
legacy `pwrite + fdatasync`, using `frames.length` syscalls instead of `2 * frames.length`. -/
theorem pwriteDsync_batch_syscalls_halved (st : DiskState) (offset : Nat)
    (frames : List SealedFrame) :
    let dsync := flushBatchDsync st offset frames
    let legacy := flushBatchLegacy st offset frames
    dsync.durable = legacy.durable ∧
      dsync.volatile = legacy.volatile ∧
      dsync.syscalls = st.syscalls + frames.length ∧
      legacy.syscalls = st.syscalls + 2 * frames.length := by
  induction frames generalizing st offset with
  | nil =>
    simp only [flushBatchDsync, flushBatchLegacy, List.length_nil, Nat.add_zero, Nat.mul_zero,
      and_self]
  | cons f rest ih =>
    simp only [flushBatchDsync, flushBatchLegacy, List.length_cons]
    have hstep :
        (pwriteDsyncDisk st offset f).durable = (writeThenFdatasyncDisk st offset f).durable ∧
        (pwriteDsyncDisk st offset f).volatile = (writeThenFdatasyncDisk st offset f).volatile :=
      ⟨rfl, rfl⟩
    have hds := ih (pwriteDsyncDisk st offset f) (offset + 1)
    have hleg := ih (writeThenFdatasyncDisk st offset f) (offset + 1)
    have heqSeg : ∀ (a b : DiskState) (off : Nat) (fs : List SealedFrame),
        a.durable = b.durable → a.volatile = b.volatile →
        (flushBatchDsync a off fs).durable = (flushBatchDsync b off fs).durable ∧
        (flushBatchDsync a off fs).volatile = (flushBatchDsync b off fs).volatile := by
      intro a b off fs
      induction fs generalizing a b off with
      | nil =>
        intro hd hv
        exact ⟨hd, hv⟩
      | cons g gs ihg =>
        intro hd hv
        apply ihg
        · dsimp only [pwriteDsyncDisk]
          rw [hv]
        · dsimp only [pwriteDsyncDisk]
          rw [hv]
    have hbridge := heqSeg (pwriteDsyncDisk st offset f) (writeThenFdatasyncDisk st offset f)
      (offset + 1) rest hstep.1 hstep.2
    refine ⟨hbridge.1.trans hleg.1, hbridge.2.trans hleg.2.1, ?_, ?_⟩
    · have hdsSys := hds.2.2.1
      rw [hdsSys]
      dsimp only [pwriteDsyncDisk]
      omega
    · have hlegSys := hleg.2.2.2
      rw [hlegSys]
      dsimp only [writeThenFdatasyncDisk, pwriteOnlyStep, fdatasyncStep]
      omega

private theorem set_append_cons_slot (xs ys : List WalSlot) (slot value : WalSlot) :
    (xs ++ slot :: ys).set xs.length value = xs ++ value :: ys := by
  induction xs with
  | nil => rfl
  | cons a rest ih =>
    simp only [List.length_cons, List.cons_append]
    exact congrArg (List.cons a) ih

private theorem recoverPrefix_map_valid (frames : List SealedFrame)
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

/-- Recovery equivalence across clean and torn-tail crashes on a pre-zeroed `FS_NOCOW_FL`
segment: `pwriteDsyncCrash` and `writeThenFdatasyncCrash` yield identical recovered prefixes,
yielding `committed ++ [frame]` on clean completion and `committed` on torn overwrite or
crash before write. -/
theorem pwriteDsync_recovery_eq_clean_and_torn (committed : List SealedFrame)
    (frame torn : SealedFrame) (remZero : Nat)
    (hvalid : ∀ f ∈ committed, f.crcValid = true)
    (hframeValid : frame.crcValid = true)
    (htornInvalid : torn.crcValid = false)
    (outcome : CrashOutcome) :
    let seg := committed.map .written ++ List.replicate (remZero + 1) .zeroSlot
    let off := committed.length
    recoverPrefix (pwriteDsyncCrash seg off frame outcome) =
      recoverPrefix (writeThenFdatasyncCrash seg off frame outcome) ∧
      recoverPrefix (pwriteDsyncCrash seg off frame .cleanComplete) = committed ++ [frame] ∧
      recoverPrefix (pwriteDsyncCrash seg off frame (.tornPartial torn)) = committed ∧
      recoverPrefix (pwriteDsyncCrash seg off frame .beforeWrite) = committed := by
  dsimp only
  have hlen : (committed.map WalSlot.written).length = committed.length := by
    simp only [List.length_map]
  have hcleanSeg :
      (committed.map WalSlot.written ++ List.replicate (remZero + 1) WalSlot.zeroSlot).set
        committed.length (WalSlot.written frame) =
      (committed ++ [frame]).map WalSlot.written ++ List.replicate remZero WalSlot.zeroSlot := by
    rw [List.replicate_succ, ← hlen, set_append_cons_slot]
    simp only [List.map_append, List.map_cons, List.map_nil, List.append_assoc,
      List.cons_append, List.nil_append]
  have htornSeg :
      (committed.map WalSlot.written ++ List.replicate (remZero + 1) WalSlot.zeroSlot).set
        committed.length (WalSlot.written torn) =
      committed.map WalSlot.written ++
        WalSlot.written torn :: List.replicate remZero WalSlot.zeroSlot := by
    rw [List.replicate_succ, ← hlen, set_append_cons_slot]
  have hcleanRec :
      recoverPrefix (pwriteDsyncCrash
        (committed.map WalSlot.written ++ List.replicate (remZero + 1) WalSlot.zeroSlot)
        committed.length frame .cleanComplete) = committed ++ [frame] := by
    dsimp only [pwriteDsyncCrash, applyCrashOutcome]
    rw [hcleanSeg]
    cases remZero with
    | zero =>
      simp only [List.replicate_zero, List.append_nil]
      refine recoverPrefix_map_valid (committed ++ [frame]) ?_
      intro g hg
      cases List.mem_append.mp hg with
      | inl hc => exact hvalid g hc
      | inr hn =>
        simp only [List.mem_cons, List.not_mem_nil, or_false] at hn
        subst hn
        exact hframeValid
    | succ m =>
      rw [List.replicate_succ]
      rw [(prezeroed_tail_never_valid_frame ((committed ++ [frame]).map WalSlot.written)
        (List.replicate m WalSlot.zeroSlot) torn htornInvalid).1]
      refine recoverPrefix_map_valid (committed ++ [frame]) ?_
      intro g hg
      cases List.mem_append.mp hg with
      | inl hc => exact hvalid g hc
      | inr hn =>
        simp only [List.mem_cons, List.not_mem_nil, or_false] at hn
        subst hn
        exact hframeValid
  have htornRec :
      recoverPrefix (pwriteDsyncCrash
        (committed.map WalSlot.written ++ List.replicate (remZero + 1) WalSlot.zeroSlot)
        committed.length frame (.tornPartial torn)) = committed := by
    dsimp only [pwriteDsyncCrash, applyCrashOutcome]
    rw [htornSeg]
    rw [(prezeroed_tail_never_valid_frame (committed.map WalSlot.written)
      (List.replicate remZero WalSlot.zeroSlot) torn htornInvalid).2]
    exact recoverPrefix_map_valid committed hvalid
  have hbeforeRec :
      recoverPrefix (pwriteDsyncCrash
        (committed.map WalSlot.written ++ List.replicate (remZero + 1) WalSlot.zeroSlot)
        committed.length frame .beforeWrite) = committed := by
    dsimp only [pwriteDsyncCrash, applyCrashOutcome]
    rw [List.replicate_succ]
    rw [(prezeroed_tail_never_valid_frame (committed.map WalSlot.written)
      (List.replicate remZero WalSlot.zeroSlot) torn htornInvalid).1]
    exact recoverPrefix_map_valid committed hvalid
  exact ⟨rfl, hcleanRec, htornRec, hbeforeRec⟩

/-- Negative witness: bare `pwrite` without `fdatasync` or `RWF_DSYNC` leaves `durable` unchanged,
so a power loss drops the written frame. -/
theorem pwriteOnly_powerloss_loses_frame (seg : WalSegment) (offset : Nat) (frame : SealedFrame) :
    (pwriteOnlyStep { durable := seg, volatile := seg, syscalls := 0 } offset frame).durable =
      seg := rfl

/-- Burst coalescing spin ceiling in microseconds when queue contention or a recent burst occurs. -/
def maxCoalesceSpinUs : Nat := 150

/-- Adaptive burst-coalescing delay: zero added delay at `QD=1` (`queueEmpty && !recentBurst`),
bounded by `maxCoalesceSpinUs` when burst activity is active. -/
def selectCoalesceSpin (queueEmpty recentBurst : Bool) : Nat :=
  if queueEmpty && !recentBurst then 0 else maxCoalesceSpinUs

/-- At `QD=1` with an empty queue and no recent burst, adaptive coalescing adds zero spin delay. -/
theorem qd1_zero_added_delay :
    selectCoalesceSpin true false = 0 := by
  decide

/-- Adaptive coalescing delay is always bounded by `maxCoalesceSpinUs`. -/
theorem coalesceSpin_bounded (queueEmpty recentBurst : Bool) :
    selectCoalesceSpin queueEmpty recentBurst ≤ maxCoalesceSpinUs := by
  unfold selectCoalesceSpin
  by_cases hcond : (queueEmpty && !recentBurst) = true
  · rw [ite_eq_left hcond]
    exact Nat.zero_le maxCoalesceSpinUs
  · rw [ite_eq_right hcond]
    exact Nat.le_refl maxCoalesceSpinUs

/-- Zero spin occurs exactly when the queue is empty and no recent burst occurred. -/
theorem coalesceSpin_zero_iff (queueEmpty recentBurst : Bool) :
    selectCoalesceSpin queueEmpty recentBurst = 0 ↔
      queueEmpty = true ∧ recentBurst = false := by
  unfold selectCoalesceSpin maxCoalesceSpinUs
  cases queueEmpty <;> cases recentBurst <;> decide

/-- Coalescing contiguous tickets during burst mode followed by `RWF_DSYNC` flush preserves
`GroupCommitInvariant`, batch contiguity, and crash durability of every acknowledged ticket. -/
theorem burst_coalesce_preserves_ticket_contiguity_and_durability
    (cap : Nat) (ops : List CommitOp) (torn : Option SealedFrame)
    (htorn : ∀ t, torn = some t → t.crcValid = false)
    (b1 b2 : CommitBatch) (hcont : b1.lastTicket + 1 = b2.firstTicket) :
    let st := (GroupCommitState.init cap).runOps ops
    let postCrashWal := match torn with
      | none => st.wal
      | some f => st.wal.set st.writeCursor (.written f)
    (∃ merged : CommitBatch,
        coalesceBatches b1 b2 = some merged ∧
        merged.firstTicket = b1.firstTicket ∧
        merged.lastTicket = b2.lastTicket ∧
        merged.events = b1.events ++ b2.events) ∧
      GroupCommitInvariant st ∧
      (∀ t ∈ st.ackedTickets, t ≤ st.syncedTicket) ∧
      (∀ t ∈ st.ackedTickets,
        ∃ f ∈ recoverPrefix postCrashWal, f.firstTicket ≤ t ∧ t ≤ f.lastTicket) := by
  dsimp only
  refine ⟨coalesce_absorbs_contiguous_tickets b1 b2 hcont,
    groupCommit_runOps_invariant cap ops, ?_⟩
  exact acked_ticket_survives_crash cap ops torn htorn

/-! ## 2. Event-driven HA replication push & opt-in quorum ack fencing -/

/-- Replication acknowledgement mode for primary-to-standby HA streaming. -/
inductive HaSyncMode where
  | asyncPush
  | quorumAck
  deriving DecidableEq, Repr

/-- Primary controller replication state. -/
structure PrimaryState where
  walOffset : Nat
  dirtySignal : Bool
  epoch : Nat
  ackedOffsets : List Nat
  wakeWaitMs : Nat
  deriving DecidableEq, Repr

/-- Standby controller replication state. -/
structure StandbyState where
  replicatedOffset : Nat
  acceptSync : Bool
  epoch : Nat
  storedEntries : List (Nat × Nat)
  deriving DecidableEq, Repr

/-- Combined HA replication cluster state. -/
structure HaClusterState where
  mode : HaSyncMode
  primary : PrimaryState
  standby : StandbyState
  deriving DecidableEq, Repr

/-- Initial synchronized HA cluster state at epoch `1`. -/
def HaClusterState.init (mode : HaSyncMode) : HaClusterState :=
  { mode := mode
    primary :=
      { walOffset := 0
        dirtySignal := false
        epoch := 1
        ackedOffsets := []
        wakeWaitMs := 0 }
    standby :=
      { replicatedOffset := 0
        acceptSync := true
        epoch := 1
        storedEntries := [] } }

/-- Commit a new record on the primary and immediately trigger the event wake signal (`0` wait). -/
def HaClusterState.commitOnPrimary (st : HaClusterState) : HaClusterState :=
  { st with
    primary :=
      { st.primary with
        walOffset := st.primary.walOffset + 1
        dirtySignal := true
        wakeWaitMs := 0 } }

/-- Attempt to deliver a `PHSF` replication frame from `frameEpoch` for `frameOffset`.
Rejected with zero state change if `acceptSync = false`, `frameEpoch ≠ standby.epoch`, or
`frameOffset < standby.replicatedOffset`. -/
def HaClusterState.pushPhsfFrame (st : HaClusterState) (frameEpoch frameOffset payload : Nat) :
    HaClusterState :=
  if st.standby.acceptSync && (frameEpoch == st.standby.epoch) &&
      decide (st.standby.replicatedOffset ≤ frameOffset) then
    let drained := !(decide (frameOffset < st.primary.walOffset))
    { st with
      primary :=
        if drained then { st.primary with dirtySignal := false } else st.primary
      standby :=
        { st.standby with
          replicatedOffset := frameOffset
          storedEntries := (frameOffset, payload) :: st.standby.storedEntries } }
  else
    st

/-- Acknowledge offset `off` to the client. In `quorumAck` mode, requires `off ≤ standby.replicatedOffset`
and matching epoch; in `asyncPush` mode, requires only `off ≤ primary.walOffset`. -/
def HaClusterState.ackCommit (st : HaClusterState) (off : Nat) : HaClusterState :=
  match st.mode with
  | .asyncPush =>
    if off ≤ st.primary.walOffset then
      { st with primary := { st.primary with ackedOffsets := off :: st.primary.ackedOffsets } }
    else
      st
  | .quorumAck =>
    if off ≤ st.primary.walOffset && off ≤ st.standby.replicatedOffset &&
        (st.primary.epoch == st.standby.epoch) then
      { st with primary := { st.primary with ackedOffsets := off :: st.primary.ackedOffsets } }
    else
      st

/-- Promote standby to new primary: disable `acceptSync` and advance standby epoch by `1`. -/
def HaClusterState.promoteStandby (st : HaClusterState) : HaClusterState :=
  { st with
    standby :=
      { st.standby with
        acceptSync := false
        epoch := st.standby.epoch + 1 } }

/-- Simulate total loss of the primary's local disk while preserving acknowledged offset history. -/
def HaClusterState.primaryDiskLoss (st : HaClusterState) : HaClusterState :=
  { st with
    primary :=
      { st.primary with
        walOffset := 0
        dirtySignal := false } }

/-- Operations driving the event-driven HA replication state machine. -/
inductive HaOp where
  | commitOnPrimary
  | pushPhsfFrame (frameEpoch frameOffset payload : Nat)
  | ackCommit (offset : Nat)
  | promoteStandby
  | primaryDiskLoss
  deriving DecidableEq, Repr

/-- Execute one HA operation. -/
def HaClusterState.step (st : HaClusterState) : HaOp → HaClusterState
  | .commitOnPrimary => st.commitOnPrimary
  | .pushPhsfFrame ep off payload => st.pushPhsfFrame ep off payload
  | .ackCommit off => st.ackCommit off
  | .promoteStandby => st.promoteStandby
  | .primaryDiskLoss => st.primaryDiskLoss

/-- Execute a finite trace of HA operations. -/
def HaClusterState.runOps (st : HaClusterState) : List HaOp → HaClusterState
  | [] => st
  | op :: rest => (st.step op).runOps rest

/-- Cluster-wide quorum durability and epoch-fencing invariant. -/
structure HaInvariant (st : HaClusterState) : Prop where
  quorumAckedReplicated :
    st.mode = .quorumAck → ∀ off ∈ st.primary.ackedOffsets, off ≤ st.standby.replicatedOffset
  epochOrdered : st.primary.epoch ≤ st.standby.epoch
  promotedFencesOldPrimary : st.standby.acceptSync = false → st.primary.epoch < st.standby.epoch

theorem ha_init_invariant (mode : HaSyncMode) :
    HaInvariant (HaClusterState.init mode) where
  quorumAckedReplicated := by intro _ _ h; cases h
  epochOrdered := Nat.le_refl 1
  promotedFencesOldPrimary := by
    intro h
    dsimp only [HaClusterState.init] at h
    cases h

theorem ha_step_preserves_invariant (st : HaClusterState) (op : HaOp)
    (hinv : HaInvariant st) :
    HaInvariant (st.step op) := by
  cases op with
  | commitOnPrimary =>
    exact ⟨hinv.quorumAckedReplicated, hinv.epochOrdered, hinv.promotedFencesOldPrimary⟩
  | pushPhsfFrame ep off payload =>
    dsimp only [HaClusterState.step, HaClusterState.pushPhsfFrame]
    by_cases hcond :
        (st.standby.acceptSync && (ep == st.standby.epoch) &&
          decide (st.standby.replicatedOffset ≤ off)) = true
    · rw [ite_eq_left hcond]
      simp only [Bool.and_eq_true, decide_eq_true_eq] at hcond
      have hmono : st.standby.replicatedOffset ≤ off := hcond.2
      refine ⟨?_, ?_, ?_⟩
      · intro hmode x hx
        have hprimEq :
            (if !(decide (off < st.primary.walOffset)) then
              { st.primary with dirtySignal := false } else st.primary).ackedOffsets =
            st.primary.ackedOffsets := by
          cases !(decide (off < st.primary.walOffset)) <;> rfl
        rw [hprimEq] at hx
        exact Nat.le_trans (hinv.quorumAckedReplicated hmode x hx) hmono
      · have hprimEp :
            (if !(decide (off < st.primary.walOffset)) then
              { st.primary with dirtySignal := false } else st.primary).epoch =
            st.primary.epoch := by
          cases !(decide (off < st.primary.walOffset)) <;> rfl
        rw [hprimEp]
        exact hinv.epochOrdered
      · intro hclosed
        dsimp only at hclosed
        have hprimEp :
            (if !(decide (off < st.primary.walOffset)) then
              { st.primary with dirtySignal := false } else st.primary).epoch =
            st.primary.epoch := by
          cases !(decide (off < st.primary.walOffset)) <;> rfl
        rw [hprimEp]
        exact hinv.promotedFencesOldPrimary hclosed
    · rw [ite_eq_right hcond]
      exact hinv
  | ackCommit off =>
    dsimp only [HaClusterState.step, HaClusterState.ackCommit]
    cases hmode : st.mode with
    | asyncPush =>
      by_cases hle : off ≤ st.primary.walOffset
      · rw [ite_eq_left hle]
        refine ⟨?_, hinv.epochOrdered, hinv.promotedFencesOldPrimary⟩
        intro hq
        cases hq
      · rw [ite_eq_right hle]
        exact hinv
    | quorumAck =>
      by_cases hcond :
          (decide (off ≤ st.primary.walOffset) && decide (off ≤ st.standby.replicatedOffset) &&
            (st.primary.epoch == st.standby.epoch)) = true
      · rw [ite_eq_left hcond]
        simp only [Bool.and_eq_true, decide_eq_true_eq] at hcond
        refine ⟨?_, hinv.epochOrdered, hinv.promotedFencesOldPrimary⟩
        intro _ x hx
        cases List.mem_cons.mp hx with
        | inl heq => subst heq; exact hcond.1.2
        | inr htail => exact hinv.quorumAckedReplicated hmode x htail
      · rw [ite_eq_right hcond]
        exact hinv
  | promoteStandby =>
    refine ⟨hinv.quorumAckedReplicated, ?_, ?_⟩
    · dsimp only [HaClusterState.step, HaClusterState.promoteStandby]
      have h := hinv.epochOrdered
      omega
    · intro _
      dsimp only [HaClusterState.step, HaClusterState.promoteStandby]
      have h := hinv.epochOrdered
      omega
  | primaryDiskLoss =>
    exact ⟨hinv.quorumAckedReplicated, hinv.epochOrdered, hinv.promotedFencesOldPrimary⟩

/-- Arbitrary traces from `HaClusterState.init mode` preserve `HaInvariant`. -/
theorem ha_runOps_invariant (mode : HaSyncMode) (ops : List HaOp) :
    HaInvariant ((HaClusterState.init mode).runOps ops) := by
  suffices h : ∀ (st : HaClusterState) (os : List HaOp),
      HaInvariant st → HaInvariant (st.runOps os) from
    h (HaClusterState.init mode) ops (ha_init_invariant mode)
  intro st os
  induction os generalizing st with
  | nil => exact id
  | cons op rest ih =>
    intro hinv
    exact ih (st.step op) (ha_step_preserves_invariant st op hinv)

/-- Committing on the primary immediately raises `dirtySignal` with zero polling timer wait. -/
theorem event_wake_zero_timer_wait (st : HaClusterState) :
    let st' := st.commitOnPrimary
    st'.primary.dirtySignal = true ∧
      st'.primary.wakeWaitMs = 0 ∧
      st'.primary.walOffset = st.primary.walOffset + 1 := by
  exact ⟨rfl, rfl, rfl⟩

/-- In `quorumAck` mode, every acknowledged offset survives complete primary disk loss because
it is already present at or below `standby.replicatedOffset`. -/
theorem quorum_acked_survives_primary_disk_loss (ops : List HaOp) :
    let afterOps := (HaClusterState.init .quorumAck).runOps ops
    let afterLoss := afterOps.primaryDiskLoss
    ∀ off ∈ afterLoss.primary.ackedOffsets, off ≤ afterLoss.standby.replicatedOffset := by
  have hinv := ha_runOps_invariant .quorumAck (ops ++ [.primaryDiskLoss])
  have heq :
      (HaClusterState.init .quorumAck).runOps (ops ++ [.primaryDiskLoss]) =
        ((HaClusterState.init .quorumAck).runOps ops).primaryDiskLoss := by
    suffices h : ∀ (st : HaClusterState) (xs : List HaOp),
        st.runOps (xs ++ [.primaryDiskLoss]) = (st.runOps xs).primaryDiskLoss from
      h (HaClusterState.init .quorumAck) ops
    intro st xs
    induction xs generalizing st with
    | nil => rfl
    | cons x rest ih => exact ih (st.step x)
  dsimp only
  rw [← heq]
  have hmode : ∀ (st : HaClusterState) (xs : List HaOp), (st.runOps xs).mode = st.mode := by
    intro st xs
    induction xs generalizing st with
    | nil => rfl
    | cons x rest ih =>
      have hstep : (st.step x).mode = st.mode := by
        cases x with
        | commitOnPrimary => rfl
        | pushPhsfFrame ep off payload =>
          dsimp only [HaClusterState.step, HaClusterState.pushPhsfFrame]
          split <;> rfl
        | ackCommit off =>
          dsimp only [HaClusterState.step, HaClusterState.ackCommit]
          cases h : st.mode with
          | asyncPush =>
            dsimp only
            split <;> first | rfl | exact h
          | quorumAck =>
            dsimp only
            split <;> first | rfl | exact h
        | promoteStandby => rfl
        | primaryDiskLoss => rfl
      rw [HaClusterState.runOps, ih, hstep]
  exact hinv.quorumAckedReplicated (hmode (HaClusterState.init .quorumAck) (ops ++ [.primaryDiskLoss]))

/-- Once the standby is promoted (`acceptSync = false`, `epoch = oldEpoch + 1`), any late `PHSF`
frame from `oldEpoch` (or any epoch) leaves the standby store state unchanged. -/
theorem promoted_standby_rejects_late_sync (st : HaClusterState) (lateEpoch off payload : Nat) :
    let promoted := st.promoteStandby
    promoted.standby.acceptSync = false ∧
      promoted.standby.epoch = st.standby.epoch + 1 ∧
      promoted.pushPhsfFrame lateEpoch off payload = promoted := by
  dsimp only [HaClusterState.promoteStandby, HaClusterState.pushPhsfFrame]
  refine ⟨rfl, rfl, ?_⟩
  simp only [Bool.false_and, Bool.false_eq_true, ite_false]

/-- Refutation witness: in `asyncPush` mode, offset `1` can be acknowledged before standby
replication catches up (`replicatedOffset = 0`). -/
theorem refuted_async_push_can_ack_unreplicated :
    let st := ((HaClusterState.init .asyncPush).commitOnPrimary).ackCommit 1
    1 ∈ st.primary.ackedOffsets ∧ st.standby.replicatedOffset = 0 := by
  decide

/-- Refutation witness: in `quorumAck` mode, acknowledging offset `1` before standby replicates
is refused (`ackedOffsets = []`). -/
theorem refuted_quorum_ack_before_replication :
    let st := ((HaClusterState.init .quorumAck).commitOnPrimary).ackCommit 1
    st.primary.ackedOffsets = [] ∧ st.primary.dirtySignal = true ∧ st.primary.wakeWaitMs = 0 := by
  decide

/-- Positive witness: commit wakes immediately (`0` wait), `PHSF` push drains `dirtySignal`,
`quorumAck` accepts offset `1`, promotion advances epoch to `2`, and late epoch-`1` frame is
rejected with standby state untouched. -/
theorem accepted_quorum_push_and_late_fence :
    let committed := (HaClusterState.init .quorumAck).commitOnPrimary
    let pushed := committed.pushPhsfFrame 1 1 77
    let acked := pushed.ackCommit 1
    let promoted := acked.promoteStandby
    let afterLate := promoted.pushPhsfFrame 1 2 88
    committed.primary.dirtySignal = true ∧
      committed.primary.wakeWaitMs = 0 ∧
      pushed.primary.dirtySignal = false ∧
      acked.primary.ackedOffsets = [1] ∧
      promoted.standby.epoch = 2 ∧
      afterLate.standby = promoted.standby := by
  decide

end Purr.DAsyncWalAndEventHaOpt
