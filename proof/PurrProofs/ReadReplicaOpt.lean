/-!
# Read replicas, client read-your-writes routing, planned-start cache, and shared frames

Formalizes three cooperating read-path mechanisms:

1. Monotonic `ReadReplica` snapshot publication and causal `ReadBarrier` fencing
   (`crates/ctld/src/replica.rs`).
2. Client `ReadRouter` health tracking, round-robin selection, and causal read-your-writes
   fallback to the primary (`crates/cli/src/read_route.rs`), together with `selectReadTarget`.
3. `ReadBatch` planned-start cache soundness with `cx.planned == sched.planned` and
   same-second reuse for time-independent pending listings (`crates/ctld/src/reader.rs`),
   plus the `4 MiB` / `16`-answer-bounded zero-copy `owe_shared_frame` path
   (`crates/ctld/src/requests.rs`).

Main declarations:
- `ReadReplica.publish_ignores_stale_or_duplicate`
- `ReadReplica.publish_strictly_advances`
- `ReadReplica.publishAll_seq_monotone`
- `ReadReplica.query_sound_at_barrier`
- `ReadReplica.query_stale_fenced`
- `ReadReplica.stats_conservation`
- `ReadRouter.pick_never_selects_unhealthy`
- `ReadRouter.pick_primary_when_all_unhealthy`
- `ReadRouter.executeWithFallback_read_your_writes`
- `selectReadTarget_within_staleness_or_primary`
- `readBatch_planned_cache_exact`
- `refuted_cache_without_planned_eq`
- `sharedFrame_cap_bounded`
-/

namespace Purr.ReadReplicaOpt

/-! ## 1. Monotonic `ReadReplica` snapshot publication and `ReadBarrier` fencing -/

/-- Error returned when a replica cannot satisfy a query's causal `ReadBarrier`. -/
inductive ReplicaError where
  | notReady
  | stale (minSeq haveSeq : Nat)
  deriving DecidableEq, Repr

/-- Follower holding at most one immutable snapshot at a monotonic log sequence. -/
structure ReadReplica (σ : Type) where
  current : Option (Nat × σ)
  queriesServed : Nat
  barrierRejections : Nat
  deriving Repr

/-- Initial replica state with no published snapshot and zeroed counters. -/
def ReadReplica.empty {σ : Type} : ReadReplica σ :=
  { current := none, queriesServed := 0, barrierRejections := 0 }

/-- Current published sequence, or `none` before the first snapshot. -/
def ReadReplica.seq {σ : Type} (rep : ReadReplica σ) : Option Nat :=
  rep.current.map Prod.fst

/-- Publish `(seq, st)` if strictly newer than the current snapshot sequence. -/
def ReadReplica.publish {σ : Type} (rep : ReadReplica σ) (seq : Nat) (st : σ) :
    ReadReplica σ × Bool :=
  match rep.current with
  | some (curSeq, _) =>
    if seq ≤ curSeq then (rep, false)
    else ({ rep with current := some (seq, st) }, true)
  | none => ({ rep with current := some (seq, st) }, true)

/-- Deliver an arbitrary (possibly out-of-order) sequence of snapshots. -/
def ReadReplica.publishAll {σ : Type} (rep : ReadReplica σ) : List (Nat × σ) → ReadReplica σ
  | [] => rep
  | (seq, st) :: rest => (rep.publish seq st).1.publishAll rest

/-- Run a read-only query after enforcing `minSeq` against the replica snapshot sequence. -/
def ReadReplica.query {σ α : Type} (rep : ReadReplica σ) (minSeq : Nat) (f : σ → Nat → α) :
    ReadReplica σ × Except ReplicaError (Nat × α) :=
  match rep.current with
  | none =>
    ({ rep with barrierRejections := rep.barrierRejections + 1 }, .error .notReady)
  | some (s, st) =>
    if s < minSeq then
      ({ rep with barrierRejections := rep.barrierRejections + 1 }, .error (.stale minSeq s))
    else
      ({ rep with queriesServed := rep.queriesServed + 1 }, .ok (s, f st s))

theorem ReadReplica.publish_ignores_stale_or_duplicate {σ : Type} {rep : ReadReplica σ}
    {curSeq seq : Nat} {curSt st : σ}
    (hcur : rep.current = some (curSeq, curSt)) (hle : seq ≤ curSeq) :
    (rep.publish seq st).2 = false ∧ (rep.publish seq st).1 = rep := by
  simp [ReadReplica.publish, hcur, hle]

theorem ReadReplica.publish_strictly_advances {σ : Type} {rep : ReadReplica σ}
    {seq : Nat} {st : σ}
    (hacc : (rep.publish seq st).2 = true) :
    (rep.publish seq st).1.current = some (seq, st) ∧
      ∀ {curSeq : Nat}, rep.seq = some curSeq → curSeq < seq := by
  cases hcur : rep.current with
  | none =>
    refine ⟨by simp [ReadReplica.publish, hcur], ?_⟩
    intro curSeq hseq
    simp [ReadReplica.seq, hcur] at hseq
  | some pair =>
    obtain ⟨curSeq, curSt⟩ := pair
    by_cases hle : seq ≤ curSeq
    · simp [ReadReplica.publish, hcur, hle] at hacc
    · refine ⟨by simp [ReadReplica.publish, hcur, hle], ?_⟩
      intro c hseq
      simp [ReadReplica.seq, hcur] at hseq
      omega

theorem ReadReplica.publish_preserves_stats {σ : Type} (rep : ReadReplica σ)
    (seq : Nat) (st : σ) :
    (rep.publish seq st).1.queriesServed = rep.queriesServed ∧
      (rep.publish seq st).1.barrierRejections = rep.barrierRejections := by
  cases hcur : rep.current with
  | none => simp [ReadReplica.publish, hcur]
  | some pair =>
    by_cases hle : seq ≤ pair.1 <;> simp [ReadReplica.publish, hcur, hle]

theorem ReadReplica.publish_seq_monotone {σ : Type} (rep : ReadReplica σ)
    (seq : Nat) (st : σ) {curSeq : Nat} (hcur : rep.seq = some curSeq) :
    ∃ nextSeq, (rep.publish seq st).1.seq = some nextSeq ∧ curSeq ≤ nextSeq := by
  cases hc : rep.current with
  | none => simp [ReadReplica.seq, hc] at hcur
  | some pair =>
    obtain ⟨c, cst⟩ := pair
    simp [ReadReplica.seq, hc] at hcur
    subst hcur
    by_cases hle : seq ≤ c
    · exact ⟨c, by simp [ReadReplica.publish, ReadReplica.seq, hc, hle], Nat.le_refl c⟩
    · exact ⟨seq, by simp [ReadReplica.publish, ReadReplica.seq, hc, hle], by omega⟩

theorem ReadReplica.publishAll_seq_monotone {σ : Type} (rep : ReadReplica σ)
    (deliveries : List (Nat × σ)) {curSeq : Nat} (hcur : rep.seq = some curSeq) :
    ∃ nextSeq, (rep.publishAll deliveries).seq = some nextSeq ∧ curSeq ≤ nextSeq := by
  induction deliveries generalizing rep curSeq with
  | nil => exact ⟨curSeq, hcur, Nat.le_refl curSeq⟩
  | cons head tail ih =>
    obtain ⟨s, st⟩ := head
    obtain ⟨midSeq, hmid, hle1⟩ := rep.publish_seq_monotone s st hcur
    obtain ⟨endSeq, hend, hle2⟩ := ih (rep.publish s st).1 hmid
    exact ⟨endSeq, hend, Nat.le_trans hle1 hle2⟩

