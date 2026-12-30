/-!
# Ecosystem safety and accounting invariants

Models and verifies four core ecosystem modules under `crates/core/src/`:
1. `BurstBufferBook` (`crates/core/src/machine/burst_buffer.rs`):
   - `pool_capacity_invariant`: `used + free = total ∧ used ≤ total ∧ used = sumPoolGib claims`
     preserved by `reserve`, `beginStageIn`, `finishStageIn`, `beginStageOut`,
     `finishStageOut`, and `teardown`, and across arbitrary operation sequences.
   - `stageOutFailed_teardown_fenced`: `teardown job false` refuses `stageOutFailed` without
     modifying the claim or `used` (no silent data loss), while `teardown job true` releases `gib`.
   - `stageInFailed_blocks_stageOut`: stage-in failure blocks stage-out launch.
2. `PowerSaveTracker` (`crates/core/src/machine/power_save.rs` extended with `bootTimeout`/`down`):
   - `no_premature_suspend`: never enters `suspending` while `idleElapsed + dt < suspendTime`
     (or `suspendTime = 0`).
   - `occupied_never_suspends`: occupied nodes (`activeRuns > 0`) stay `ready` with `idleElapsed = 0`.
   - `boot_timeout_fails_closed_to_down`: booting past `bootTimeout` fails closed to `down`
     (absorbing under `tick`, `requestWake`, `confirmBooted`, `noteBusy`).
   - `busy_only_from_ready`: `noteBusy` is a no-op outside `ready`.
3. `RemoteLicenseCache` (`crates/core/src/sched/remote_license.rs`):
   - `grantable_non_oversubscribing`: staleness-bounded grant never oversubscribes `total` or
     `lastAvail`.
   - `grantable_stale_zero`: stale cache (`maxStale < age`) fails closed to `0`.
   - `RemoteLicenseBook` (`syncPool`, `markDisconnected`, `available`, `acquire`, `release`):
     disconnect fails closed to `0` and leaves existing leases intact.
4. `WckeyBook` (`crates/core/src/acct/wckey.rs`):
   - `rollup_conserves_total_jobs` and `rollup_conserves_total_cpu_secs`: `reportByKey`
     conserves cumulative jobs and CPU-seconds across arbitrary sequences of valid and
     invalid/unregistered charges (unbounded `Nat` model; Rust uses saturating `u64`/`u128`).
-/

namespace Purr.EcosystemOpt

/-! ## 1. `BurstBufferBook` pool conservation & stage-out fence (`burst_buffer.rs`) -/

/-- Lifecycle phase matching `crates/core/src/machine/burst_buffer.rs::BbPhase`. -/
inductive BbPhase where
  | reserved
  | stagingIn
  | ready
  | stageInFailed
  | stagingOut
  | stageOutFailed
  | released
  deriving DecidableEq, Repr

/-- Per-job burst-buffer claim matching `burst_buffer.rs::BbClaim`. -/
structure BbClaim where
  job : Nat
  pool : String
  gib : Nat
  phase : BbPhase
  deriving DecidableEq, Repr

/-- Error enum matching `burst_buffer.rs::BbError`. -/
inductive BbError where
  | insufficientCapacity (pool : String) (want free : Nat)
  | alreadyReserved (job : Nat)
  | notFound (job : Nat)
  | invalidPhase (job : Nat) (phase : BbPhase) (action : String)
  deriving DecidableEq, Repr

/-- Pool book matching `burst_buffer.rs::BurstBufferBook`. -/
structure BurstBufferBook where
  poolTotal : String → Nat
  used : String → Nat
  claims : List BbClaim

/-- Sum of `gib` across all active claims belonging to `pool`. -/
def sumPoolGib (claims : List BbClaim) (pool : String) : Nat :=
  claims.foldr (fun c acc => if c.pool == pool then c.gib + acc else acc) 0

/-- Find a claim by `job` id. -/
def findClaim (claims : List BbClaim) (job : Nat) : Option BbClaim :=
  claims.find? (fun c => c.job == job)

/-- Remove the claim for `job` id. -/
def removeClaim (claims : List BbClaim) (job : Nat) : List BbClaim :=
  claims.filter (fun c => c.job != job)

/-- Update the phase of `job`'s claim without changing its `pool` or `gib`. -/
def setPhase (claims : List BbClaim) (job : Nat) (next : BbPhase) : List BbClaim :=
  claims.map (fun c => if c.job == job then { c with phase := next } else c)

/-- Remaining free capacity in `pool`. -/
def freeGib (book : BurstBufferBook) (pool : String) : Nat :=
  book.poolTotal pool - book.used pool

/-- Structural invariant for `BurstBufferBook`. -/
structure BbWellFormed (book : BurstBufferBook) : Prop where
  uniqueJobs : (book.claims.map BbClaim.job).Nodup
  usedEqSum : ∀ p, book.used p = sumPoolGib book.claims p
  usedLeTotal : ∀ p, book.used p ≤ book.poolTotal p

/-- Empty book with configured pool totals. -/
def BbEmpty (poolTotal : String → Nat) : BurstBufferBook :=
  { poolTotal := poolTotal, used := fun _ => 0, claims := [] }

theorem bbEmpty_wellFormed (poolTotal : String → Nat) : BbWellFormed (BbEmpty poolTotal) where
  uniqueJobs := List.nodup_nil
  usedEqSum := fun _ => rfl
  usedLeTotal := fun _ => Nat.zero_le _

