import PurrProofs.UsageAccounting

/-!
# Conservation-bounded shared GPU energy attribution and fast cold-boot meter keepalive

Models two resource-accounting and startup-latency mechanisms:

1. Shared-GPU proportional energy attribution (`ProcObs`, `runWeight`, `strangerWeight`,
   `totalWeight`, `attributedMj`, `attributedIntervalMj`), reusing `Purr.UsageAccounting.interval`:
   - `sum_runWeights_le_totalWeight`: for pairwise-distinct managed runs, attributed weights plus
     stranger weights never exceed `totalWeight`.
   - `proportional_energy_conserved`: sum of attributed millijoules across any deduplicated set
     of shard tenants never exceeds device `deltaMj` (no over-billing).
   - `stranger_discount_bound`: stranger PIDs (`owner = none`) strictly discount the aggregate
     energy pool available to managed runs.
   - `sole_owner_exact_delta`: a sole continuously running owner receives exact `deltaMj`.
   - `counter_reset_or_stale_gap_zero` and `mid_interval_arrival_unbilled`.

2. Cold-boot exponential micro-backoff and warm-meter idle keepalive (`backoffAt`,
   `totalBackoffWait`, `WarmMeterState`, `MeterTracker`, `runBackToBackSteps`):
   - `first_retry_saves_48ms`, `backoffAt_mono`, `backoffAt_le_cap`, `backoff_overshoot_lt`.
   - `warm_meter_back_to_back_single_spawn` and `warm_meter_saves_spawns`: `K ≥ 1` back-to-back
     GPU steps with `gapMs < keepaliveMs` incur exactly `1` meter spawn (saving `K - 1`).
   - `idle_ge_keepalive_turns_off`: idling at or past `keepaliveMs` transitions to `.off`.
-/

namespace Purr.SharedGpuAndFastBootOpt

/-! ## 1. Conservation-bounded, stranger-discounted shared GPU energy attribution -/

/-- Single process observation sampled across a physical GPU energy interval. -/
structure ProcObs where
  /-- Owning managed run id, or `none` for an unmanaged stranger PID. -/
  owner : Option Nat
  /-- Observed GPU activity/occupancy weight during the interval. -/
  weight : Nat
  /-- Whether the process was continuously present across the full interval. -/
  fullInterval : Bool
  deriving DecidableEq, Repr

/-- Total weight attributed to managed run `runId` (excluding mid-interval arrivals). -/
def runWeight (runId : Nat) : List ProcObs → Nat
  | [] => 0
  | p :: rest =>
    (if p.owner == some runId && p.fullInterval then p.weight else 0) + runWeight runId rest

/-- Total weight contributed by unmanaged stranger processes (`owner = none`). -/
def strangerWeight : List ProcObs → Nat
  | [] => 0
  | p :: rest =>
    (if p.owner.isNone then p.weight else 0) + strangerWeight rest

/-- Total weight across all observations (eligible runs, mid-interval arrivals, and strangers). -/
def totalWeight : List ProcObs → Nat
  | [] => 0
  | p :: rest => p.weight + totalWeight rest

/-- Sum of a list of natural numbers. -/
def sumNats : List Nat → Nat
  | [] => 0
  | x :: rest => x + sumNats rest

/-- Proportional energy in millijoules attributed to `runId` (`0` when `totalWeight = 0`). -/
def attributedMj (deltaMj runId : Nat) (procs : List ProcObs) : Nat :=
  let total := totalWeight procs
  if total = 0 then 0 else (deltaMj * runWeight runId procs) / total

/-- Interval-validated proportional attribution reusing `Purr.UsageAccounting.interval`. -/
def attributedIntervalMj (before after elapsed runId : Nat) (procs : List ProcObs) : Nat :=
  match Purr.UsageAccounting.interval before after elapsed with
  | none => 0
  | some deltaMj => attributedMj deltaMj runId procs

private def eligibleWeightForObs (rs : List Nat) (p : ProcObs) : Nat :=
  sumNats (rs.map (fun r => if p.owner == some r && p.fullInterval then p.weight else 0))