theorem ReadReplica.publishAll_strictly_advances_if_higher {σ : Type} (rep : ReadReplica σ)
    (deliveries : List (Nat × σ)) {curSeq : Nat} (hcur : rep.seq = some curSeq)
    (hhigh : ∃ d ∈ deliveries, curSeq < d.1) :
    ∃ nextSeq, (rep.publishAll deliveries).seq = some nextSeq ∧ curSeq < nextSeq := by
  induction deliveries generalizing rep curSeq with
  | nil =>
    obtain ⟨_, hmem, _⟩ := hhigh
    cases hmem
  | cons head tail ih =>
    obtain ⟨s, st⟩ := head
    obtain ⟨midSeq, hmid, hle1⟩ := rep.publish_seq_monotone s st hcur
    obtain ⟨d, hdMem, hlt⟩ := hhigh
    cases hdMem with
    | head =>
      have hmidLt : curSeq < midSeq := by
        cases hc : rep.current with
        | none => simp [ReadReplica.seq, hc] at hcur
        | some pair =>
          obtain ⟨c, _⟩ := pair
          simp [ReadReplica.seq, hc] at hcur
          subst hcur
          have hnotle : ¬ s ≤ c := by omega
          simp [ReadReplica.publish, ReadReplica.seq, hc, hnotle] at hmid
          omega
      obtain ⟨endSeq, hend, hle2⟩ :=
        ReadReplica.publishAll_seq_monotone (rep.publish s st).1 tail hmid
      exact ⟨endSeq, hend, Nat.lt_of_lt_of_le hmidLt hle2⟩
    | tail _ htail =>
      by_cases hstep : curSeq < midSeq
      · obtain ⟨endSeq, hend, hle2⟩ :=
          ReadReplica.publishAll_seq_monotone (rep.publish s st).1 tail hmid
        exact ⟨endSeq, hend, Nat.lt_of_lt_of_le hstep hle2⟩
      · have heq : midSeq = curSeq := by omega
        subst heq
        exact ih (rep.publish s st).1 hmid ⟨d, htail, hlt⟩

theorem ReadReplica.query_preserves_current {σ α : Type} (rep : ReadReplica σ)
    (minSeq : Nat) (f : σ → Nat → α) :
    (rep.query minSeq f).1.current = rep.current := by
  cases hcur : rep.current with
  | none => simp [ReadReplica.query, hcur]
  | some pair =>
    by_cases hlt : pair.1 < minSeq <;> simp [ReadReplica.query, hcur, hlt]

theorem ReadReplica.query_sound_at_barrier {σ α : Type} {rep : ReadReplica σ}
    {minSeq s : Nat} {f : σ → Nat → α} {v : α}
    (hok : (rep.query minSeq f).2 = .ok (s, v)) :
    minSeq ≤ s ∧ ∃ st, rep.current = some (s, st) ∧ v = f st s := by
  cases hcur : rep.current with
  | none => simp [ReadReplica.query, hcur] at hok
  | some pair =>
    obtain ⟨haveSeq, st⟩ := pair
    by_cases hlt : haveSeq < minSeq
    · simp [ReadReplica.query, hcur, hlt] at hok
    · simp [ReadReplica.query, hcur, hlt] at hok
      obtain ⟨rfl, rfl⟩ := hok
      exact ⟨by omega, st, rfl, rfl⟩

theorem ReadReplica.query_stale_fenced {σ α : Type} {rep : ReadReplica σ}
    {minSeq : Nat} {f : σ → Nat → α}
    (hbad : rep.current = none ∨ ∃ s st, rep.current = some (s, st) ∧ s < minSeq) :
    (∃ err, (rep.query minSeq f).2 = .error err) ∧
      (rep.query minSeq f).1.barrierRejections = rep.barrierRejections + 1 ∧
      (rep.query minSeq f).1.queriesServed = rep.queriesServed := by
  rcases hbad with hnone | ⟨s, st, hsome, hlt⟩
  · simp [ReadReplica.query, hnone]
  · simp [ReadReplica.query, hsome, hlt]

theorem ReadReplica.stats_conservation {σ α : Type} (rep : ReadReplica σ)
    (minSeq : Nat) (f : σ → Nat → α) :
    (rep.query minSeq f).1.queriesServed + (rep.query minSeq f).1.barrierRejections =
      rep.queriesServed + rep.barrierRejections + 1 := by
  cases hcur : rep.current with
  | none =>
    simp [ReadReplica.query, hcur]
    omega
  | some pair =>
    by_cases hlt : pair.1 < minSeq <;> simp [ReadReplica.query, hcur, hlt] <;> omega

-- Concrete negative/positive witness mirroring `replica::tests`.
private example :
    let r0 : ReadReplica Nat := ReadReplica.empty
    let r1 := (r0.publish 10 42).1
    let stalePub := r1.publish 9 99
    let dupPub := r1.publish 10 100
    let fenced := r1.query 11 (fun st _ => st)
    let r2 := (r1.publish 12 77).1
    let served := r2.query 11 (fun st _ => st)
    (r0.query 0 (fun st _ => st)).2 = .error .notReady ∧
      stalePub.2 = false ∧
      stalePub.1.current = some (10, 42) ∧
      dupPub.2 = false ∧
      fenced.2 = .error (.stale 11 10) ∧
      fenced.1.barrierRejections = 1 ∧
      fenced.1.queriesServed = 0 ∧
      served.2 = .ok (12, 77) ∧
      served.1.queriesServed = 1 :=
  ⟨rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl⟩

/-! ## 2. Client `ReadRouter` health tracking and causal read-your-writes fallback -/

/-- Query routing target selected by `ReadRouter.pick`. -/
inductive RouteTarget where
  | primary
  | replica (idx : Nat)
  deriving DecidableEq, Repr

/-- Client-side round-robin replica router with per-replica health tracking. -/
structure ReadRouter where
  numReplicas : Nat
  healthy : List Bool
  cursor : Nat
  deriving DecidableEq, Repr

/-- True iff replica `idx` is marked healthy in `r.healthy`. -/
def ReadRouter.isHealthy (r : ReadRouter) (idx : Nat) : Bool :=
  r.healthy.getD idx false

/-- Count of healthy replicas in `[0, r.numReplicas)`. -/
def ReadRouter.healthyCount (r : ReadRouter) : Nat :=
  (r.healthy.take r.numReplicas).count true

/-- Scan at most `remaining` slots starting at `start` (modulo `r.numReplicas`). -/
def findHealthy (r : ReadRouter) (start : Nat) : Nat → Option Nat
  | 0 => none
  | remaining + 1 =>
    let idx := start % r.numReplicas
    if r.isHealthy idx then some idx
    else findHealthy r (idx + 1) remaining

/-- Pick the next healthy replica round-robin, or fall back to `.primary`. -/
def ReadRouter.pick (r : ReadRouter) : RouteTarget × ReadRouter :=
  if r.numReplicas = 0 then
    (.primary, r)
  else
    match findHealthy r (r.cursor % r.numReplicas) r.numReplicas with
    | some idx => (.replica idx, { r with cursor := (idx + 1) % r.numReplicas })
    | none => (.primary, r)

/-- Mark replica `idx` unhealthy after a failed or stale attempt. -/
def ReadRouter.markUnhealthy (r : ReadRouter) (idx : Nat) : ReadRouter :=
  { r with healthy := r.healthy.set idx false }

