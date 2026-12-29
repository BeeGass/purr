/-!
# Minimum disruption for a finite feasibility table

A bit represents a running job that policy permits us to stop. The scheduler's
placement trial is an arbitrary predicate. It need not be monotone. We prove
minimum cardinality over the complete table of feasible masks and compare the
executable function against the small-set path of the Rust scheduler.
-/

namespace Purr.Preemption

def count (width mask : Nat) : Nat :=
  ((List.range width).filter fun i => mask.testBit i).length

/-- A tie keeps the earlier candidate. The input masks are in increasing order. -/
def choose (cost : Nat → Nat) : List Nat → Option Nat
  | [] => none
  | x :: xs =>
    match choose cost xs with
    | none => some x
    | some y => some (if cost x ≤ cost y then x else y)

theorem none_iff (cost : Nat → Nat) (xs : List Nat) :
    choose cost xs = none ↔ xs = [] := by
  cases xs with
  | nil => simp [choose]
  | cons x xs =>
    cases e : choose cost xs <;> simp [choose, e]

theorem optimal (cost : Nat → Nat) {xs : List Nat} {winner : Nat}
    (h : choose cost xs = some winner) :
    winner ∈ xs ∧ ∀ z ∈ xs, cost winner ≤ cost z := by
  induction xs generalizing winner with
  | nil => simp [choose] at h
  | cons x xs ih =>
    cases e : choose cost xs with
    | none =>
      have empty := (none_iff cost xs).mp e
      subst xs
      simp [choose] at h
      subst winner
      simp
    | some y =>
      obtain ⟨inTail, cheapest⟩ := ih e
      by_cases earlier : cost x ≤ cost y
      · simp [choose, e, earlier] at h
        subst winner
        refine ⟨List.mem_cons_self, ?_⟩
        intro z hz
        rcases List.mem_cons.mp hz with rfl | tail
        · exact Nat.le_refl _
        · exact Nat.le_trans earlier (cheapest z tail)
      · simp [choose, e, earlier] at h
        subst winner
        refine ⟨List.mem_cons_of_mem _ inTail, ?_⟩
        intro z hz
        rcases List.mem_cons.mp hz with rfl | tail
        · exact Nat.le_of_lt (Nat.lt_of_not_ge earlier)
        · exact cheapest z tail

def plan (width : Nat) (fits : Nat → Bool) : Option Nat :=
  choose (count width) ((List.range (2 ^ width)).filter fits)

theorem minimum {width winner : Nat} {fits : Nat → Bool}
    (h : plan width fits = some winner) :
    winner < 2 ^ width ∧ fits winner = true ∧
    ∀ z, z < 2 ^ width → fits z = true → count width winner ≤ count width z := by
  obtain ⟨member, best⟩ := optimal (count width) h
  obtain ⟨bound, ok⟩ := List.mem_filter.mp member
  refine ⟨List.mem_range.mp bound, ok, ?_⟩
  intro z boundZ fitsZ
  exact best z (List.mem_filter.mpr ⟨List.mem_range.mpr boundZ, fitsZ⟩)

theorem no_plan {width : Nat} {fits : Nat → Bool} :
    plan width fits = none ↔ ∀ z, z < 2 ^ width → fits z = false := by
  rw [plan, none_iff]
  constructor
  · intro empty z bound
    cases hz : fits z with
    | false => rfl
    | true =>
      have member : z ∈ (List.range (2 ^ width)).filter fits :=
        List.mem_filter.mpr ⟨List.mem_range.mpr bound, hz⟩
      rw [empty] at member
      contradiction
  · intro h
    apply List.eq_nil_iff_forall_not_mem.mpr
    intro z member
    obtain ⟨bound, yes⟩ := List.mem_filter.mp member
    rw [h z (List.mem_range.mp bound)] at yes
    contradiction

/-!
## CPU-only suspension, sticky admin pin, and gang barrier fairness

Preemption or gang suspension releases only CPU cores while keeping memory and
devices held. GPU/device jobs, ending jobs, checkpoint-yield jobs, reservations,
services, groups, and guests are never suspended. Legacy suspended records with
no stored cause default to `admin` and never auto-resume.
-/

/-- Why a job is currently suspended. -/
inductive SuspendCause where
  | admin
  | preempt
  | adminWhileReleased
  deriving DecidableEq, Repr