private theorem sumNats_map_add {α : Type} (xs : List α) (f g : α → Nat) :
    sumNats (xs.map (fun x => f x + g x)) = sumNats (xs.map f) + sumNats (xs.map g) := by
  induction xs with
  | nil => rfl
  | cons a rest ih =>
    simp only [List.map_cons, sumNats, ih]
    omega

private theorem sumNats_map_runWeight_eq (rs : List Nat) (procs : List ProcObs) :
    sumNats (rs.map (fun r => runWeight r procs)) =
      sumNats (procs.map (eligibleWeightForObs rs)) := by
  induction procs with
  | nil =>
    simp only [List.map_nil, sumNats]
    induction rs with
    | nil => rfl
    | cons _ rest ih =>
      simp only [List.map_cons, runWeight, sumNats, Nat.zero_add]
      exact ih
  | cons p rest ih =>
    simp only [List.map_cons, sumNats, runWeight]
    rw [sumNats_map_add, ih]
    rfl

private theorem eligibleWeightForObs_zero_of_not_mem (rs : List Nat) (p : ProcObs) (r : Nat)
    (howner : p.owner = some r) (hnot : r ∉ rs) :
    eligibleWeightForObs rs p = 0 := by
  induction rs with
  | nil => rfl
  | cons x rest ih =>
    have hne : r ≠ x := fun h => hnot (h ▸ List.mem_cons_self)
    have hnotRest : r ∉ rest := fun h => hnot (List.mem_cons_of_mem x h)
    have hbeq : (p.owner == some x) = false := by
      rw [howner]
      exact beq_false_of_ne (fun h => hne (Option.some.inj h))
    simp only [eligibleWeightForObs, List.map_cons, hbeq, Bool.false_and, Bool.false_eq_true,
      ite_false, sumNats, Nat.zero_add]
    exact ih hnotRest

private theorem eligibleWeightForObs_le_self (rs : List Nat) (p : ProcObs) (hnd : rs.Nodup) :
    eligibleWeightForObs rs p + (if p.owner.isNone then p.weight else 0) ≤ p.weight := by
  cases howner : p.owner with
  | none =>
    have hzero : ∀ xs : List Nat, eligibleWeightForObs xs { p with owner := none } = 0 := by
      intro xs
      induction xs with
      | nil => rfl
      | cons x rest ih =>
        have hbeq : ((none : Option Nat) == some x) = false := rfl
        change (if ((none : Option Nat) == some x && p.fullInterval) = true then p.weight else 0) +
            eligibleWeightForObs rest { p with owner := none } = 0
        rw [hbeq]
        simp only [Bool.false_and, Bool.false_eq_true, ite_false, Nat.zero_add]
        exact ih
    have hzeroP : eligibleWeightForObs rs p = 0 := by
      have hp : p = { p with owner := none } := by
        cases p
        cases howner
        rfl
      rw [hp]
      exact hzero rs
    rw [hzeroP]
    simp only [Option.isNone_none, ↓reduceIte, Nat.zero_add]
    exact Nat.le_refl p.weight
  | some r =>
    simp only [Option.isNone_some, Bool.false_eq_true, ite_false, Nat.add_zero]
    induction rs with
    | nil =>
      simp only [eligibleWeightForObs, List.map_nil, sumNats]
      exact Nat.zero_le p.weight
    | cons x rest ih =>
      obtain ⟨hnot, hrestNd⟩ := List.nodup_cons.mp hnd
      simp only [eligibleWeightForObs, List.map_cons, sumNats]
      by_cases hrx : r = x
      · subst hrx
        have htail0 : eligibleWeightForObs rest p = 0 :=
          eligibleWeightForObs_zero_of_not_mem rest p r howner hnot
        change (if p.owner == some r && p.fullInterval then p.weight else 0) +
            eligibleWeightForObs rest p ≤ p.weight
        rw [htail0, Nat.add_zero]
        by_cases hfull : (p.owner == some r && p.fullInterval) = true
        · rw [ite_eq_left hfull]
          exact Nat.le_refl p.weight
        · rw [ite_eq_right hfull]
          exact Nat.zero_le p.weight
      · have hbeq : (p.owner == some x) = false := by
          rw [howner]
          exact beq_false_of_ne (fun h => hrx (Option.some.inj h))
        rw [hbeq]
        simp only [Bool.false_and, Bool.false_eq_true, ite_false, Nat.zero_add]
        exact ih hrestNd