/-- Mark all `r.numReplicas` replicas healthy again. -/
def ReadRouter.recoverAll (r : ReadRouter) : ReadRouter :=
  { r with healthy := List.replicate r.numReplicas true }

private theorem findHealthy_sound {r : ReadRouter} {start remaining idx : Nat}
    (hpos : 0 < r.numReplicas)
    (hfound : findHealthy r start remaining = some idx) :
    idx < r.numReplicas ∧ r.isHealthy idx = true := by
  induction remaining generalizing start with
  | zero => simp [findHealthy] at hfound
  | succ k ih =>
    unfold findHealthy at hfound
    by_cases hh : r.isHealthy (start % r.numReplicas) = true
    · simp [hh] at hfound
      subst hfound
      exact ⟨Nat.mod_lt start hpos, hh⟩
    · simp [hh] at hfound
      exact ih hfound

private theorem findHealthy_none_of_all_unhealthy {r : ReadRouter}
    (start remaining : Nat) (hpos : 0 < r.numReplicas)
    (hall : ∀ idx, idx < r.numReplicas → r.isHealthy idx = false) :
    findHealthy r start remaining = none := by
  induction remaining generalizing start with
  | zero => rfl
  | succ k ih =>
    unfold findHealthy
    have hf : r.isHealthy (start % r.numReplicas) = false :=
      hall (start % r.numReplicas) (Nat.mod_lt start hpos)
    simp [hf, ih]