/-- Effective suspension cause; legacy records with `suspended = true` and
`cause = none` default to `SuspendCause.admin`. -/
def effectiveCause (suspended : Bool) (cause : Option SuspendCause) : Option SuspendCause :=
  match suspended, cause with
  | false, _ => none
  | true, some c => some c
  | true, none => some .admin

/-- Whether a suspension cause currently releases the job's CPU cores. -/
def coresReleased : Option SuspendCause → Bool
  | some .preempt => true
  | some .adminWhileReleased => true
  | _ => false

/-- Per-node static resource capacities. -/
structure NodeCap where
  cpuCap : Nat
  memCap : Nat
  gpuCap : Nat
  deriving DecidableEq, Repr

/-- Per-job grant and suspension state on a node. -/
structure JobSlot where
  cpus : Nat
  mem : Nat
  gpus : Nat
  suspended : Bool
  cause : Option SuspendCause
  deriving DecidableEq, Repr

/-- Active CPU consumption of a job (zero while its cores are released). -/
def activeCpus (j : JobSlot) : Nat :=
  if coresReleased (effectiveCause j.suspended j.cause) then 0 else j.cpus

/-- Active memory consumption of a job (always held until exit). -/
def activeMem (j : JobSlot) : Nat := j.mem

/-- Active GPU consumption of a job (always held until exit). -/
def activeGpus (j : JobSlot) : Nat := j.gpus

/-- Node free counters and count of CPU-released suspended owners. -/
structure NodeState where
  cap : NodeCap
  freeCpu : Nat
  freeMem : Nat
  freeGpu : Nat
  releasedOwners : Nat
  deriving DecidableEq, Repr

/-- Conservation invariant linking free counters to aggregate held resources. -/
def Conserves (s : NodeState) (cpuHeld memHeld gpuHeld releasedHeld : Nat) : Prop :=
  s.freeCpu + cpuHeld = s.cap.cpuCap ∧
  s.freeMem + memHeld = s.cap.memCap ∧
  s.freeGpu + gpuHeld = s.cap.gpuCap ∧
  s.releasedOwners = releasedHeld

/-- Eligibility predicate for CPU-only preemption or gang suspension. -/
def canSuspend (j : JobSlot) (ending saveAndYield reservation service group guest : Bool) : Bool :=
  !j.suspended &&
  !ending &&
  !saveAndYield &&
  !reservation &&
  !service &&
  !group &&
  !guest &&
  decide (j.gpus = 0)

/-- Transition a running CPU-only job to `preempt` suspension, releasing CPUs only. -/
def suspendPreempt (s : NodeState) (j : JobSlot) : NodeState × JobSlot :=
  if j.gpus = 0 ∧ !j.suspended then
    ( { s with
          freeCpu := s.freeCpu + j.cpus
          releasedOwners := s.releasedOwners + 1 },
      { j with suspended := true, cause := some .preempt } )
  else
    (s, j)

/-- Admin suspension keeps all held resources; pinning a `preempt`-suspended job
moves it to `adminWhileReleased` without altering free counters. -/
def suspendAdmin (s : NodeState) (j : JobSlot) : NodeState × JobSlot :=
  if !j.suspended then
    (s, { j with suspended := true, cause := some .admin })
  else if effectiveCause j.suspended j.cause = some .preempt then
    (s, { j with cause := some .adminWhileReleased })
  else
    (s, j)

/-- Admit a new job if free resources suffice and exclusive requests avoid nodes
hosting CPU-released owners. -/
def startJob (s : NodeState) (reqCpu reqMem reqGpu : Nat) (exclusive : Bool) : Option NodeState :=
  if reqCpu ≤ s.freeCpu ∧ reqMem ≤ s.freeMem ∧ reqGpu ≤ s.freeGpu ∧
     (!exclusive ∨ s.releasedOwners = 0) then
    some { s with
      freeCpu := s.freeCpu - reqCpu
      freeMem := s.freeMem - reqMem
      freeGpu := s.freeGpu - reqGpu }
  else
    none

/-- Exit a job holding resources on a node without double-freeing released CPUs. -/
def exitJob (s : NodeState) (j : JobSlot) : NodeState :=
  let cpuBack := activeCpus j
  let relDec := if coresReleased (effectiveCause j.suspended j.cause) then 1 else 0
  { s with
    freeCpu := s.freeCpu + cpuBack
    freeMem := s.freeMem + j.mem
    freeGpu := s.freeGpu + j.gpus
    releasedOwners := s.releasedOwners - relDec }