/-- For pairwise-distinct managed runs, the sum of eligible run weights plus stranger weight
never exceeds `totalWeight`. -/
theorem sum_runWeights_le_totalWeight (rs : List Nat) (procs : List ProcObs) (hnd : rs.Nodup) :
    sumNats (rs.map (fun r => runWeight r procs)) + strangerWeight procs ≤ totalWeight procs := by
  rw [sumNats_map_runWeight_eq]
  induction procs with
  | nil =>
    simp only [List.map_nil, sumNats, strangerWeight, totalWeight]
    exact Nat.le_refl 0
  | cons p rest ih =>
    simp only [List.map_cons, sumNats, strangerWeight, totalWeight]
    have hhead := eligibleWeightForObs_le_self rs p hnd
    omega

private theorem add_div_le_div_add (a b d : Nat) (hd : 0 < d) :
    a / d + b / d ≤ (a + b) / d := by
  have ha : d * (a / d) ≤ a := Nat.mul_div_le a d
  have hb : d * (b / d) ≤ b := Nat.mul_div_le b d
  have hsum : d * (a / d + b / d) ≤ a + b := by
    rw [Nat.mul_add]
    omega
  have hdiv : (d * (a / d + b / d)) / d ≤ (a + b) / d := Nat.div_le_div_right hsum
  rw [Nat.mul_div_cancel_left (a / d + b / d) hd] at hdiv
  exact hdiv

private theorem sumNats_div_le (xs : List Nat) (m d : Nat) (hd : 0 < d) :
    sumNats (xs.map (fun x => (m * x) / d)) ≤ (m * sumNats xs) / d := by
  induction xs with
  | nil =>
    simp only [List.map_nil, sumNats, Nat.mul_zero, Nat.zero_div]
    exact Nat.le_refl 0
  | cons x rest ih =>
    simp only [List.map_cons, sumNats, Nat.mul_add]
    exact Nat.le_trans
      (Nat.add_le_add_left ih ((m * x) / d))
      (add_div_le_div_add (m * x) (m * sumNats rest) d hd)

private theorem sumNats_attributed_le_pool (deltaMj : Nat) (rs : List Nat)
    (procs : List ProcObs) (htot : 0 < totalWeight procs) :
    sumNats (rs.map (fun r => attributedMj deltaMj r procs)) ≤
      (deltaMj * sumNats (rs.map (fun r => runWeight r procs))) / totalWeight procs := by
  have hrew :
      rs.map (fun r => attributedMj deltaMj r procs) =
        (rs.map (fun r => runWeight r procs)).map
          (fun w => (deltaMj * w) / totalWeight procs) := by
    induction rs with
    | nil => rfl
    | cons r rest ih =>
      simp only [List.map_cons]
      rw [ih]
      have hnz : totalWeight procs ≠ 0 := by omega
      have hhead : attributedMj deltaMj r procs = (deltaMj * runWeight r procs) / totalWeight procs := by
        unfold attributedMj
        dsimp only
        rw [ite_eq_right hnz]
      rw [hhead]
  rw [hrew]
  exact sumNats_div_le (rs.map (fun r => runWeight r procs)) deltaMj (totalWeight procs) htot

/-- Energy conservation across any number of shard tenants: the sum of attributed millijoules
over pairwise-distinct runs never exceeds device `deltaMj`. -/
theorem proportional_energy_conserved (deltaMj : Nat) (rs : List Nat) (procs : List ProcObs)
    (hnd : rs.Nodup) :
    sumNats (rs.map (fun r => attributedMj deltaMj r procs)) ≤ deltaMj := by
  by_cases hzero : totalWeight procs = 0
  · induction rs with
    | nil =>
      simp only [List.map_nil, sumNats]
      exact Nat.zero_le deltaMj
    | cons r rest ih =>
      have hrestNd : rest.Nodup := (List.nodup_cons.mp hnd).2
      simp only [List.map_cons, sumNats, attributedMj]
      rw [ite_eq_left hzero, Nat.zero_add]
      exact ih hrestNd
  · have hpos : 0 < totalWeight procs := by omega
    have hpool := sumNats_attributed_le_pool deltaMj rs procs hpos
    have hsumLe := sum_runWeights_le_totalWeight rs procs hnd
    have hnum : deltaMj * sumNats (rs.map (fun r => runWeight r procs)) ≤
        deltaMj * totalWeight procs :=
      Nat.mul_le_mul_left deltaMj (by omega)
    have hdiv := Nat.div_le_div_right (c := totalWeight procs) hnum
    rw [Nat.mul_div_cancel deltaMj hpos] at hdiv
    exact Nat.le_trans hpool hdiv