theorem ReadRouter.pick_never_selects_unhealthy {r r' : ReadRouter} {idx : Nat}
    (hp : r.pick = (.replica idx, r')) :
    idx < r.numReplicas ∧ r.isHealthy idx = true := by
  unfold ReadRouter.pick at hp
  by_cases hz : r.numReplicas = 0
  · simp [hz] at hp
  · simp [hz] at hp
    cases hf : findHealthy r (r.cursor % r.numReplicas) r.numReplicas with
    | none => simp [hf] at hp
    | some j =>
      simp [hf] at hp
      obtain ⟨rfl, _⟩ := hp
      exact findHealthy_sound (Nat.pos_of_ne_zero hz) hf

theorem ReadRouter.pick_primary_when_all_unhealthy {r : ReadRouter}
    (hall : ∀ idx, idx < r.numReplicas → r.isHealthy idx = false) :
    r.pick = (.primary, r) := by
  unfold ReadRouter.pick
  by_cases hz : r.numReplicas = 0
  · simp [hz]
  · simp [hz]
    rw [findHealthy_none_of_all_unhealthy _ _ (Nat.pos_of_ne_zero hz) hall]

theorem ReadRouter.pick_primary_when_empty {r : ReadRouter} (hz : r.numReplicas = 0) :
    r.pick = (.primary, r) := by
  simp [ReadRouter.pick, hz]

private theorem count_true_take_set_false_lt (xs : List Bool) (n idx : Nat)
    (hlt : idx < n) (htrue : xs.getD idx false = true) :
    ((xs.set idx false).take n).count true + 1 = (xs.take n).count true := by
  induction xs generalizing n idx with
  | nil => simp [List.getD] at htrue
  | cons x rest ih =>
    cases n with
    | zero => omega
    | succ m =>
      cases idx with
      | zero =>
        simp [List.getD] at htrue
        subst htrue
        simp [List.set, List.take]
      | succ j =>
        simp [List.getD] at htrue
        have hjm : j < m := by omega
        have hrec := ih m j hjm htrue
        simp [List.set, List.take, List.count_cons]
        omega

private theorem healthyCount_le_numReplicas (r : ReadRouter) :
    r.healthyCount ≤ r.numReplicas := by
  unfold ReadRouter.healthyCount
  calc
    (r.healthy.take r.numReplicas).count true ≤ (r.healthy.take r.numReplicas).length :=
      List.count_le_length
    _ ≤ r.numReplicas := List.length_take_le r.numReplicas r.healthy

private theorem markUnhealthy_decreases_healthyCount {r : ReadRouter} {idx : Nat}
    (hlt : idx < r.numReplicas) (hh : r.isHealthy idx = true) :
    (r.markUnhealthy idx).healthyCount + 1 = r.healthyCount := by
  unfold ReadRouter.markUnhealthy ReadRouter.healthyCount
  exact count_true_take_set_false_lt r.healthy r.numReplicas idx hlt hh

private theorem pick_preserves_shape {r r' : ReadRouter} {t : RouteTarget}
    (hp : r.pick = (t, r')) :
    r'.numReplicas = r.numReplicas ∧ r'.healthy = r.healthy := by
  unfold ReadRouter.pick at hp
  by_cases hz : r.numReplicas = 0
  · simp [hz] at hp
    rw [← hp.2]
    exact ⟨rfl, rfl⟩
  · simp [hz] at hp
    cases hf : findHealthy r (r.cursor % r.numReplicas) r.numReplicas with
    | none =>
      simp [hf] at hp
      rw [← hp.2]
      exact ⟨rfl, rfl⟩
    | some j =>
      simp [hf] at hp
      rw [← hp.2]
      exact ⟨rfl, rfl⟩

/-- Fuel-bounded causal retry loop against `replicas` with fallback to primary. -/
def executeWithFallbackLoop {σ α : Type}
    (router : ReadRouter)
    (replicas : List (ReadReplica σ))
    (primarySeq : Nat)
    (primaryState : σ)
    (minSeq : Nat)
    (f : σ → Nat → α) :
    Nat → ReadRouter × List (ReadReplica σ) × Except ReplicaError (Nat × α)
  | 0 => (router, replicas, .error .notReady)
  | fuel + 1 =>
    let (target, router') := router.pick
    match target with
    | .primary =>
      if primarySeq < minSeq then
        (router', replicas, .error (.stale minSeq primarySeq))
      else
        (router', replicas, .ok (primarySeq, f primaryState primarySeq))
    | .replica idx =>
      match replicas[idx]? with
      | none =>
        executeWithFallbackLoop (router'.markUnhealthy idx) replicas
          primarySeq primaryState minSeq f fuel
      | some rep =>
        let (rep', res) := rep.query minSeq f
        let replicas' := replicas.set idx rep'
        match res with
        | .ok (s, v) => (router', replicas', .ok (s, v))
        | .error _ =>
          executeWithFallbackLoop (router'.markUnhealthy idx) replicas'
            primarySeq primaryState minSeq f fuel

/-- Execute a read with barrier `minSeq`, marking lagging replicas unhealthy and falling back
to the primary if needed. -/
def ReadRouter.executeWithFallback {σ α : Type}
    (router : ReadRouter)
    (replicas : List (ReadReplica σ))
    (primarySeq : Nat)
    (primaryState : σ)
    (minSeq : Nat)
    (f : σ → Nat → α) :
    ReadRouter × List (ReadReplica σ) × Except ReplicaError (Nat × α) :=
  executeWithFallbackLoop router replicas primarySeq primaryState minSeq f (router.numReplicas + 1)

private theorem set_preserves_current {σ : Type} (replicas : List (ReadReplica σ))
    (idx : Nat) (rep rep' : ReadReplica σ)
    (hget : replicas[idx]? = some rep) (hcur : rep'.current = rep.current) :
    ∀ (i : Nat) (r' : ReadReplica σ), (replicas.set idx rep')[i]? = some r' →
      ∃ r : ReadReplica σ, replicas[i]? = some r ∧ r'.current = r.current := by
  intro i r' hset
  by_cases hi : idx = i
  · subst hi
    have hlt : idx < replicas.length := (List.getElem?_eq_some_iff.mp hget).1
    rw [List.getElem?_set_self hlt] at hset
    simp at hset
    subst hset
    exact ⟨rep, hget, hcur⟩
  · rw [List.getElem?_set_ne hi] at hset
    exact ⟨r', hset, rfl⟩

private theorem executeWithFallbackLoop_sound {σ α : Type}
    (fuel : Nat) (router : ReadRouter) (replicas : List (ReadReplica σ))
    (primarySeq : Nat) (primaryState : σ) (minSeq : Nat) (f : σ → Nat → α)
    (hprim : minSeq ≤ primarySeq)
    (hfuel : router.healthyCount < fuel) :
    ∃ s v,
      (executeWithFallbackLoop router replicas primarySeq primaryState minSeq f fuel).2.2 =
        .ok (s, v) ∧
      minSeq ≤ s ∧
      ((s = primarySeq ∧ v = f primaryState primarySeq) ∨
        ∃ (idx : Nat) (rep : ReadReplica σ) (st : σ),
          replicas[idx]? = some rep ∧
          rep.current = some (s, st) ∧
          v = f st s) := by
  induction fuel generalizing router replicas with
  | zero => omega
  | succ k ih =>
    unfold executeWithFallbackLoop
    cases hp : router.pick with
    | mk target router' =>
      obtain ⟨hnum', hheal'⟩ := pick_preserves_shape hp
      have hcount' : router'.healthyCount = router.healthyCount := by
        simp [ReadRouter.healthyCount, hnum', hheal']
      cases target with
      | primary =>
        have hnotlt : ¬ primarySeq < minSeq := by omega
        simp only [hnotlt, ite_false]
        exact ⟨primarySeq, f primaryState primarySeq, rfl, hprim, Or.inl ⟨rfl, rfl⟩⟩
      | replica idx =>
        obtain ⟨hidxLt, hidxHealthy⟩ := router.pick_never_selects_unhealthy hp
        have hdec : (router'.markUnhealthy idx).healthyCount + 1 = router.healthyCount := by
          have hlt' : idx < router'.numReplicas := hnum'.symm ▸ hidxLt
          have hh' : router'.isHealthy idx = true := by
            simp [ReadRouter.isHealthy, hheal']
            exact hidxHealthy
          rw [← hcount']
          exact markUnhealthy_decreases_healthyCount hlt' hh'
        have hfuelNext : (router'.markUnhealthy idx).healthyCount < k := by omega
        cases hget : replicas[idx]? with
        | none =>
          simp only [hget]
          exact ih (router'.markUnhealthy idx) replicas hfuelNext
        | some rep =>
          simp only [hget]
          cases hq : rep.query minSeq f with
          | mk rep' res =>
            cases res with
            | ok pair =>
              obtain ⟨s, v⟩ := pair
              have hresEq : (rep.query minSeq f).2 = .ok (s, v) := by simp [hq]
              obtain ⟨hle, st, hcur, hv⟩ := ReadReplica.query_sound_at_barrier hresEq
              exact ⟨s, v, rfl, hle, Or.inr ⟨idx, rep, st, hget, hcur, hv⟩⟩
            | error err =>
              have hcurEq : rep'.current = rep.current := by
                have := rep.query_preserves_current minSeq f
                simp [hq] at this
                exact this
              obtain ⟨s, v, hok, hle, hor⟩ :=
                ih (router'.markUnhealthy idx) (replicas.set idx rep') hfuelNext
              refine ⟨s, v, hok, hle, ?_⟩
              rcases hor with hprimCase | ⟨j, r', st, hj, hjcur, hjv⟩
              · exact Or.inl hprimCase
              · obtain ⟨rOrig, hrOrig, hrCur⟩ :=
                  set_preserves_current replicas idx rep rep' hget hcurEq j r' hj
                exact Or.inr ⟨j, rOrig, st, hrOrig, hrCur.symm.trans hjcur, hjv⟩

theorem ReadRouter.executeWithFallback_read_your_writes {σ α : Type}
    (router : ReadRouter) (replicas : List (ReadReplica σ))
    (primarySeq : Nat) (primaryState : σ) (minSeq : Nat) (f : σ → Nat → α)
    (hprim : minSeq ≤ primarySeq) :
    ∃ s v,
      (router.executeWithFallback replicas primarySeq primaryState minSeq f).2.2 = .ok (s, v) ∧
      minSeq ≤ s ∧
      ((s = primarySeq ∧ v = f primaryState primarySeq) ∨
        ∃ (idx : Nat) (rep : ReadReplica σ) (st : σ),
          replicas[idx]? = some rep ∧
          rep.current = some (s, st) ∧
          v = f st s) := by
  have hlt : router.healthyCount < router.numReplicas + 1 :=
    Nat.lt_succ_of_le (healthyCount_le_numReplicas router)
  exact executeWithFallbackLoop_sound (router.numReplicas + 1) router replicas
    primarySeq primaryState minSeq f hprim hlt

-- Concrete read-your-writes fallback witnesses:
-- 1) Lagging replica (seq 5 < barrier 8) is marked unhealthy and primary (seq 10) answers.
-- 2) Fresh replica (seq 10 ≥ barrier 8) answers directly without touching primary.
private example :
    let lagging : ReadReplica Nat :=
      { current := some (5, 50), queriesServed := 0, barrierRejections := 0 }
    let fresh : ReadReplica Nat :=
      { current := some (10, 100), queriesServed := 0, barrierRejections := 0 }
    let router : ReadRouter := { numReplicas := 1, healthy := [true], cursor := 0 }
    let fallback := router.executeWithFallback [lagging] 10 999 8 (fun st _ => st)
    let direct := router.executeWithFallback [fresh] 10 999 8 (fun st _ => st)
    fallback.2.2 = .ok (10, 999) ∧
      fallback.1.isHealthy 0 = false ∧
      direct.2.2 = .ok (10, 100) ∧
      direct.1.isHealthy 0 = true :=
  ⟨rfl, rfl, rfl, rfl⟩

/-- Candidate replica status for `select_read_target` (`crates/cli/src/read_route.rs`). -/
structure ReplicaStatus where
  endpoint : String
  seq : Nat
  deriving DecidableEq, Repr

/-- Selected endpoint metadata returned by `selectReadTarget`. -/
structure ReadTarget where
  endpoint : String
  isReplica : Bool
  lagSeq : Nat
  deriving DecidableEq, Repr

private def pickFreshest (best : Option ReplicaStatus) : List ReplicaStatus → Option ReplicaStatus
  | [] => best
  | r :: rest =>
    let next := match best with
      | none => some r
      | some b => if b.seq < r.seq then some r else some b
    pickFreshest next rest

/-- Select the freshest non-empty replica within `maxStalenessSeq` of `barrierSeq`,
otherwise fall back to `primary`. -/
def selectReadTarget (primary : String) (replicas : List ReplicaStatus)
    (barrierSeq maxStalenessSeq : Nat) : ReadTarget :=
  let eligible := replicas.filter fun r =>
    !r.endpoint.trimAscii.toString.isEmpty && barrierSeq - r.seq ≤ maxStalenessSeq
  match pickFreshest none eligible with
  | some r => { endpoint := r.endpoint, isReplica := true, lagSeq := barrierSeq - r.seq }
  | none => { endpoint := primary, isReplica := false, lagSeq := 0 }

private theorem pickFreshest_mem_or_init (best : Option ReplicaStatus) (xs : List ReplicaStatus)
    {chosen : ReplicaStatus} (h : pickFreshest best xs = some chosen) :
    best = some chosen ∨ chosen ∈ xs := by
  induction xs generalizing best with
  | nil => exact Or.inl h
  | cons r rest ih =>
    simp only [pickFreshest] at h
    cases best with
    | none =>
      rcases ih (some r) h with heq | hmem
      · simp at heq
        exact Or.inr (heq ▸ List.mem_cons_self)
      · exact Or.inr (List.mem_cons_of_mem r hmem)
    | some b =>
      by_cases hlt : b.seq < r.seq
      · simp only [hlt, ite_true] at h
        rcases ih (some r) h with heq | hmem
        · simp at heq
          exact Or.inr (heq ▸ List.mem_cons_self)
        · exact Or.inr (List.mem_cons_of_mem r hmem)
      · simp only [hlt, ite_false] at h
        rcases ih (some b) h with heq | hmem
        · exact Or.inl heq
        · exact Or.inr (List.mem_cons_of_mem r hmem)

theorem selectReadTarget_within_staleness_or_primary
    (primary : String) (replicas : List ReplicaStatus)
    (barrierSeq maxStalenessSeq : Nat) :
    let t := selectReadTarget primary replicas barrierSeq maxStalenessSeq
    (t.isReplica = false ∧ t.endpoint = primary ∧ t.lagSeq = 0) ∨
      (t.isReplica = true ∧ t.lagSeq ≤ maxStalenessSeq ∧
        ∃ r ∈ replicas, r.endpoint = t.endpoint ∧ t.lagSeq = barrierSeq - r.seq) := by
  unfold selectReadTarget
  dsimp only
  cases hp : pickFreshest none
      (replicas.filter fun r =>
        !r.endpoint.trimAscii.toString.isEmpty && barrierSeq - r.seq ≤ maxStalenessSeq) with
  | none =>
    exact Or.inl ⟨rfl, rfl, rfl⟩
  | some r =>
    have hmem := pickFreshest_mem_or_init none _ hp
    rcases hmem with hnone | hfilt
    · cases hnone
    · rw [List.mem_filter] at hfilt
      obtain ⟨hrMem, hcond⟩ := hfilt
      simp only [Bool.and_eq_true, decide_eq_true_eq] at hcond
      exact Or.inr ⟨rfl, hcond.2, r, hrMem, rfl, rfl⟩

/-! ## 3. `ReadBatch` planned-start cache and `4 MiB` zero-copy `owe_shared_frame` -/

/-- Coarse lifecycle state of a job row in the read snapshot. -/
inductive JobState where
  | pending
  | running
  | completed
  deriving DecidableEq, Repr

/-- Job snapshot row capturing every field inspected by `is_time_independent`. -/
structure JobRow where
  id : Nat
  state : JobState
  ownerUid : Nat
  scope : Option String
  startMs : Option Int
  endMs : Option Int
  beginMs : Option Int
  accrueTime : Option Int
  accrualSinceMs : Option Int
  deriving DecidableEq, Repr

/-- Authenticated viewer identity governing visibility and cache isolation. -/
structure Viewer where
  uid : Nat
  operator : Bool
  guest : Bool
  scope : Option String
  scopeOpened : Option Int
  scopedToken : Bool
  tenantOnly : Bool
  protocol : Nat
  deriving DecidableEq, Repr

/-- Query filter governing row selection. -/
structure JobFilter where
  brief : Bool
  jobIds : List Nat
  deriving DecidableEq, Repr

/-- Rendered per-job projection row. -/
structure JobViewRow where
  id : Nat
  state : JobState
  timeBucketSec : Int
  timeIndependent : Bool
  elapsedMs : Option Int
  beginReady : Bool
  accruedMs : Option Int
  deriving DecidableEq, Repr

/-- Rendered jobs view pairing visible rows with exact visible planned-start entries. -/
structure JobsView where
  rows : List JobViewRow
  planned : List (Nat × Int)
  deriving DecidableEq, Repr

/-- Scheduler/core state against which `ReadBatch.reusable` validates a cached snapshot. -/
structure SchedState where
  applied : Nat
  jobs : List JobRow
  layoutId : Nat
  planned : List (Nat × Int)
  outOfServiceEmpty : Bool
  reservationsEmpty : Bool
  deriving DecidableEq, Repr

/-- Snapshot batch and listing cache metadata (`crates/ctld/src/reader.rs`). -/
structure ReadBatch where
  applied : Nat
  jobs : List JobRow
  layoutId : Nat
  planned : List (Nat × Int)
  nodesEmpty : Bool
  reservationsEmpty : Bool
  cachedAtMs : Int
  timeIndependent : Bool
  deriving DecidableEq, Repr

/-- Matches `CachedListing::allows`: exact millisecond match, or same second bucket
when `timeIndependent = true`. -/
def ReadBatch.allows (b : ReadBatch) (nowMs : Int) : Bool :=
  b.cachedAtMs == nowMs || (b.timeIndependent && b.cachedAtMs / 1000 == nowMs / 1000)

/-- Upgraded `ReadBatch::reusable` requiring `b.planned == sched.planned` instead of
`b.planned.isEmpty`. -/
def ReadBatch.reusable (b : ReadBatch) (sched : SchedState) (layoutId : Nat)
    (nowMs : Int) : Bool :=
  b.allows nowMs &&
    b.applied == sched.applied &&
    b.jobs == sched.jobs &&
    b.layoutId == layoutId &&
    b.planned == sched.planned &&
    b.nodesEmpty &&
    sched.outOfServiceEmpty &&
    sched.reservationsEmpty

/-- Legacy/defective variant omitting `b.planned == sched.planned`. -/
def reusableWithoutPlannedEq (b : ReadBatch) (sched : SchedState) (layoutId : Nat)
    (nowMs : Int) : Bool :=
  b.allows nowMs &&
    b.applied == sched.applied &&
    b.jobs == sched.jobs &&
    b.layoutId == layoutId &&
    b.nodesEmpty &&
    sched.outOfServiceEmpty &&
    sched.reservationsEmpty

/-- Visibility predicate for a job row under `viewer`. -/
def visibleTo (viewer : Viewer) (job : JobRow) : Bool :=
  viewer.operator || job.ownerUid == viewer.uid ||
    match viewer.scope, job.scope with
    | some outer, some inner => outer == inner
    | none, _ => !viewer.tenantOnly
    | some _, none => false

/-- Selection predicate for a job row under `filter`. -/
def matchesFilter (filter : JobFilter) (job : JobRow) : Bool :=
  filter.jobIds.isEmpty || filter.jobIds.contains job.id

/-- Matches `is_time_independent` in `crates/ctld/src/reader.rs` per row. -/
def jobTimeIndependent (j : JobRow) : Bool :=
  j.state == .pending &&
    j.startMs.isNone &&
    j.endMs.isNone &&
    j.beginMs.isNone &&
    j.accrueTime.isNone &&
    j.accrualSinceMs.isNone

/-- Project one job row at `nowMs`. Time-independent pending rows depend only on
`nowMs / 1000`; all other rows observe exact `nowMs`. -/
def evalJobView (nowMs : Int) (j : JobRow) : JobViewRow :=
  { id := j.id
    state := j.state
    timeBucketSec := nowMs / 1000
    timeIndependent := jobTimeIndependent j
    elapsedMs := j.startMs.map (fun s => nowMs - s)
    beginReady := match j.beginMs with
      | none => true
      | some b => decide (b ≤ nowMs)
    accruedMs := j.accrualSinceMs.map (fun c => nowMs - c) }

/-- Project all visible jobs and their planned start timestamps at `nowMs`. -/
def evalJobsView (nowMs : Int) (jobs : List JobRow) (planned : List (Nat × Int))
    (viewer : Viewer) (filter : JobFilter) : JobsView :=
  let vis := jobs.filter (fun j => visibleTo viewer j && matchesFilter filter j)
  let visIds := vis.map JobRow.id
  { rows := vis.map (evalJobView nowMs)
    planned := planned.filter (fun p => visIds.contains p.1) }

/-- Matches `is_time_independent(cx, &view)` in `crates/ctld/src/reader.rs`. -/
def isTimeIndependent (b : ReadBatch) (view : JobsView) : Bool :=
  b.planned.isEmpty &&
    b.nodesEmpty &&
    view.planned.isEmpty &&
    view.rows.all (fun r => r.timeIndependent)

private theorem evalJobView_congr_same_second {t1 t2 : Int} {j : JobRow}
    (hb : t1 / 1000 = t2 / 1000) (hti : jobTimeIndependent j = true) :
    evalJobView t1 j = evalJobView t2 j := by
  unfold jobTimeIndependent at hti
  simp only [Bool.and_eq_true, Option.isNone_iff_eq_none] at hti
  obtain ⟨⟨⟨⟨⟨_, hstart⟩, _⟩, hbegin⟩, _⟩, hacc⟩ := hti
  simp [evalJobView, hb, hstart, hbegin, hacc]

theorem readBatch_reusable_iff (b : ReadBatch) (sched : SchedState) (layoutId : Nat)
    (nowMs : Int) :
    b.reusable sched layoutId nowMs = true ↔
      b.allows nowMs = true ∧
      b.applied = sched.applied ∧
      b.jobs = sched.jobs ∧
      b.layoutId = layoutId ∧
      b.planned = sched.planned ∧
      b.nodesEmpty = true ∧
      sched.outOfServiceEmpty = true ∧
      sched.reservationsEmpty = true := by
  simp [ReadBatch.reusable, Bool.and_eq_true, beq_iff_eq, and_assoc]

theorem readBatch_planned_cache_exact
    (b : ReadBatch) (sched : SchedState) (layoutId : Nat)
    (cachedViewer reqViewer : Viewer) (cachedFilter reqFilter : JobFilter)
    (nowMs : Int)
    (hreuse : b.reusable sched layoutId nowMs = true)
    (hviewer : cachedViewer = reqViewer)
    (hfilter : cachedFilter = reqFilter)
    (htiValid : b.timeIndependent = true →
      isTimeIndependent b
        (evalJobsView b.cachedAtMs b.jobs b.planned cachedViewer cachedFilter) = true) :
    evalJobsView b.cachedAtMs b.jobs b.planned cachedViewer cachedFilter =
      evalJobsView nowMs sched.jobs sched.planned reqViewer reqFilter := by
  obtain ⟨hallows, _, hjobs, _, hplanned, _, _, _⟩ :=
    (readBatch_reusable_iff b sched layoutId nowMs).mp hreuse
  subst hviewer
  subst hfilter
  rw [← hjobs, ← hplanned]
  unfold ReadBatch.allows at hallows
  simp only [Bool.or_eq_true, Bool.and_eq_true, beq_iff_eq] at hallows
  rcases hallows with heq | ⟨hti, hbucket⟩
  · subst heq
    rfl
  · have hvalid := htiValid hti
    unfold isTimeIndependent at hvalid
    simp only [Bool.and_eq_true, List.all_eq_true] at hvalid
    obtain ⟨_, hrows⟩ := hvalid
    unfold evalJobsView
    dsimp only
    congr 1
    apply List.map_congr_left
    intro j hj
    have hmem : evalJobView b.cachedAtMs j ∈
        (b.jobs.filter (fun x => visibleTo cachedViewer x && matchesFilter cachedFilter x)).map
          (evalJobView b.cachedAtMs) :=
      List.mem_map_of_mem hj
    have hjTi : jobTimeIndependent j = true := by
      have := hrows (evalJobView b.cachedAtMs j) hmem
      simpa [evalJobView] using this
    exact evalJobView_congr_same_second hbucket hjTi

/-- Lookup wrapper enforcing exact viewer, filter, and `reusable` guards. -/
def lookupCached (b : ReadBatch) (sched : SchedState) (layoutId : Nat)
    (cachedViewer reqViewer : Viewer) (cachedFilter reqFilter : JobFilter)
    (nowMs : Int) : Option JobsView :=
  if cachedViewer == reqViewer && cachedFilter == reqFilter &&
      b.reusable sched layoutId nowMs then
    some (evalJobsView b.cachedAtMs b.jobs b.planned cachedViewer cachedFilter)
  else
    none

theorem lookupCached_sound (b : ReadBatch) (sched : SchedState) (layoutId : Nat)
    (cachedViewer reqViewer : Viewer) (cachedFilter reqFilter : JobFilter)
    (nowMs : Int) (view : JobsView)
    (hvalid : b.timeIndependent = true →
      isTimeIndependent b
        (evalJobsView b.cachedAtMs b.jobs b.planned cachedViewer cachedFilter) = true)
    (hlook : lookupCached b sched layoutId cachedViewer reqViewer cachedFilter reqFilter nowMs =
      some view) :
    view = evalJobsView nowMs sched.jobs sched.planned reqViewer reqFilter := by
  unfold lookupCached at hlook
  by_cases hcond : (cachedViewer == reqViewer && cachedFilter == reqFilter &&
      b.reusable sched layoutId nowMs) = true
  · simp only [hcond, ite_true, Option.some.injEq] at hlook
    subst hlook
    simp only [Bool.and_eq_true, beq_iff_eq] at hcond
    obtain ⟨⟨hv, hf⟩, hr⟩ := hcond
    exact readBatch_planned_cache_exact b sched layoutId cachedViewer reqViewer
      cachedFilter reqFilter nowMs hr hv hf hvalid
  · simp [hcond] at hlook

-- Concrete negative witness: omitting `cx.planned == sched.planned` returns a stale
-- planned start timestamp when a running blocker job shifts backfill `planned`.
theorem refuted_cache_without_planned_eq :
    ∃ (b : ReadBatch) (sched : SchedState) (layoutId : Nat)
      (viewer : Viewer) (filter : JobFilter) (nowMs : Int),
      reusableWithoutPlannedEq b sched layoutId nowMs = true ∧
      b.reusable sched layoutId nowMs = false ∧
      evalJobsView b.cachedAtMs b.jobs b.planned viewer filter ≠
        evalJobsView nowMs sched.jobs sched.planned viewer filter := by
  let blocker : JobRow :=
    { id := 1, state := .running, ownerUid := 1000, scope := none,
      startMs := some 1000, endMs := none, beginMs := none,
      accrueTime := none, accrualSinceMs := none }
  let backfill : JobRow :=
    { id := 2, state := .pending, ownerUid := 1000, scope := none,
      startMs := none, endMs := none, beginMs := none,
      accrueTime := none, accrualSinceMs := none }
  let b : ReadBatch :=
    { applied := 7, jobs := [blocker, backfill], layoutId := 1,
      planned := [(2, 5000)], nodesEmpty := true, reservationsEmpty := true,
      cachedAtMs := 2000, timeIndependent := false }
  let sched : SchedState :=
    { applied := 7, jobs := [blocker, backfill], layoutId := 1,
      planned := [(2, 9000)], outOfServiceEmpty := true, reservationsEmpty := true }
  let viewer : Viewer :=
    { uid := 1000, operator := false, guest := false, scope := none,
      scopeOpened := none, scopedToken := false, tenantOnly := false, protocol := 1 }
  let filter : JobFilter := { brief := true, jobIds := [] }
  refine ⟨b, sched, 1, viewer, filter, 2000, by decide, by decide, ?_⟩
  decide

-- Concrete positive & boundary witnesses for `ReadBatch.allows` and `reusable`:
-- 1) Matching planned start `(2, 5000)` at exact `nowMs = 2000` is reusable.
-- 2) Time-independent pending listing reuses across millisecond ticks in the same second
--    (`1010` vs `1999`), but refuses across a second boundary (`1999` vs `2000`).
-- 3) Time-dependent running job refuses same-second reuse (`1010` vs `1011`).
private example :
    let pending : JobRow :=
      { id := 1, state := .pending, ownerUid := 1000, scope := none,
        startMs := none, endMs := none, beginMs := none,
        accrueTime := none, accrualSinceMs := none }
    let running : JobRow :=
      { id := 2, state := .running, ownerUid := 1000, scope := none,
        startMs := some 1000, endMs := none, beginMs := none,
        accrueTime := none, accrualSinceMs := none }
    let bPlanned : ReadBatch :=
      { applied := 3, jobs := [pending], layoutId := 1, planned := [(1, 5000)],
        nodesEmpty := true, reservationsEmpty := true, cachedAtMs := 2000,
        timeIndependent := false }
    let sPlanned : SchedState :=
      { applied := 3, jobs := [pending], layoutId := 1, planned := [(1, 5000)],
        outOfServiceEmpty := true, reservationsEmpty := true }
    let bTi : ReadBatch :=
      { applied := 4, jobs := [pending], layoutId := 1, planned := [],
        nodesEmpty := true, reservationsEmpty := true, cachedAtMs := 1010,
        timeIndependent := true }
    let bTiEnd : ReadBatch := { bTi with cachedAtMs := 1999 }
    let bRun : ReadBatch :=
      { applied := 5, jobs := [running], layoutId := 1, planned := [],
        nodesEmpty := true, reservationsEmpty := true, cachedAtMs := 1010,
        timeIndependent := false }
    let viewer : Viewer :=
      { uid := 1000, operator := false, guest := false, scope := none,
        scopeOpened := none, scopedToken := false, tenantOnly := false, protocol := 1 }
    let filter : JobFilter := { brief := true, jobIds := [] }
    bPlanned.reusable sPlanned 1 2000 = true ∧
      bTi.allows 1999 = true ∧
      evalJobsView 1010 [pending] [] viewer filter =
        evalJobsView 1999 [pending] [] viewer filter ∧
      bTiEnd.allows 2000 = false ∧
      bRun.allows 1011 = false ∧
      evalJobsView 1010 [running] [] viewer filter ≠
        evalJobsView 1011 [running] [] viewer filter := by
  decide

/-! ### `4 MiB` zero-copy `owe_shared_frame` bounds (`crates/ctld/src/requests.rs`) -/

/-- Maximum serialized query size eligible for cached shared-frame replies. -/
def maxQueryLen : Nat := 4096

/-- Maximum pending answers queued on a turn before bypassing shared-frame admission. -/
def maxPendingAnswers : Nat := 16

/-- Maximum byte length (`4 MiB`) eligible for `owe_shared_frame`. -/
def maxSharedBytes : Nat := 4 * 1024 * 1024

/-- Immutable reference-counted frame buffer (`Arc<[u8]>`). -/
structure SharedFrame where
  bytes : List UInt8
  deriving DecidableEq, Repr

/-- Output frame awaiting durability fencing (`requests::OutFrame`). -/
inductive OutFrame where
  | owned (bytes : List UInt8)
  | shared (frame : SharedFrame)
  deriving DecidableEq, Repr

/-- Wire payload bytes delivered for an `OutFrame`. -/
def OutFrame.payload : OutFrame → List UInt8
  | .owned bytes => bytes
  | .shared frame => frame.bytes

/-- Extra payload bytes allocated when enqueueing an `OutFrame`
(`0` for `Arc::clone`, `bytes.length` for `to_vec`). -/
def OutFrame.copyAllocBytes : OutFrame → Nat
  | .owned bytes => bytes.length
  | .shared _ => 0

/-- Shared-frame indicator (`1` if holding one `Arc<[u8]>` ref, `0` otherwise). -/
def OutFrame.sharedRefs : OutFrame → Nat
  | .owned _ => 0
  | .shared _ => 1

/-- Referenced bytes of a queued shared frame (`0` for owned frames). -/
def OutFrame.sharedBytes : OutFrame → Nat
  | .owned _ => 0
  | .shared frame => frame.bytes.length

/-- Reader-thread copying baseline (`entry.frame.to_vec()`). -/
def copyToOwned (frame : SharedFrame) : OutFrame :=
  .owned frame.bytes

/-- Total shared `Arc<[u8]>` references held in an `Answers` queue. -/
def queueSharedRefs (q : List (Nat × OutFrame)) : Nat :=
  q.foldl (fun acc p => acc + p.2.sharedRefs) 0

/-- Count of queued shared references addressed to `connId`. -/
def connSharedRefs (q : List (Nat × OutFrame)) (connId : Nat) : Nat :=
  q.foldl (fun acc p => if p.1 == connId then acc + p.2.sharedRefs else acc) 0

/-- Total referenced shared bytes held in an `Answers` queue. -/
def queueSharedBytes (q : List (Nat × OutFrame)) : Nat :=
  q.foldl (fun acc p => acc + p.2.sharedBytes) 0

/-- Guarded `owe_shared_frame` admission mirroring `crates/ctld/src/requests.rs`. -/
def admitSharedFrame (q : List (Nat × OutFrame)) (connId queryLen : Nat)
    (frame : SharedFrame) : Option (List (Nat × OutFrame)) :=
  if queryLen ≤ maxQueryLen ∧ q.length < maxPendingAnswers ∧
      frame.bytes.length ≤ maxSharedBytes then
    some (q ++ [(connId, .shared frame)])
  else
    none

private theorem foldl_add_shift {α : Type} (xs : List α) (f : α → Nat) (init : Nat) :
    xs.foldl (fun acc x => acc + f x) init = init + xs.foldl (fun acc x => acc + f x) 0 := by
  induction xs generalizing init with
  | nil => simp
  | cons x rest ih =>
    simp only [List.foldl_cons, Nat.zero_add]
    rw [ih (init + f x), ih (f x)]
    omega

private theorem queueSharedRefs_append (q : List (Nat × OutFrame)) (item : Nat × OutFrame) :
    queueSharedRefs (q ++ [item]) = queueSharedRefs q + item.2.sharedRefs := by
  simp [queueSharedRefs, List.foldl_append]

private theorem queueSharedBytes_append (q : List (Nat × OutFrame)) (item : Nat × OutFrame) :
    queueSharedBytes (q ++ [item]) = queueSharedBytes q + item.2.sharedBytes := by
  simp [queueSharedBytes, List.foldl_append]

private theorem queueSharedRefs_le_length (q : List (Nat × OutFrame)) :
    queueSharedRefs q ≤ q.length := by
  induction q with
  | nil => simp [queueSharedRefs]
  | cons p rest ih =>
    simp only [queueSharedRefs, List.foldl_cons, Nat.zero_add, List.length_cons]
    rw [foldl_add_shift rest (fun x => x.2.sharedRefs) p.2.sharedRefs]
    have hstep : p.2.sharedRefs ≤ 1 := by
      cases p.2 <;> simp [OutFrame.sharedRefs]
    have hrest : rest.foldl (fun acc x => acc + x.2.sharedRefs) 0 ≤ rest.length := ih
    omega

private theorem connSharedRefs_le_queueSharedRefs (q : List (Nat × OutFrame)) (connId : Nat) :
    connSharedRefs q connId ≤ queueSharedRefs q := by
  induction q with
  | nil => simp [connSharedRefs, queueSharedRefs]
  | cons p rest ih =>
    have hshift1 :
        rest.foldl (fun acc x => if x.1 == connId then acc + x.2.sharedRefs else acc)
          (if p.1 == connId then p.2.sharedRefs else 0) =
        (if p.1 == connId then p.2.sharedRefs else 0) +
          rest.foldl (fun acc x => if x.1 == connId then acc + x.2.sharedRefs else acc) 0 := by
      have heq :
          (fun acc (x : Nat × OutFrame) =>
            if x.1 == connId then acc + x.2.sharedRefs else acc) =
          (fun acc x => acc + if x.1 == connId then x.2.sharedRefs else 0) := by
        funext acc x
        by_cases hc : (x.1 == connId) = true <;> simp [hc]
      rw [heq]
      exact foldl_add_shift rest (fun x => if x.1 == connId then x.2.sharedRefs else 0) _
    simp only [connSharedRefs, queueSharedRefs, List.foldl_cons, Nat.zero_add]
    rw [hshift1, foldl_add_shift rest (fun x => x.2.sharedRefs) p.2.sharedRefs]
    have hhead : (if p.1 == connId then p.2.sharedRefs else 0) ≤ p.2.sharedRefs := by
      by_cases hc : (p.1 == connId) = true <;> simp [hc]
    have htail :
        rest.foldl (fun acc x => if x.1 == connId then acc + x.2.sharedRefs else acc) 0 ≤
          rest.foldl (fun acc x => acc + x.2.sharedRefs) 0 := ih
    omega

theorem sharedFrame_cap_bounded (q q' : List (Nat × OutFrame)) (connId queryLen : Nat)
    (frame : SharedFrame)
    (hbytesInv : queueSharedBytes q ≤ q.length * maxSharedBytes)
    (hadmit : admitSharedFrame q connId queryLen frame = some q') :
    q'.length ≤ maxPendingAnswers ∧
      queueSharedRefs q' ≤ maxPendingAnswers ∧
      (∀ cid, connSharedRefs q' cid ≤ maxPendingAnswers) ∧
      frame.bytes.length ≤ maxSharedBytes ∧
      queueSharedBytes q' ≤ maxPendingAnswers * maxSharedBytes ∧
      (OutFrame.shared frame).payload = (copyToOwned frame).payload ∧
      (OutFrame.shared frame).copyAllocBytes = 0 := by
  unfold admitSharedFrame at hadmit
  by_cases hcond : queryLen ≤ maxQueryLen ∧ q.length < maxPendingAnswers ∧
      frame.bytes.length ≤ maxSharedBytes
  · simp [hcond] at hadmit
    subst hadmit
    obtain ⟨_, hlenLt, hframeLe⟩ := hcond
    have hqLen : (q ++ [(connId, OutFrame.shared frame)]).length ≤ maxPendingAnswers := by
      simp only [List.length_append, List.length_singleton]
      omega
    have hrefs : queueSharedRefs (q ++ [(connId, OutFrame.shared frame)]) ≤ maxPendingAnswers :=
      Nat.le_trans (queueSharedRefs_le_length _) hqLen
    have hconn : ∀ cid,
        connSharedRefs (q ++ [(connId, OutFrame.shared frame)]) cid ≤ maxPendingAnswers :=
      fun cid => Nat.le_trans (connSharedRefs_le_queueSharedRefs _ cid) hrefs
    have hbytes :
        queueSharedBytes (q ++ [(connId, OutFrame.shared frame)]) ≤
          maxPendingAnswers * maxSharedBytes := by
      rw [queueSharedBytes_append]
      simp only [OutFrame.sharedBytes]
      have hsucc : (q.length + 1) * maxSharedBytes = q.length * maxSharedBytes + maxSharedBytes := by
        rw [Nat.add_mul, Nat.one_mul]
      calc
        queueSharedBytes q + frame.bytes.length
            ≤ q.length * maxSharedBytes + maxSharedBytes := Nat.add_le_add hbytesInv hframeLe
        _ = (q.length + 1) * maxSharedBytes := hsucc.symm
        _ ≤ maxPendingAnswers * maxSharedBytes := Nat.mul_le_mul_right maxSharedBytes (by omega)
    exact ⟨hqLen, hrefs, hconn, hframeLe, hbytes, rfl, rfl⟩
  · simp [hcond] at hadmit

theorem sharedFrame_rejects_oversize_or_full (q : List (Nat × OutFrame)) (connId queryLen : Nat)
    (frame : SharedFrame)
    (hbad : maxQueryLen < queryLen ∨ maxPendingAnswers ≤ q.length ∨
      maxSharedBytes < frame.bytes.length) :
    admitSharedFrame q connId queryLen frame = none := by
  unfold admitSharedFrame
  have hnot : ¬ (queryLen ≤ maxQueryLen ∧ q.length < maxPendingAnswers ∧
      frame.bytes.length ≤ maxSharedBytes) := by omega
  simp [hnot]

-- Concrete boundary witnesses for `owe_shared_frame`:
-- 1) Oversize query (`4097`) is rejected.
-- 2) Full pending queue (`16` entries) is rejected.
-- 3) Oversize frame (`4 MiB + 1`) is rejected.
-- 4) Valid frame (`3` bytes, `0` pending) is admitted with identical payload and `0` copy bytes.
private example :
    let small : SharedFrame := { bytes := [1, 2, 3] }
    let fullQ : List (Nat × OutFrame) := List.replicate maxPendingAnswers (0, .shared small)
    admitSharedFrame [] 1 (maxQueryLen + 1) small = none ∧
      admitSharedFrame fullQ 1 64 small = none ∧
      admitSharedFrame [] 1 64 { bytes := List.replicate (maxSharedBytes + 1) 0 } = none ∧
      admitSharedFrame [] 1 64 small = some [(1, .shared small)] ∧
      (OutFrame.shared small).payload = (copyToOwned small).payload ∧
      (OutFrame.shared small).copyAllocBytes = 0 := by
  refine ⟨?_, ?_, ?_, by decide, rfl, rfl⟩
  · exact sharedFrame_rejects_oversize_or_full [] 1 (maxQueryLen + 1) { bytes := [1, 2, 3] }
      (Or.inl (by decide))
  · exact sharedFrame_rejects_oversize_or_full _ 1 64 { bytes := [1, 2, 3] }
      (Or.inr (Or.inl (by simp [List.length_replicate])))
  · exact sharedFrame_rejects_oversize_or_full [] 1 64
      { bytes := List.replicate (maxSharedBytes + 1) 0 }
      (Or.inr (Or.inr (by simp [List.length_replicate])))

end Purr.ReadReplicaOpt