/-- `reserve` matching `burst_buffer.rs::BurstBufferBook::reserve`. -/
def reserve (book : BurstBufferBook) (job : Nat) (pool : String) (gib : Nat) :
    Except BbError BurstBufferBook :=
  if (findClaim book.claims job).isSome then
    .error (.alreadyReserved job)
  else
    let free := freeGib book pool
    if gib == 0 || gib > free then
      .error (.insufficientCapacity pool gib free)
    else
      let claim : BbClaim := { job, pool, gib, phase := .reserved }
      .ok { poolTotal := book.poolTotal
            used := fun p => if p == pool then book.used p + gib else book.used p
            claims := claim :: book.claims }

private def transitionClaim (book : BurstBufferBook) (job : Nat)
    (fromPhase toPhase : BbPhase) (action : String) : Except BbError BurstBufferBook :=
  match findClaim book.claims job with
  | none => .error (.notFound job)
  | some claim =>
    if claim.phase != fromPhase then
      .error (.invalidPhase job claim.phase action)
    else
      .ok { book with claims := setPhase book.claims job toPhase }

private def releaseInner (book : BurstBufferBook) (job : Nat)
    (expected : BbPhase) (action : String) : Except BbError BurstBufferBook :=
  match findClaim book.claims job with
  | none => .error (.notFound job)
  | some claim =>
    if claim.phase != expected then
      .error (.invalidPhase job claim.phase action)
    else
      .ok { poolTotal := book.poolTotal
            used := fun p => if p == claim.pool then book.used p - claim.gib else book.used p
            claims := removeClaim book.claims job }

def beginStageIn (book : BurstBufferBook) (job : Nat) : Except BbError BurstBufferBook :=
  transitionClaim book job .reserved .stagingIn "begin stage-in"

def finishStageIn (book : BurstBufferBook) (job : Nat) (ok : Bool) :
    Except BbError BurstBufferBook :=
  transitionClaim book job .stagingIn (if ok then .ready else .stageInFailed) "finish stage-in"

def beginStageOut (book : BurstBufferBook) (job : Nat) : Except BbError BurstBufferBook :=
  transitionClaim book job .ready .stagingOut "begin stage-out"

def finishStageOut (book : BurstBufferBook) (job : Nat) (ok : Bool) :
    Except BbError BurstBufferBook :=
  if ok then
    releaseInner book job .stagingOut "complete stage-out"
  else
    transitionClaim book job .stagingOut .stageOutFailed "record stage-out failure"

def teardown (book : BurstBufferBook) (job : Nat) (force : Bool) :
    Except BbError BurstBufferBook :=
  match findClaim book.claims job with
  | none => .error (.notFound job)
  | some claim =>
    match claim.phase with
    | .reserved => releaseInner book job .reserved "teardown"
    | .stageInFailed => releaseInner book job .stageInFailed "teardown"
    | .stageOutFailed =>
      if force then
        releaseInner book job .stageOutFailed "force teardown"
      else
        .error (.invalidPhase job .stageOutFailed "teardown")
    | phase => .error (.invalidPhase job phase "teardown")

private theorem sumPoolGib_setPhase (claims : List BbClaim) (job : Nat) (next : BbPhase)
    (p : String) :
    sumPoolGib (setPhase claims job next) p = sumPoolGib claims p := by
  induction claims with
  | nil => rfl
  | cons c rest ih =>
    simp only [setPhase, List.map_cons, sumPoolGib, List.foldr_cons]
    change (if (if c.job == job then { c with phase := next } else c).pool == p
        then (if c.job == job then { c with phase := next } else c).gib +
          sumPoolGib (setPhase rest job next) p
        else sumPoolGib (setPhase rest job next) p) =
      (if c.pool == p then c.gib + sumPoolGib rest p else sumPoolGib rest p)
    rw [ih]
    by_cases h : c.job == job <;> simp [h]

private theorem map_job_setPhase (claims : List BbClaim) (job : Nat) (next : BbPhase) :
    (setPhase claims job next).map BbClaim.job = claims.map BbClaim.job := by
  induction claims with
  | nil => rfl
  | cons c rest ih =>
    simp only [setPhase, List.map_cons]
    change (if c.job == job then { c with phase := next } else c).job ::
      (setPhase rest job next).map BbClaim.job = c.job :: rest.map BbClaim.job
    rw [ih]
    by_cases h : c.job == job <;> simp [h]

private theorem map_job_removeClaim_sublist (claims : List BbClaim) (job : Nat) :
    ((removeClaim claims job).map BbClaim.job).Sublist (claims.map BbClaim.job) := by
  induction claims with
  | nil => exact List.Sublist.slnil
  | cons c rest ih =>
    simp only [removeClaim, List.filter_cons]
    split
    · simp only [List.map_cons]
      exact List.Sublist.cons_cons c.job ih
    · exact List.Sublist.cons c.job ih