/-- Stranger-discount bound: unmanaged stranger PIDs (`owner = none`) strictly reduce the
aggregate energy fraction attributable to managed runs. -/
theorem stranger_discount_bound (deltaMj : Nat) (rs : List Nat) (procs : List ProcObs)
    (hnd : rs.Nodup) (htot : 0 < totalWeight procs) :
    sumNats (rs.map (fun r => attributedMj deltaMj r procs)) ≤
      (deltaMj * (totalWeight procs - strangerWeight procs)) / totalWeight procs := by
  have hpool := sumNats_attributed_le_pool deltaMj rs procs htot
  have hsumLe := sum_runWeights_le_totalWeight rs procs hnd
  have hdiff : sumNats (rs.map (fun r => runWeight r procs)) ≤
      totalWeight procs - strangerWeight procs := by omega
  have hnum := Nat.mul_le_mul_left deltaMj hdiff
  exact Nat.le_trans hpool (Nat.div_le_div_right hnum)

private theorem runWeight_eq_total_of_sole_owner (r : Nat) (procs : List ProcObs)
    (hsole : ∀ p ∈ procs, p.owner = some r ∧ p.fullInterval = true) :
    runWeight r procs = totalWeight procs := by
  induction procs with
  | nil => rfl
  | cons p rest ih =>
    obtain ⟨hown, hfull⟩ := hsole p List.mem_cons_self
    have hrest : ∀ q ∈ rest, q.owner = some r ∧ q.fullInterval = true :=
      fun q hq => hsole q (List.mem_cons_of_mem p hq)
    simp only [runWeight, totalWeight, hown, beq_self_eq_true, hfull, Bool.and_self, ↓reduceIte]
    rw [ih hrest]

/-- Exact agreement with whole-card accounting: when all observations belong continuously to one
eligible run `r` and `totalWeight procs > 0`, `attributedMj` equals `deltaMj` exactly. -/
theorem sole_owner_exact_delta (deltaMj r : Nat) (procs : List ProcObs)
    (hsole : ∀ p ∈ procs, p.owner = some r ∧ p.fullInterval = true)
    (htot : 0 < totalWeight procs) :
    attributedMj deltaMj r procs = deltaMj := by
  unfold attributedMj
  have hnz : totalWeight procs ≠ 0 := by omega
  rw [ite_eq_right hnz, runWeight_eq_total_of_sole_owner r procs hsole]
  exact Nat.mul_div_cancel deltaMj htot

/-- Counter resets (`after < before`), zero elapsed time, and stale gaps (`> 5_000_000` us)
always attribute zero millijoules. -/
theorem counter_reset_or_stale_gap_zero (before after elapsed r : Nat) (procs : List ProcObs)
    (hbad : after < before ∨ elapsed = 0 ∨ 5000000 < elapsed) :
    attributedIntervalMj before after elapsed r procs = 0 := by
  unfold attributedIntervalMj
  have hnone : Purr.UsageAccounting.interval before after elapsed = none := by
    unfold Purr.UsageAccounting.interval
    have hfail : ¬ (0 < elapsed ∧ elapsed ≤ 5000000 ∧ before ≤ after) := by omega
    rw [ite_eq_right hfail]
  rw [hnone]