/-- Resume a `preempt`-suspended job when all of its original CPUs are free. -/
def resumePreempt (s : NodeState) (j : JobSlot) : Option (NodeState × JobSlot) :=
  if effectiveCause j.suspended j.cause = some .preempt ∧ j.cpus ≤ s.freeCpu then
    some ( { s with
              freeCpu := s.freeCpu - j.cpus
              releasedOwners := s.releasedOwners - 1 },
           { j with suspended := false, cause := none } )
  else
    none

/-- Whether automatic resume is allowed for a job slot. -/
def mayAutoResume (j : JobSlot) : Bool :=
  effectiveCause j.suspended j.cause == some .preempt

/-- Disjointness between a resuming job's original core mask and other active cores. -/
def coresDisjoint (orig other : Nat → Bool) : Prop :=
  ∀ c, orig c = true → other c = false

theorem suspend_preempt_preserves_mem_gpu (s : NodeState) (j : JobSlot)
    (hGpu : j.gpus = 0) (hRun : j.suspended = false) :
    let (s', j') := suspendPreempt s j
    s'.freeMem = s.freeMem ∧
    s'.freeGpu = s.freeGpu ∧
    s'.freeCpu = s.freeCpu + j.cpus ∧
    s'.releasedOwners = s.releasedOwners + 1 ∧
    j'.suspended = true ∧
    j'.cause = some .preempt ∧
    activeMem j' = activeMem j ∧
    activeGpus j' = activeGpus j := by
  simp [suspendPreempt, hGpu, hRun, activeMem, activeGpus]