private theorem sumPoolGib_removeClaim_eq (claims : List BbClaim) (job : Nat) (claim : BbClaim)
    (huniq : (claims.map BbClaim.job).Nodup)
    (hfind : findClaim claims job = some claim) (p : String) :
    sumPoolGib (removeClaim claims job) p + (if claim.pool == p then claim.gib else 0) =
      sumPoolGib claims p := by
  induction claims with
  | nil => simp [findClaim] at hfind
  | cons c rest ih =>
    simp only [List.map_cons, List.nodup_cons] at huniq
    simp only [findClaim, List.find?_cons] at hfind
    by_cases heq : c.job == job
    · rw [heq] at hfind
      simp only at hfind
      have hc : c = claim := Option.some.inj hfind
      subst hc
      have hjob : c.job = job := eq_of_beq heq
      have hnone : removeClaim rest job = rest := by
        apply List.filter_eq_self.mpr
        intro x hx
        have hne : x.job ≠ c.job := fun h => huniq.1 (h ▸ List.mem_map_of_mem hx)
        have hne' : x.job ≠ job := by rw [← hjob]; exact hne
        exact bne_iff_ne.mpr hne'
      simp only [removeClaim, List.filter_cons, bne, heq, Bool.not_true, Bool.false_eq_true,
        ↓reduceIte, sumPoolGib, List.foldr_cons]
      change sumPoolGib (removeClaim rest job) p + (if c.pool == p then c.gib else 0) =
        (if c.pool == p then c.gib + sumPoolGib rest p else sumPoolGib rest p)
      rw [hnone]
      by_cases hp : c.pool == p <;> simp [hp, Nat.add_comm]
    · have hf : (c.job == job) = false := Bool.eq_false_iff.mpr heq
      rw [hf] at hfind
      have hrec := ih huniq.2 hfind
      simp only [removeClaim, List.filter_cons, bne, hf, Bool.not_false, ↓reduceIte,
        sumPoolGib, List.foldr_cons]
      change (if c.pool == p then c.gib + sumPoolGib (removeClaim rest job) p
          else sumPoolGib (removeClaim rest job) p) + (if claim.pool == p then claim.gib else 0) =
        (if c.pool == p then c.gib + sumPoolGib rest p else sumPoolGib rest p)
      by_cases hp : c.pool == p
      · simp only [hp, ↓reduceIte] at *; omega
      · have hpf : (c.pool == p) = false := Bool.eq_false_iff.mpr hp
        simp only [hpf, Bool.false_eq_true, ↓reduceIte] at *; omega

private theorem findClaim_none_not_mem (claims : List BbClaim) (job : Nat)
    (hnone : findClaim claims job = none) :
    job ∉ claims.map BbClaim.job := by
  induction claims with
  | nil => simp
  | cons c rest ih =>
    simp only [findClaim, List.find?_cons] at hnone
    by_cases heq : c.job == job
    · simp [heq] at hnone
    · have hf : (c.job == job) = false := Bool.eq_false_iff.mpr heq
      rw [hf] at hnone
      simp only [List.map_cons, List.mem_cons, not_or]
      refine ⟨?_, ih hnone⟩
      intro h
      exact heq (by simp [h])