/-- Any run whose observations all arrived mid-interval (`fullInterval = false`) is unbilled. -/
theorem mid_interval_arrival_unbilled (deltaMj r : Nat) (procs : List ProcObs)
    (hmid : ∀ p ∈ procs, p.owner = some r → p.fullInterval = false) :
    runWeight r procs = 0 ∧ attributedMj deltaMj r procs = 0 := by
  have hzero : runWeight r procs = 0 := by
    induction procs with
    | nil => rfl
    | cons p rest ih =>
      have hrest : ∀ q ∈ rest, q.owner = some r → q.fullInterval = false :=
        fun q hq => hmid q (List.mem_cons_of_mem p hq)
      simp only [runWeight]
      by_cases hown : p.owner = some r
      · have hf := hmid p List.mem_cons_self hown
        simp only [hown, beq_self_eq_true, hf, Bool.and_false, Bool.false_eq_true, ite_false,
          Nat.zero_add]
        exact ih hrest
      · have hbeq : (p.owner == some r) = false := beq_false_of_ne hown
        simp only [hbeq, Bool.false_and, Bool.false_eq_true, ite_false, Nat.zero_add]
        exact ih hrest
  refine ⟨hzero, ?_⟩
  unfold attributedMj
  dsimp only
  split
  · rfl
  · rw [hzero, Nat.mul_zero, Nat.zero_div]

/-! ## 2. Cold-boot exponential micro-backoff and warm-meter idle keepalive -/

/-- Exponential micro-backoff in milliseconds capped at `cap`. -/
def backoffAt (base cap attempt : Nat) : Nat :=
  min cap (base * 2 ^ attempt)

/-- Cumulative backoff wait across the first `count` retries (`0, 1, ..., count - 1`). -/
def totalBackoffWait (base cap : Nat) : Nat → Nat
  | 0 => 0
  | n + 1 => totalBackoffWait base cap n + backoffAt base cap n

/-- With `base = 2` ms and `2 ≤ cap`, the first retry saves `48` ms vs legacy `50` ms polling. -/
theorem first_retry_saves_48ms (cap : Nat) (hcap : 2 ≤ cap) :
    backoffAt 2 cap 0 + 48 = 50 := by
  unfold backoffAt
  simp only [Nat.pow_zero, Nat.mul_one]
  omega

/-- Exponential backoff is always bounded above by `cap`. -/
theorem backoffAt_le_cap (base cap attempt : Nat) :
    backoffAt base cap attempt ≤ cap :=
  Nat.min_le_left cap (base * 2 ^ attempt)

/-- Exponential backoff is monotonically non-decreasing in `attempt`. -/
theorem backoffAt_mono (base cap a b : Nat) (hle : a ≤ b) :
    backoffAt base cap a ≤ backoffAt base cap b := by
  unfold backoffAt
  have hpow : 2 ^ a ≤ 2 ^ b := Nat.pow_le_pow_right (by omega) hle
  have hmul : base * 2 ^ a ≤ base * 2 ^ b := Nat.mul_le_mul_left base hpow
  omega

/-- Cumulative backoff wait is monotonically non-decreasing in retry count. -/
theorem totalBackoffWait_mono (base cap a b : Nat) (hle : a ≤ b) :
    totalBackoffWait base cap a ≤ totalBackoffWait base cap b := by
  induction hle with
  | refl => exact Nat.le_refl _
  | @step m _ ih =>
    simp only [totalBackoffWait]
    omega

private theorem backoffAt_le_total_plus_base (base cap k : Nat) :
    backoffAt base cap k ≤ totalBackoffWait base cap k + base := by
  induction k with
  | zero =>
    simp only [backoffAt, totalBackoffWait, Nat.pow_zero, Nat.mul_one, Nat.zero_add]
    exact Nat.min_le_right cap base
  | succ n ih =>
    simp only [totalBackoffWait]
    by_cases hcap : cap ≤ base * 2 ^ n
    · have hnext : backoffAt base cap (n + 1) ≤ cap := Nat.min_le_left _ _
      have hcur : backoffAt base cap n = cap := Nat.min_eq_left hcap
      rw [hcur]
      omega
    · have hcur : backoffAt base cap n = base * 2 ^ n := Nat.min_eq_right (by omega)
      have hnext : backoffAt base cap (n + 1) ≤ base * 2 ^ (n + 1) := Nat.min_le_right _ _
      have hdbl : base * 2 ^ (n + 1) = base * 2 ^ n + base * 2 ^ n := by
        rw [Nat.pow_succ, ← Nat.mul_assoc, Nat.mul_two]
      rw [hcur] at ih ⊢
      omega