theorem suspend_admin_preserves_all (s : NodeState) (j : JobSlot) :
    let (s', j') := suspendAdmin s j
    s' = s ∧
    j'.cpus = j.cpus ∧
    j'.mem = j.mem ∧
    j'.gpus = j.gpus ∧
    (j.suspended = false →
      j'.suspended = true ∧ j'.cause = some .admin ∧ activeCpus j' = j.cpus) ∧
    (effectiveCause j.suspended j.cause = some .preempt →
      j'.suspended = j.suspended ∧ j'.cause = some .adminWhileReleased ∧ activeCpus j' = 0) := by
  unfold suspendAdmin
  by_cases hRun : j.suspended = false
  · simp [hRun, effectiveCause, coresReleased, activeCpus]
  · have hTrue : j.suspended = true := by
      cases h : j.suspended <;> simp_all
    cases hC : j.cause with
    | none =>
      simp [hTrue, hC, effectiveCause]
    | some c =>
      cases c <;> simp [hTrue, hC, effectiveCause, coresReleased, activeCpus]

theorem start_after_preempt_suspend_preserves_cap
    (s s2 : NodeState) (j : JobSlot)
    (cpuHeld memHeld gpuHeld relHeld reqCpu reqMem reqGpu : Nat) (exclusive : Bool)
    (hConv : Conserves s cpuHeld memHeld gpuHeld relHeld)
    (hGpu : j.gpus = 0) (hRun : j.suspended = false) (hCpuLe : j.cpus ≤ cpuHeld)
    (hStart : startJob (suspendPreempt s j).1 reqCpu reqMem reqGpu exclusive = some s2) :
    Conserves s2 (cpuHeld - j.cpus + reqCpu) (memHeld + reqMem) (gpuHeld + reqGpu) (relHeld + 1) ∧
    cpuHeld - j.cpus + reqCpu ≤ s.cap.cpuCap ∧
    memHeld + reqMem ≤ s.cap.memCap ∧
    gpuHeld + reqGpu ≤ s.cap.gpuCap ∧
    exclusive = false := by
  rcases hConv with ⟨hC, hM, hG, hR⟩
  have hPre : (suspendPreempt s j).1 =
      { s with freeCpu := s.freeCpu + j.cpus, releasedOwners := s.releasedOwners + 1 } := by
    simp [suspendPreempt, hGpu, hRun]
  rw [hPre] at hStart
  unfold startJob at hStart
  split at hStart
  · rename_i hCond
    injection hStart with hEq
    subst hEq
    rcases hCond with ⟨hRC, hRM, hRG, hEx⟩
    have hNotEx : exclusive = false := by
      rcases hEx with hF | hZero
      · cases exclusive <;> simp_all
      · dsimp at hZero; omega
    refine ⟨⟨?_, ?_, ?_, ?_⟩, ?_, ?_, ?_, hNotEx⟩ <;> dsimp only at * <;> omega
  · contradiction

theorem exit_preempt_suspended_no_double_free
    (s : NodeState) (j : JobSlot) (cpuHeld memHeld gpuHeld relHeld : Nat)
    (hConv : Conserves s cpuHeld memHeld gpuHeld relHeld)
    (hPreempt : effectiveCause j.suspended j.cause = some .preempt)
    (hMemLe : j.mem ≤ memHeld) (hGpuLe : j.gpus ≤ gpuHeld) (hRelPos : 1 ≤ relHeld) :
    let s' := exitJob s j
    s'.freeCpu = s.freeCpu ∧
    s'.freeMem = s.freeMem + j.mem ∧
    s'.freeGpu = s.freeGpu + j.gpus ∧
    s'.releasedOwners = s.releasedOwners - 1 ∧
    Conserves s' cpuHeld (memHeld - j.mem) (gpuHeld - j.gpus) (relHeld - 1) := by
  rcases hConv with ⟨hC, hM, hG, hR⟩
  simp [exitJob, activeCpus, hPreempt, coresReleased]
  exact ⟨by dsimp only; omega, by dsimp only; omega, by dsimp only; omega, by dsimp only; omega⟩

theorem resume_preempt_preserves_disjoint
    (s s' : NodeState) (j j' : JobSlot)
    (cpuHeld memHeld gpuHeld relHeld : Nat)
    (orig freeMask otherMask : Nat → Bool)
    (hConv : Conserves s cpuHeld memHeld gpuHeld relHeld)
    (hMask : ∀ c, freeMask c = true → otherMask c = false)
    (hAllFree : ∀ c, orig c = true → freeMask c = true)
    (hResume : resumePreempt s j = some (s', j')) :
    Conserves s' (cpuHeld + j.cpus) memHeld gpuHeld (relHeld - 1) ∧
    j'.suspended = false ∧
    j'.cause = none ∧
    coresDisjoint orig otherMask := by
  rcases hConv with ⟨hC, hM, hG, hR⟩
  unfold resumePreempt at hResume
  split at hResume
  · rename_i hCond
    injection hResume with hPair
    have hS : s' = { s with freeCpu := s.freeCpu - j.cpus, releasedOwners := s.releasedOwners - 1 } :=
      congrArg Prod.fst hPair.symm
    have hJ : j' = { j with suspended := false, cause := none } :=
      congrArg Prod.snd hPair.symm
    subst hS hJ
    refine ⟨⟨?_, ?_, ?_, ?_⟩, rfl, rfl, ?_⟩
    · dsimp; omega
    · dsimp; omega
    · dsimp; omega
    · dsimp; omega
    · intro c hc; exact hMask c (hAllFree c hc)
  · contradiction

theorem suspend_cannot_satisfy_gpu_or_mem_shortage
    (s : NodeState) (j : JobSlot) (reqCpu reqMem reqGpu : Nat) (exclusive : Bool)
    (hShort : s.freeMem < reqMem ∨ s.freeGpu < reqGpu) :
    startJob (suspendPreempt s j).1 reqCpu reqMem reqGpu exclusive = none := by
  unfold suspendPreempt startJob
  split
  · split
    · rename_i hCond
      rcases hShort with hM | hG <;> dsimp at hCond <;> omega
    · rfl
  · split
    · rename_i hCond
      rcases hShort with hM | hG <;> dsimp only at hCond <;> omega
    · rfl

theorem gpu_stays_non_suspendable (s : NodeState) (j : JobSlot)
    (ending saveAndYield reservation service group guest : Bool)
    (hGpu : j.gpus > 0) :
    canSuspend j ending saveAndYield reservation service group guest = false ∧
    suspendPreempt s j = (s, j) := by
  have hNe : j.gpus ≠ 0 := by omega
  constructor
  · unfold canSuspend
    simp [hNe]
  · unfold suspendPreempt
    simp [hNe]

theorem admin_never_auto_resumes (s : NodeState) (j : JobSlot)
    (hAdmin : j.cause = some .admin ∨ j.cause = some .adminWhileReleased ∨ j.cause = none) :
    mayAutoResume j = false ∧ resumePreempt s j = none := by
  cases hS : j.suspended <;> rcases hAdmin with h | h | h <;>
    simp [mayAutoResume, resumePreempt, effectiveCause, hS, h]

theorem legacy_suspend_is_admin (cpus mem gpus : Nat) :
    effectiveCause true none = some .admin ∧
    coresReleased (effectiveCause true none) = false ∧
    mayAutoResume { cpus := cpus, mem := mem, gpus := gpus, suspended := true, cause := none } = false := by
  simp [effectiveCause, coresReleased, mayAutoResume]

/-- Abstract gang-barrier state for the oldest-waiting `(suspended, id)` target. -/
structure GangState where
  ahead : Nat
  rem : Nat
  sliceLen : Nat
  resumed : Bool
  deriving DecidableEq, Repr

/-- Remaining ticks until the oldest-waiting target resumes. -/
def GangState.bound (g : GangState) : Nat :=
  if g.resumed then 0 else g.ahead * g.sliceLen + g.rem

/-- One tick of gang barrier rotation. -/
def gangStep (g : GangState) : GangState :=
  if g.resumed then g
  else if g.rem > 1 then { g with rem := g.rem - 1 }
  else if g.ahead > 0 then { g with ahead := g.ahead - 1, rem := g.sliceLen }
  else { g with rem := 0, resumed := true }

/-- Iterate `gangStep` for `n` ticks. -/
def gangRun : Nat → GangState → GangState
  | 0, g => g
  | n + 1, g => gangRun n (gangStep g)

theorem gangStep_measure (g : GangState) (hSlice : 0 < g.sliceLen)
    (hNot : g.resumed = false) (hPos : 0 < g.rem) :
    (gangStep g).bound = g.bound - 1 ∧
    ((gangStep g).resumed = true ∨ 0 < (gangStep g).rem) := by
  unfold gangStep GangState.bound
  by_cases h1 : g.rem > 1
  · simp [h1, hNot]
    omega
  · by_cases h2 : g.ahead > 0
    · simp [h1, h2, hNot]
      have hEq : (g.ahead - 1) * g.sliceLen + g.sliceLen = g.ahead * g.sliceLen := by
        cases ha : g.ahead with
        | zero => omega
        | succ k => simp [Nat.succ_mul]
      constructor
      · omega
      · exact hSlice
    · have ha0 : g.ahead = 0 := by omega
      simp [h1, hNot, ha0]
      omega

theorem gangRun_stays_resumed : ∀ (n : Nat) (g : GangState),
    g.resumed = true → (gangRun n g).resumed = true
  | 0, _, h => h
  | n + 1, g, h => by
    simp only [gangRun, gangStep, h, ↓reduceIte]
    exact gangRun_stays_resumed n g h

theorem gang_bounded_wait (g : GangState)
    (hSlice : 0 < g.sliceLen) (hRemPos : 0 < g.rem) (hRemLe : g.rem ≤ g.sliceLen) :
    ∃ t, t ≤ (g.ahead + 1) * g.sliceLen ∧ (gangRun t g).resumed = true := by
  have hExact : ∀ (k : Nat) (st : GangState),
      st.sliceLen = g.sliceLen →
      (st.resumed = true ∨ 0 < st.rem) →
      st.bound ≤ k →
      (gangRun k st).resumed = true := by
    intro k
    induction k with
    | zero =>
      intro st _ hValid hBound
      cases hRes : st.resumed with
      | true => exact hRes
      | false =>
        unfold GangState.bound at hBound
        simp [hRes] at hBound
        rcases hValid with hTrue | hPos
        · simp [hRes] at hTrue
        · omega
    | succ k ih =>
      intro st hSl hValid hBound
      cases hRes : st.resumed with
      | true =>
        exact gangRun_stays_resumed (k + 1) st hRes
      | false =>
        have hPos : 0 < st.rem := by
          rcases hValid with hTrue | hPos
          · simp [hRes] at hTrue
          · exact hPos
        have hStep := gangStep_measure st (hSl ▸ hSlice) hRes hPos
        have hStepSl : (gangStep st).sliceLen = g.sliceLen := by
          unfold gangStep
          by_cases h1 : st.rem > 1
          · simp [h1, hRes, hSl]
          · by_cases h2 : st.ahead > 0
            · simp [h1, h2, hRes, hSl]
            · simp [h1, h2, hRes, hSl]
        have hNextBound : (gangStep st).bound ≤ k := by omega
        exact ih (gangStep st) hStepSl hStep.2 hNextBound
  refine ⟨g.bound, ?_, hExact g.bound g rfl (Or.inr hRemPos) (Nat.le_refl _)⟩
  cases hRes : g.resumed with
  | true =>
    simp [GangState.bound, hRes]
  | false =>
    simp [GangState.bound, hRes, Nat.succ_mul]
    omega

end Purr.Preemption