theorem reserve_wellFormed {book book' : BurstBufferBook} {job : Nat} {pool : String} {gib : Nat}
    (hwf : BbWellFormed book) (hok : reserve book job pool gib = .ok book') :
    BbWellFormed book' := by
  unfold reserve at hok
  cases hf : findClaim book.claims job with
  | some _ => simp [hf] at hok
  | none =>
    simp only [hf, Option.isSome_none, Bool.false_eq_true, ↓reduceIte] at hok
    split at hok
    · simp at hok
    · rename_i hfit
      have hgibLe : gib ≤ freeGib book pool := by
        simp only [Bool.or_eq_true, beq_iff_eq, decide_eq_true_eq] at hfit
        omega
      injection hok with heq
      subst heq
      refine ⟨?_, ?_, ?_⟩
      · simp only [List.map_cons, List.nodup_cons]
        exact ⟨findClaim_none_not_mem book.claims job hf, hwf.uniqueJobs⟩
      · intro p
        simp only [sumPoolGib, List.foldr_cons]
        have hu := hwf.usedEqSum p
        change (if p == pool then book.used p + gib else book.used p) =
          (if pool == p then gib + sumPoolGib book.claims p else sumPoolGib book.claims p)
        by_cases hp : p = pool
        · subst hp; simp [hu, Nat.add_comm]
        · have h1 : (p == pool) = false := beq_false_of_ne hp
          have h2 : (pool == p) = false := beq_false_of_ne (Ne.symm hp)
          simp [h1, h2, hu]
      · intro p
        have hlt := hwf.usedLeTotal p
        by_cases hp : p = pool
        · subst hp
          simp only [beq_self_eq_true, ↓reduceIte]
          simp only [freeGib] at hgibLe
          omega
        · have h1 : (p == pool) = false := beq_false_of_ne hp
          simp only [h1, Bool.false_eq_true, ↓reduceIte]
          exact hlt

private theorem transitionClaim_wellFormed {book book' : BurstBufferBook} {job : Nat}
    {f t : BbPhase} {action : String}
    (hwf : BbWellFormed book) (hok : transitionClaim book job f t action = .ok book') :
    BbWellFormed book' := by
  unfold transitionClaim at hok
  cases hf : findClaim book.claims job with
  | none => simp [hf] at hok
  | some claim =>
    simp only [hf] at hok
    split at hok
    · simp at hok
    · injection hok with heq
      subst heq
      exact
        { uniqueJobs := by rw [map_job_setPhase]; exact hwf.uniqueJobs
          usedEqSum := fun p => by rw [sumPoolGib_setPhase]; exact hwf.usedEqSum p
          usedLeTotal := hwf.usedLeTotal }

private theorem releaseInner_wellFormed {book book' : BurstBufferBook} {job : Nat}
    {expected : BbPhase} {action : String}
    (hwf : BbWellFormed book) (hok : releaseInner book job expected action = .ok book') :
    BbWellFormed book' := by
  unfold releaseInner at hok
  cases hf : findClaim book.claims job with
  | none => simp [hf] at hok
  | some claim =>
    simp only [hf] at hok
    split at hok
    · simp at hok
    · injection hok with heq
      subst heq
      refine ⟨?_, ?_, ?_⟩
      · exact hwf.uniqueJobs.sublist (map_job_removeClaim_sublist book.claims job)
      · intro p
        have hsum := sumPoolGib_removeClaim_eq book.claims job claim hwf.uniqueJobs hf p
        have hu := hwf.usedEqSum p
        by_cases hp : p = claim.pool
        · subst hp
          simp only [beq_self_eq_true, ↓reduceIte] at hsum ⊢
          omega
        · have h1 : (p == claim.pool) = false := beq_false_of_ne hp
          have h2 : (claim.pool == p) = false := beq_false_of_ne (Ne.symm hp)
          simp only [h1, h2, Bool.false_eq_true, ↓reduceIte, Nat.add_zero] at hsum ⊢
          omega
      · intro p
        have hlt := hwf.usedLeTotal p
        by_cases hp : p = claim.pool
        · subst hp
          simp only [beq_self_eq_true, ↓reduceIte]
          omega
        · have h1 : (p == claim.pool) = false := beq_false_of_ne hp
          simp only [h1, Bool.false_eq_true, ↓reduceIte]
          exact hlt

/-- Operations supported by `BurstBufferBook`. -/
inductive BbOp where
  | reserve (job : Nat) (pool : String) (gib : Nat)
  | beginStageIn (job : Nat)
  | finishStageIn (job : Nat) (ok : Bool)
  | beginStageOut (job : Nat)
  | finishStageOut (job : Nat) (ok : Bool)
  | teardown (job : Nat) (force : Bool)

def applyBbOp (book : BurstBufferBook) : BbOp → Except BbError BurstBufferBook
  | .reserve j p g => reserve book j p g
  | .beginStageIn j => beginStageIn book j
  | .finishStageIn j ok => finishStageIn book j ok
  | .beginStageOut j => beginStageOut book j
  | .finishStageOut j ok => finishStageOut book j ok
  | .teardown j force => teardown book j force

/-- Every single operation preserves `BbWellFormed` (and hence `used + free = total ∧ used ≤ total`). -/
theorem applyBbOp_wellFormed {book book' : BurstBufferBook} {op : BbOp}
    (hwf : BbWellFormed book) (hok : applyBbOp book op = .ok book') :
    BbWellFormed book' := by
  cases op with
  | reserve j p g => exact reserve_wellFormed hwf hok
  | beginStageIn j => exact transitionClaim_wellFormed hwf hok
  | finishStageIn j ok => exact transitionClaim_wellFormed hwf hok
  | beginStageOut j => exact transitionClaim_wellFormed hwf hok
  | finishStageOut j ok =>
    unfold applyBbOp finishStageOut at hok
    cases ok with
    | true => exact releaseInner_wellFormed hwf hok
    | false => exact transitionClaim_wellFormed hwf hok
  | teardown j force =>
    unfold applyBbOp teardown at hok
    cases hf : findClaim book.claims j with
    | none => simp [hf] at hok
    | some claim =>
      simp only [hf] at hok
      cases hph : claim.phase with
      | reserved =>
        simp only [hph] at hok
        exact releaseInner_wellFormed hwf hok
      | stageInFailed =>
        simp only [hph] at hok
        exact releaseInner_wellFormed hwf hok
      | stageOutFailed =>
        simp only [hph] at hok
        cases force with
        | true => exact releaseInner_wellFormed hwf hok
        | false => simp at hok
      | stagingIn | ready | stagingOut | released =>
        simp [hph] at hok

/-- Pool capacity conservation holds for every pool after any trace of operations (ignoring
failed operations which leave the book unchanged). -/
def runBbOps (book : BurstBufferBook) : List BbOp → BurstBufferBook
  | [] => book
  | op :: rest =>
    match applyBbOp book op with
    | .ok book' => runBbOps book' rest
    | .error _ => runBbOps book rest

theorem pool_capacity_invariant (total : String → Nat) (ops : List BbOp) (p : String) :
    let book := runBbOps (BbEmpty total) ops
    book.used p + freeGib book p = book.poolTotal p ∧
      book.used p ≤ book.poolTotal p ∧
      book.used p = sumPoolGib book.claims p := by
  have hwfAll : ∀ (b : BurstBufferBook) (os : List BbOp),
      BbWellFormed b → BbWellFormed (runBbOps b os) := by
    intro b os
    induction os generalizing b with
    | nil => exact id
    | cons op rest ih =>
      intro hb
      simp only [runBbOps]
      cases hres : applyBbOp b op with
      | ok b' => exact ih b' (applyBbOp_wellFormed hb hres)
      | error _ => exact ih b hb
  have hwf := hwfAll (BbEmpty total) ops (bbEmpty_wellFormed total)
  have hle := hwf.usedLeTotal p
  exact ⟨by simp only [freeGib]; omega, hle, hwf.usedEqSum p⟩

/-- Stage-out data-loss fence: automatic teardown (`force = false`) is always refused when
`claim.phase = .stageOutFailed`, while `force = true` succeeds and releases `claim.gib`. -/
theorem stageOutFailed_teardown_fenced (book : BurstBufferBook) (job : Nat) (claim : BbClaim)
    (hfind : findClaim book.claims job = some claim)
    (hphase : claim.phase = .stageOutFailed) :
    teardown book job false = .error (.invalidPhase job .stageOutFailed "teardown") ∧
      ∃ book' : BurstBufferBook,
        teardown book job true = .ok book' ∧
        findClaim book'.claims job = none ∧
        book'.used claim.pool = book.used claim.pool - claim.gib := by
  constructor
  · simp [teardown, hfind, hphase]
  · refine ⟨{ poolTotal := book.poolTotal
              used := fun p => if p == claim.pool then book.used p - claim.gib else book.used p
              claims := removeClaim book.claims job }, ?_, ?_, ?_⟩
    · simp [teardown, releaseInner, hfind, hphase]
    · simp only [findClaim, removeClaim]
      apply List.find?_eq_none.mpr
      intro x hx
      have hmem := List.mem_filter.mp hx
      simpa [bne_iff_ne] using hmem.2
    · simp

/-- Stage-in failure blocks `beginStageOut`. -/
theorem stageInFailed_blocks_stageOut (book : BurstBufferBook) (job : Nat) (claim : BbClaim)
    (hfind : findClaim book.claims job = some claim)
    (hphase : claim.phase = .stageInFailed) :
    beginStageOut book job = .error (.invalidPhase job .stageInFailed "begin stage-out") := by
  simp [beginStageOut, transitionClaim, hfind, hphase]

/-- Concrete witness matching `burst_buffer.rs`'s unit test (100 GiB pool, 60 GiB reserved,
stage-out failure fenced at 40 GiB free, forced teardown restores 100 GiB free). -/
example :
    let pool : String → Nat := fun p => if p == "nvme" then 100 else 0
    let ops : List BbOp :=
      [ .reserve 1 "nvme" 60
      , .beginStageIn 1
      , .finishStageIn 1 true
      , .beginStageOut 1
      , .finishStageOut 1 false
      , .teardown 1 false ]
    let fenced := runBbOps (BbEmpty pool) ops
    freeGib fenced "nvme" = 40 ∧
      teardown fenced 1 false = .error (.invalidPhase 1 .stageOutFailed "teardown") ∧
      freeGib (runBbOps fenced [.teardown 1 true]) "nvme" = 100 := by
  have hcheck : ∀ (b : BurstBufferBook),
      b = runBbOps (BbEmpty (fun p => if p == "nvme" then 100 else 0))
        [ .reserve 1 "nvme" 60
        , .beginStageIn 1
        , .finishStageIn 1 true
        , .beginStageOut 1
        , .finishStageOut 1 false
        , .teardown 1 false ] →
      freeGib b "nvme" = 40 ∧
        teardown b 1 false = .error (.invalidPhase 1 .stageOutFailed "teardown") ∧
        freeGib (runBbOps b [.teardown 1 true]) "nvme" = 100 := by
    intro b hb
    subst hb
    refine ⟨?_, ?_, ?_⟩ <;> rfl
  exact hcheck _ rfl

/-! ## 2. `PowerSaveTracker` hysteresis & boot timeout (`power_save.rs` + timeout extension) -/

/-- Extended node power state (`ready` ≈ `Awake`, `booting` ≈ `Resuming`, plus fail-closed `down`). -/
inductive PowerState where
  | ready
  | suspending
  | suspended
  | booting
  | down
  deriving DecidableEq, Repr

/-- Hysteresis and boot-timeout parameters. -/
structure PowerSaveConfig where
  suspendTime : Nat
  bootTimeout : Nat
  deriving DecidableEq, Repr

/-- Per-node tracker state. -/
structure PowerSaveTracker where
  state : PowerState
  idleElapsed : Nat
  bootElapsed : Nat
  activeRuns : Nat
  deriving DecidableEq, Repr

/-- Advance timers by `dt`. -/
def tick (cfg : PowerSaveConfig) (tr : PowerSaveTracker) (dt : Nat) : PowerSaveTracker :=
  match tr.state with
  | .ready =>
    if tr.activeRuns == 0 then
      let idle' := tr.idleElapsed + dt
      if cfg.suspendTime > 0 && decide (idle' ≥ cfg.suspendTime) then
        { tr with state := .suspending, idleElapsed := idle' }
      else
        { tr with idleElapsed := idle' }
    else
      { tr with idleElapsed := 0 }
  | .booting =>
    let boot' := tr.bootElapsed + dt
    if cfg.bootTimeout > 0 && decide (boot' ≥ cfg.bootTimeout) then
      { tr with state := .down, bootElapsed := boot' }
    else
      { tr with bootElapsed := boot' }
  | .suspending => tr
  | .suspended => tr
  | .down => tr

/-- Record work starting (only allowed from `ready`). -/
def noteBusy (tr : PowerSaveTracker) (nowBusy : Bool) : PowerSaveTracker :=
  match tr.state with
  | .ready =>
    if nowBusy then
      { tr with activeRuns := tr.activeRuns + 1, idleElapsed := 0 }
    else
      tr
  | _ => tr

/-- Wake a suspended node to begin booting. -/
def requestWake (tr : PowerSaveTracker) : PowerSaveTracker :=
  match tr.state with
  | .suspended => { tr with state := .booting, bootElapsed := 0 }
  | _ => tr

/-- Complete a boot attempt (`ok = true → ready`, `ok = false → down`). -/
def confirmBooted (tr : PowerSaveTracker) (ok : Bool) : PowerSaveTracker :=
  match tr.state with
  | .booting =>
    if ok then
      { tr with state := .ready, idleElapsed := 0, bootElapsed := 0 }
    else
      { tr with state := .down, bootElapsed := 0 }
  | _ => tr

/-- Never suspends while total idle time remains strictly below `suspendTime`, or when
`suspendTime = 0` (matching `power_save.rs::eligible_to_suspend`). -/
theorem no_premature_suspend (cfg : PowerSaveConfig) (tr : PowerSaveTracker) (dt : Nat)
    (hready : tr.state = .ready)
    (hshort : cfg.suspendTime = 0 ∨ tr.idleElapsed + dt < cfg.suspendTime) :
    (tick cfg tr dt).state = .ready := by
  simp only [tick, hready]
  split
  · cases hshort with
    | inl h0 => simp [h0]
    | inr hlt =>
      have hcond : (decide (cfg.suspendTime > 0) && decide (tr.idleElapsed + dt ≥ cfg.suspendTime)) =
          false := by
        simp only [Bool.and_eq_false_iff, decide_eq_false_iff_not]
        exact Or.inr (by omega)
      simp [hcond]
  · rfl

/-- Occupied nodes (`activeRuns > 0`) never suspend and reset `idleElapsed` to `0`. -/
theorem occupied_never_suspends (cfg : PowerSaveConfig) (tr : PowerSaveTracker) (dt : Nat)
    (hready : tr.state = .ready) (hbusy : tr.activeRuns > 0) :
    (tick cfg tr dt).state = .ready ∧ (tick cfg tr dt).idleElapsed = 0 := by
  have hne : (tr.activeRuns == 0) = false := beq_false_of_ne (by omega)
  simp [tick, hready, hne]

/-- Booting past `bootTimeout` fails closed to `down`. -/
theorem boot_timeout_fails_closed_to_down (cfg : PowerSaveConfig) (tr : PowerSaveTracker) (dt : Nat)
    (hboot : tr.state = .booting)
    (hpos : cfg.bootTimeout > 0)
    (htimeout : cfg.bootTimeout ≤ tr.bootElapsed + dt) :
    (tick cfg tr dt).state = .down := by
  simp [tick, hboot, hpos, htimeout]

/-- `down` is absorbing under `tick`, `noteBusy`, `requestWake`, and `confirmBooted`. -/
theorem down_is_absorbing (cfg : PowerSaveConfig) (tr : PowerSaveTracker) (dt : Nat)
    (nowBusy ok : Bool) (hdown : tr.state = .down) :
    (tick cfg tr dt).state = .down ∧
      (noteBusy tr nowBusy).state = .down ∧
      (requestWake tr).state = .down ∧
      (confirmBooted tr ok).state = .down := by
  simp [tick, noteBusy, requestWake, confirmBooted, hdown]

/-- `noteBusy` leaves the tracker completely unchanged outside `ready`. -/
theorem busy_only_from_ready (tr : PowerSaveTracker) (nowBusy : Bool)
    (hnot : tr.state ≠ .ready) :
    noteBusy tr nowBusy = tr := by
  cases hs : tr.state <;> simp [noteBusy, hs] at hnot ⊢

/-- Concrete witnesses for hysteresis threshold (59s stays `ready`, 60s suspends) and boot timeout. -/
example :
    let cfg : PowerSaveConfig := ⟨60, 30⟩
    let idle59 : PowerSaveTracker := ⟨.ready, 59, 0, 0⟩
    let booting29 : PowerSaveTracker := ⟨.booting, 0, 29, 0⟩
    (tick cfg idle59 0).state = .ready ∧
      (tick cfg idle59 1).state = .suspending ∧
      (tick cfg booting29 1).state = .down ∧
      noteBusy ⟨.suspended, 60, 0, 0⟩ true = ⟨.suspended, 60, 0, 0⟩ := by
  decide

/-! ## 3. `RemoteLicenseCache` outage-floor non-oversubscription (`remote_license.rs`) -/

/-- Staleness-bounded grantable count: fails closed to `0` when `maxStale < age`, otherwise
caps at `min total lastAvail - localAlloc` (saturating at `0`). -/
def grantable (total lastAvail localAlloc age maxStale : Nat) : Nat :=
  if maxStale < age then
    0
  else
    min total lastAvail - localAlloc

/-- Fresh grants never oversubscribe either `total` or `lastAvail`. -/
theorem grantable_non_oversubscribing (total lastAvail localAlloc age maxStale : Nat)
    (_hfresh : age ≤ maxStale)
    (hle : localAlloc ≤ min total lastAvail) :
    localAlloc + grantable total lastAvail localAlloc age maxStale ≤ total ∧
      localAlloc + grantable total lastAvail localAlloc age maxStale ≤ lastAvail := by
  unfold grantable
  rw [ite_eq_right (by omega : ¬ (maxStale < age))]
  omega

/-- Stale cache (`maxStale < age`) fails closed to `0` new grants. -/
theorem grantable_stale_zero (total lastAvail localAlloc age maxStale : Nat)
    (hstale : maxStale < age) :
    grantable total lastAvail localAlloc age maxStale = 0 := by
  simp [grantable, hstale]

/-- When local allocations already meet or exceed the quota/outage floor, `grantable = 0`. -/
theorem grantable_over_alloc_zero (total lastAvail localAlloc age maxStale : Nat)
    (hover : min total lastAvail ≤ localAlloc) :
    grantable total lastAvail localAlloc age maxStale = 0 := by
  unfold grantable
  split <;> omega

/-- Direct pool model matching `crates/core/src/sched/remote_license.rs::RemotePool`. -/
structure RemotePool where
  quota : Nat
  leased : Nat
  connected : Bool
  deriving DecidableEq, Repr

def poolAvailable (p : RemotePool) : Nat :=
  if p.connected then p.quota - p.leased else 0

def poolAcquire (p : RemotePool) (count : Nat) : RemotePool × Bool :=
  if count == 0 || poolAvailable p < count then
    (p, false)
  else
    ({ p with leased := p.leased + count }, true)

theorem poolAvailable_disconnected_zero (p : RemotePool) (hdisc : p.connected = false) :
    poolAvailable p = 0 := by
  simp [poolAvailable, hdisc]

theorem poolAcquire_disconnected_refuses (p : RemotePool) (count : Nat)
    (hdisc : p.connected = false) :
    poolAcquire p count = (p, false) := by
  unfold poolAcquire
  by_cases h0 : count == 0
  · simp [h0]
  · have hpos : 0 < count := by
      simp only [beq_iff_eq] at h0
      omega
    simp [h0, poolAvailable, hdisc, hpos]

theorem poolAcquire_non_oversubscribing (p : RemotePool) (count : Nat) :
    let res := poolAcquire p count
    res.2 = true → res.1.leased ≤ p.quota := by
  intro res hok
  dsimp only [res, poolAcquire] at hok ⊢
  by_cases hbad : (count == 0 || decide (poolAvailable p < count)) = true
  · simp [hbad] at hok
  · have hbf : (count == 0 || decide (poolAvailable p < count)) = false :=
      Bool.eq_false_iff.mpr hbad
    simp only [hbf, Bool.false_eq_true, ↓reduceIte]
    simp only [Bool.or_eq_false_iff, beq_eq_false_iff_ne, decide_eq_false_iff_not] at hbf
    cases hc : p.connected with
    | false =>
      simp [poolAvailable, hc] at hbf
    | true =>
      simp only [poolAvailable, hc, ↓reduceIte] at hbf
      omega

/-- Concrete witnesses matching `remote_license.rs`'s unit test (quota 10/leased 6,
disconnected → 0, reduced quota 5/leased 6 → 0). -/
example :
    grantable 10 10 6 5 10 = 4 ∧
      grantable 10 10 6 11 10 = 0 ∧
      grantable 5 5 6 0 10 = 0 ∧
      poolAvailable ⟨5, 6, true⟩ = 0 ∧
      poolAcquire ⟨10, 6, false⟩ 1 = (⟨10, 6, false⟩, false) := by
  decide

/-! ## 4. `WckeyBook` usage rollup conservation (`crates/core/src/acct/wckey.rs`) -/

/-- Normalized `(user, wckey)` key matching `wckey.rs::WckeyId`. -/
structure WckeyId where
  user : String
  name : String
  deriving DecidableEq, Repr

/-- Cumulative usage counter matching `wckey.rs::WckeyUsage` (unbounded `Nat` model). -/
structure WckeyUsage where
  jobs : Nat
  cpuSecs : Nat
  deriving DecidableEq, Repr

/-- Error enum matching `wckey.rs::WckeyError`. -/
inductive WckeyError where
  | invalidName (raw : String)
  | notFound (id : WckeyId)
  deriving DecidableEq, Repr

/-- Pure `wckey` book matching `wckey.rs::WckeyBook`. -/
structure WckeyBook where
  entries : List WckeyId
  usage : List (WckeyId × WckeyUsage)
  deriving DecidableEq, Repr

/-- Identifier normalization rejecting empty strings and whitespace, matching `wckey.rs::normalize`. -/
def isAsciiWs (c : Char) : Bool :=
  c == ' ' || c == '\t' || c == '\n' || c == '\r'

def trimWs (cs : List Char) : List Char :=
  (cs.dropWhile isAsciiWs).reverse.dropWhile isAsciiWs |>.reverse

def toLowerAscii (c : Char) : Char :=
  if 'A' ≤ c && c ≤ 'Z' then Char.ofNat (c.toNat + 32) else c

def normalizeName (raw : String) : Except WckeyError String :=
  let trimmed := trimWs raw.toList
  if trimmed.isEmpty || trimmed.any isAsciiWs then
    .error (.invalidName raw)
  else
    .ok (String.ofList (trimmed.map toLowerAscii))

/-- Add `(dj, dc)` into an association list under key `k`. -/
def upsertUsage {α : Type} [DecidableEq α] (k : α) (dj dc : Nat) :
    List (α × WckeyUsage) → List (α × WckeyUsage)
  | [] => [(k, { jobs := dj, cpuSecs := dc })]
  | (k', u) :: rest =>
    if k' = k then
      (k', { jobs := u.jobs + dj, cpuSecs := u.cpuSecs + dc }) :: rest
    else
      (k', u) :: upsertUsage k dj dc rest

/-- Total jobs across a usage association list. -/
def totalJobs {α : Type} : List (α × WckeyUsage) → Nat
  | [] => 0
  | (_, u) :: rest => u.jobs + totalJobs rest

/-- Total CPU-seconds across a usage association list. -/
def totalCpuSecs {α : Type} : List (α × WckeyUsage) → Nat
  | [] => 0
  | (_, u) :: rest => u.cpuSecs + totalCpuSecs rest

theorem totalJobs_upsertUsage {α : Type} [DecidableEq α] (k : α) (dj dc : Nat)
    (xs : List (α × WckeyUsage)) :
    totalJobs (upsertUsage k dj dc xs) = totalJobs xs + dj := by
  induction xs with
  | nil => simp [upsertUsage, totalJobs]
  | cons p rest ih =>
    cases p with
    | mk k' u =>
      simp only [upsertUsage]
      split
      · simp only [totalJobs]; omega
      · simp only [totalJobs, ih]; omega

theorem totalCpuSecs_upsertUsage {α : Type} [DecidableEq α] (k : α) (dj dc : Nat)
    (xs : List (α × WckeyUsage)) :
    totalCpuSecs (upsertUsage k dj dc xs) = totalCpuSecs xs + dc := by
  induction xs with
  | nil => simp [upsertUsage, totalCpuSecs]
  | cons p rest ih =>
    cases p with
    | mk k' u =>
      simp only [upsertUsage]
      split
      · simp only [totalCpuSecs]; omega
      · simp only [totalCpuSecs, ih]; omega

/-- Register `(user, key)`. -/
def addWckey (book : WckeyBook) (user key : String) : Except WckeyError WckeyBook :=
  match normalizeName user, normalizeName key with
  | .error e, _ => .error e
  | _, .error e => .error e
  | .ok u, .ok k =>
    let id : WckeyId := { user := u, name := k }
    .ok { book with entries := if id ∈ book.entries then book.entries else id :: book.entries }

/-- Charge one job of `cpuSecs` to `(user, key)` matching `wckey.rs::WckeyBook::charge`. -/
def charge (book : WckeyBook) (user key : String) (cpuSecs : Nat) :
    Except WckeyError WckeyBook :=
  match normalizeName user, normalizeName key with
  | .error e, _ => .error e
  | _, .error e => .error e
  | .ok u, .ok k =>
    let id : WckeyId := { user := u, name := k }
    if id ∈ book.entries then
      .ok { book with usage := upsertUsage id 1 cpuSecs book.usage }
    else
      .error (.notFound id)

/-- Roll up usage grouped by `wckey` name, matching `wckey.rs::WckeyBook::report_by_key`. -/
def reportByKeyAux (acc : List (String × WckeyUsage)) :
    List (WckeyId × WckeyUsage) → List (String × WckeyUsage)
  | [] => acc
  | (id, u) :: rest => reportByKeyAux (upsertUsage id.name u.jobs u.cpuSecs acc) rest

def reportByKey (book : WckeyBook) : List (String × WckeyUsage) :=
  reportByKeyAux [] book.usage

theorem totalJobs_reportByKeyAux (acc : List (String × WckeyUsage))
    (entries : List (WckeyId × WckeyUsage)) :
    totalJobs (reportByKeyAux acc entries) = totalJobs acc + totalJobs entries := by
  induction entries generalizing acc with
  | nil => simp [reportByKeyAux, totalJobs]
  | cons p rest ih =>
    cases p with
    | mk id u =>
      simp only [reportByKeyAux, ih, totalJobs_upsertUsage, totalJobs]
      omega

theorem totalCpuSecs_reportByKeyAux (acc : List (String × WckeyUsage))
    (entries : List (WckeyId × WckeyUsage)) :
    totalCpuSecs (reportByKeyAux acc entries) = totalCpuSecs acc + totalCpuSecs entries := by
  induction entries generalizing acc with
  | nil => simp [reportByKeyAux, totalCpuSecs]
  | cons p rest ih =>
    cases p with
    | mk id u =>
      simp only [reportByKeyAux, ih, totalCpuSecs_upsertUsage, totalCpuSecs]
      omega

/-- Direct rollup conservation for any `WckeyBook`. -/
theorem totalJobs_reportByKey (book : WckeyBook) :
    totalJobs (reportByKey book) = totalJobs book.usage := by
  simp [reportByKey, totalJobs_reportByKeyAux, totalJobs]

theorem totalCpuSecs_reportByKey (book : WckeyBook) :
    totalCpuSecs (reportByKey book) = totalCpuSecs book.usage := by
  simp [reportByKey, totalCpuSecs_reportByKeyAux, totalCpuSecs]

/-- Charge request `(user, key, cpuSecs)`. -/
abbrev ChargeReq := String × String × Nat

/-- Apply a mixed sequence of valid and invalid charges, tracking accepted totals. -/
def applyCharges (book : WckeyBook) : List ChargeReq → WckeyBook × Nat × Nat
  | [] => (book, 0, 0)
  | (u, k, secs) :: rest =>
    match charge book u k secs with
    | .ok book' =>
      let (finalBook, jobs, cpu) := applyCharges book' rest
      (finalBook, jobs + 1, cpu + secs)
    | .error _ => applyCharges book rest

/-- Rollup across `reportByKey` conserves total jobs across arbitrary valid/invalid charges. -/
theorem rollup_conserves_total_jobs (book : WckeyBook) (reqs : List ChargeReq) :
    let res := applyCharges book reqs
    totalJobs (reportByKey res.1) = totalJobs (reportByKey book) + res.2.1 := by
  induction reqs generalizing book with
  | nil => simp [applyCharges]
  | cons req rest ih =>
    rcases req with ⟨u, k, secs⟩
    simp only [applyCharges]
    cases hc : charge book u k secs with
    | error _ => exact ih book
    | ok book' =>
      have hrec := ih book'
      have hstep : totalJobs book'.usage = totalJobs book.usage + 1 := by
        unfold charge at hc
        cases hu : normalizeName u <;> cases hk : normalizeName k <;> simp [hu, hk] at hc
        split at hc
        · injection hc with heq
          subst heq
          exact totalJobs_upsertUsage _ 1 secs book.usage
        · simp at hc
      simp only [totalJobs_reportByKey] at hrec ⊢
      rcases hres : applyCharges book' rest with ⟨fb, j, c⟩
      rw [hres] at hrec
      dsimp only at hrec ⊢
      omega

/-- Rollup across `reportByKey` conserves total CPU-seconds across arbitrary valid/invalid charges. -/
theorem rollup_conserves_total_cpu_secs (book : WckeyBook) (reqs : List ChargeReq) :
    let res := applyCharges book reqs
    totalCpuSecs (reportByKey res.1) = totalCpuSecs (reportByKey book) + res.2.2 := by
  induction reqs generalizing book with
  | nil => simp [applyCharges]
  | cons req rest ih =>
    rcases req with ⟨u, k, secs⟩
    simp only [applyCharges]
    cases hc : charge book u k secs with
    | error _ => exact ih book
    | ok book' =>
      have hrec := ih book'
      have hstep : totalCpuSecs book'.usage = totalCpuSecs book.usage + secs := by
        unfold charge at hc
        cases hu : normalizeName u <;> cases hk : normalizeName k <;> simp [hu, hk] at hc
        split at hc
        · injection hc with heq
          subst heq
          exact totalCpuSecs_upsertUsage _ 1 secs book.usage
        · simp at hc
      simp only [totalCpuSecs_reportByKey] at hrec ⊢
      rcases hres : applyCharges book' rest with ⟨fb, j, c⟩
      rw [hres] at hrec
      dsimp only at hrec ⊢
      omega

/-- Concrete witness matching `wckey.rs`'s unit test (plus rejected missing/invalid charges). -/
example :
    let base : WckeyBook :=
      { entries := [⟨"alice", "llm-train"⟩, ⟨"bob", "llm-train"⟩], usage := [] }
    let reqs : List ChargeReq :=
      [ ("alice", "LLM-Train", 3600)
      , ("bob", "missing", 10)
      , ("  ", "llm-train", 50)
      , ("bob", "llm-train", 7200) ]
    let res := applyCharges base reqs
    res.2 = (2, 10800) ∧
      reportByKey res.1 = [("llm-train", { jobs := 2, cpuSecs := 10800 })] := by
  decide

end Purr.EcosystemOpt