/-- Bounded overshoot: if cumulative backoff has not yet reached `readyTime`, the next probe
completes strictly before `2 * readyTime + base` (for any `cap`). -/
theorem backoff_overshoot_lt (base cap k readyTime : Nat)
    (hbefore : totalBackoffWait base cap k < readyTime) :
    totalBackoffWait base cap (k + 1) < 2 * readyTime + base := by
  have hstep := backoffAt_le_total_plus_base base cap k
  simp only [totalBackoffWait]
  omega

/-- Lifecycle state of the node's GPU energy meter daemon/handle. -/
inductive WarmMeterState where
  | off
  | active
  | warmIdle (idleMs : Nat)
  deriving DecidableEq, Repr

/-- Tracked warm-meter state paired with cumulative `nvmlInit` spawn count and idle keepalive. -/
structure MeterTracker where
  state : WarmMeterState
  spawns : Nat
  keepaliveMs : Nat
  deriving DecidableEq, Repr

/-- Cold initial meter state with zero spawns. -/
def MeterTracker.init (keepaliveMs : Nat) : MeterTracker :=
  { state := .off, spawns := 0, keepaliveMs := keepaliveMs }

/-- Start a GPU step, reusing a warm-idle meter without spawning a new handle. -/
def MeterTracker.startGpuStep (m : MeterTracker) : MeterTracker :=
  match m.state with
  | .off => { m with state := .active, spawns := m.spawns + 1 }
  | .active => m
  | .warmIdle _ => { m with state := .active }

/-- Finish a GPU step, transitioning `.active` into `.warmIdle 0` instead of tearing down. -/
def MeterTracker.finishGpuStep (m : MeterTracker) : MeterTracker :=
  match m.state with
  | .active => { m with state := .warmIdle 0 }
  | other => { m with state := other }

/-- Advance idle time while warm; reaching or exceeding `keepaliveMs` shuts the meter `.off`. -/
def MeterTracker.advanceIdle (m : MeterTracker) (elapsedMs : Nat) : MeterTracker :=
  match m.state with
  | .warmIdle prev =>
    let total := prev + elapsedMs
    if total ≥ m.keepaliveMs then { m with state := .off }
    else { m with state := .warmIdle total }
  | other => { m with state := other }

/-- Run `steps` sequential GPU steps separated by `gapMs` idle intervals. -/
def runBackToBackSteps (m : MeterTracker) (gapMs : Nat) : Nat → MeterTracker
  | 0 => m
  | k + 1 =>
    let after := m.startGpuStep.finishGpuStep
    match k with
    | 0 => after
    | _ => runBackToBackSteps (after.advanceIdle gapMs) gapMs k

private theorem runBackToBack_from_warm (m : MeterTracker) (gapMs rem : Nat)
    (hwarm : ∃ prev, m.state = .warmIdle prev)
    (hgap : gapMs < m.keepaliveMs)
    (hrem : 1 ≤ rem) :
    (runBackToBackSteps m gapMs rem).spawns = m.spawns ∧
      (runBackToBackSteps m gapMs rem).state = .warmIdle 0 ∧
      (runBackToBackSteps m gapMs rem).keepaliveMs = m.keepaliveMs := by
  induction rem generalizing m with
  | zero => omega
  | succ k ih =>
    obtain ⟨prev, hprev⟩ := hwarm
    have hafter : m.startGpuStep.finishGpuStep = { m with state := .warmIdle 0 } := by
      unfold MeterTracker.startGpuStep MeterTracker.finishGpuStep
      rw [hprev]
    cases k with
    | zero =>
      simp only [runBackToBackSteps, hafter, and_self]
    | succ j =>
      simp only [runBackToBackSteps, hafter]
      have hadv :
          ({ m with state := .warmIdle 0 } : MeterTracker).advanceIdle gapMs =
            { m with state := .warmIdle gapMs } := by
        unfold MeterTracker.advanceIdle
        dsimp only
        have hlt : ¬ (0 + gapMs ≥ m.keepaliveMs) := by omega
        rw [ite_eq_right hlt, Nat.zero_add]
      rw [hadv]
      exact ih { m with state := .warmIdle gapMs } ⟨gapMs, rfl⟩ hgap (by omega)

/-- Running `steps ≥ 1` back-to-back GPU steps with inter-step gap strictly below `keepaliveMs`
incurs exactly `1` meter spawn. -/
theorem warm_meter_back_to_back_single_spawn (keepaliveMs gapMs steps : Nat)
    (hgap : gapMs < keepaliveMs) (hsteps : 1 ≤ steps) :
    (runBackToBackSteps (MeterTracker.init keepaliveMs) gapMs steps).spawns = 1 := by
  cases steps with
  | zero => omega
  | succ k =>
    have hfirst :
        (MeterTracker.init keepaliveMs).startGpuStep.finishGpuStep =
          { state := .warmIdle 0, spawns := 1, keepaliveMs := keepaliveMs } := rfl
    cases k with
    | zero =>
      simp only [runBackToBackSteps, hfirst]
    | succ j =>
      simp only [runBackToBackSteps, hfirst]
      have hadv :
          ({ state := .warmIdle 0, spawns := 1, keepaliveMs := keepaliveMs } :
            MeterTracker).advanceIdle gapMs =
            { state := .warmIdle gapMs, spawns := 1, keepaliveMs := keepaliveMs } := by
        unfold MeterTracker.advanceIdle
        dsimp only
        have hlt : ¬ (0 + gapMs ≥ keepaliveMs) := by omega
        rw [ite_eq_right hlt, Nat.zero_add]
      rw [hadv]
      exact (runBackToBack_from_warm
        { state := .warmIdle gapMs, spawns := 1, keepaliveMs := keepaliveMs }
        gapMs (j + 1) ⟨gapMs, rfl⟩ hgap (by omega)).1

/-- Warm keepalive saves `steps - 1` `nvmlInit` spawns compared to immediate per-step teardown. -/
theorem warm_meter_saves_spawns (keepaliveMs gapMs steps : Nat)
    (hgap : gapMs < keepaliveMs) (hsteps : 1 ≤ steps) :
    (runBackToBackSteps (MeterTracker.init keepaliveMs) gapMs steps).spawns + (steps - 1) =
      steps := by
  rw [warm_meter_back_to_back_single_spawn keepaliveMs gapMs steps hgap hsteps]
  omega

/-- Waiting at least `keepaliveMs` in `.warmIdle` deterministically transitions the meter `.off`. -/
theorem idle_ge_keepalive_turns_off (m : MeterTracker) (prev elapsedMs : Nat)
    (hwarm : m.state = .warmIdle prev) (hge : m.keepaliveMs ≤ prev + elapsedMs) :
    (m.advanceIdle elapsedMs).state = .off := by
  unfold MeterTracker.advanceIdle
  rw [hwarm]
  dsimp only
  rw [ite_eq_left hge]

-- Concrete attribution, stranger-discount, backoff, and warm-meter witnesses.
private example :
    let procs : List ProcObs :=
      [ { owner := some 1, weight := 30, fullInterval := true }
      , { owner := some 2, weight := 20, fullInterval := true }
      , { owner := none, weight := 50, fullInterval := true }
      , { owner := some 3, weight := 10, fullInterval := false } ]
    attributedMj 110 1 procs = 30 ∧
      attributedMj 110 2 procs = 20 ∧
      attributedMj 110 3 procs = 0 ∧
      attributedIntervalMj 100 50 1000 1 procs = 0 ∧
      backoffAt 2 500 0 = 2 ∧
      backoffAt 2 500 4 = 32 ∧
      backoffAt 2 500 10 = 500 ∧
      (runBackToBackSteps (MeterTracker.init 15000) 500 5).spawns = 1 ∧
      (((runBackToBackSteps (MeterTracker.init 15000) 500 5).advanceIdle 15000).state = .off) := by
  decide

end Purr.SharedGpuAndFastBootOpt
