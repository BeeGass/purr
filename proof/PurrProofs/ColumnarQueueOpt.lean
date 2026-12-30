/-!
# Columnar queue projection, string interning, and dual-generation cache soundness

Models and verifies the columnar queue wire representation and read-batch cache:

1. Deduplicating `StringPool` (`intern`, `lookup`):
   - `intern_lookup_exact`: interning `s` yields an index resolving back to `some s`.
   - `intern_preserves_existing`: interning preserves every previously assigned index.
   - `intern_dedup_idempotent`: interning an already-present string leaves pool length and
     entries unchanged (plus `intern_second_exact` under uniqueness).
2. Columnar `QueueRow` projection (`buildColumnarQueue`, `resolveRow`):
   - `queue_projection_preserves_filter_and_order`: filtering and sorting resolved
     `QueueRow` entries yields the exact same ordered sequence of `JobId`s as filtering
     and sorting the full `JobRecord` list.
3. Wire-size reduction model:
   - `columnar_wire_bytes_strictly_smaller`: for `N` jobs sharing `U < N` distinct strings
     of positive length and positive spec overhead `S > 0`,
     `N * rowFixed + U * strBytes < N * (rowFixed + strBytes + S)`.
4. Dual-generation `QueueFrame` cache:
   - `read_batch_queue_cache_sound`: lookup hits iff both `stateGen` and `plannedGen` match,
     preventing stale planned-start answers.
-/

namespace Purr.ColumnarQueueOpt

/-! ## 1. Deduplicating `StringPool` -/

/-- Append-only string interning pool mapping dense `Nat` indices to strings. -/
structure StringPool where
  entries : List String
  deriving DecidableEq, Repr

/-- Empty string pool. -/
def StringPool.empty : StringPool :=
  { entries := [] }

/-- Look up the string stored at `idx`, if in bounds. -/
def StringPool.lookup (pool : StringPool) (idx : Nat) : Option String :=
  pool.entries[idx]?

/-- Scan `xs` from offset `base` for the first index holding `s`. -/
def findStrIdx (s : String) : List String → Nat → Option Nat
  | [], _ => none
  | x :: rest, base =>
    if x == s then some base else findStrIdx s rest (base + 1)

/-- Intern `s` into `pool`, reusing its existing index when already present. -/
def StringPool.intern (pool : StringPool) (s : String) : StringPool × Nat :=
  match findStrIdx s pool.entries 0 with
  | some idx => (pool, idx)
  | none => ({ entries := pool.entries ++ [s] }, pool.entries.length)

private theorem getElem?_append_lt {α : Type} (xs ys : List α) (i : Nat)
    (h : i < xs.length) :
    (xs ++ ys)[i]? = xs[i]? := by
  induction xs generalizing i with
  | nil => simp at h
  | cons _ rest ih =>
    cases i with
    | zero => rfl
    | succ j => exact ih j (by simp only [List.length_cons] at h; omega)

private theorem getElem?_append_self {α : Type} (xs ys : List α) :
    (xs ++ ys)[xs.length]? = ys[0]? := by
  induction xs with
  | nil => rfl
  | cons _ rest ih => exact ih

private theorem findStrIdx_sound (s : String) (xs : List String) (base idx : Nat)
    (hf : findStrIdx s xs base = some idx) :
    base ≤ idx ∧ idx - base < xs.length ∧ xs[idx - base]? = some s := by
  induction xs generalizing base with
  | nil => simp [findStrIdx] at hf
  | cons x rest ih =>
    simp only [findStrIdx] at hf
    by_cases hx : (x == s) = true
    · rw [ite_eq_left hx] at hf
      have hbi : base = idx := Option.some.inj hf
      subst hbi
      have hxs : x = s := eq_of_beq hx
      subst hxs
      exact ⟨Nat.le_refl _, by simp only [Nat.sub_self, List.length_cons]; omega,
      by rw [Nat.sub_self]; rfl⟩
    · rw [ite_eq_right hx] at hf
      obtain ⟨hle, hlt, hget⟩ := ih (base + 1) hf
      have hsub : idx - base = (idx - (base + 1)) + 1 := by omega
      refine ⟨by omega, by simp only [List.length_cons]; omega, ?_⟩
      rw [hsub]
      exact hget

private theorem findStrIdx_some_of_mem (s : String) (xs : List String) (base : Nat)
    (hmem : s ∈ xs) :
    ∃ idx, findStrIdx s xs base = some idx := by
  induction xs generalizing base with
  | nil => cases hmem
  | cons x rest ih =>
    simp only [findStrIdx]
    by_cases hx : (x == s) = true
    · exact ⟨base, by rw [ite_eq_left hx]⟩
    · rw [ite_eq_right hx]
      cases List.mem_cons.mp hmem with
      | inl heq =>
        subst heq
        exact absurd (beq_self_eq_true s) hx
      | inr htail =>
        exact ih (base + 1) htail

private theorem not_mem_of_findStrIdx_none (s : String) (xs : List String) (base : Nat)
    (hnone : findStrIdx s xs base = none) :
    s ∉ xs := by
  intro hmem
  obtain ⟨idx, hsome⟩ := findStrIdx_some_of_mem s xs base hmem
  rw [hnone] at hsome
  cases hsome

private theorem nodup_append_singleton {α : Type} {xs : List α} {a : α}
    (hnodup : xs.Nodup) (hnot : a ∉ xs) :
    (xs ++ [a]).Nodup := by
  induction xs with
  | nil => simp
  | cons x rest ih =>
    obtain ⟨hx, hrest⟩ := List.nodup_cons.mp hnodup
    have hxa : x ≠ a := fun h => hnot (h ▸ List.mem_cons_self)
    have hnotRest : a ∉ rest := fun h => hnot (List.mem_cons_of_mem x h)
    simp only [List.cons_append]
    exact List.nodup_cons.mpr ⟨by
      intro hmem
      cases List.mem_append.mp hmem with
      | inl h => exact hx h
      | inr h =>
        simp only [List.mem_cons, List.not_mem_nil, or_false] at h
        exact hxa h,
      ih hrest hnotRest⟩

/-- Interning `s` yields `(pool', idx)` such that `lookup pool' idx = some s`. -/
theorem intern_lookup_exact (pool : StringPool) (s : String) :
    (pool.intern s).1.lookup (pool.intern s).2 = some s := by
  unfold StringPool.intern StringPool.lookup
  cases hf : findStrIdx s pool.entries 0 with
  | some idx =>
    obtain ⟨_, _, hget⟩ := findStrIdx_sound s pool.entries 0 idx hf
    rw [Nat.sub_zero] at hget
    exact hget
  | none =>
    exact getElem?_append_self pool.entries [s]

/-- Interning a string preserves every previously assigned index `< pool.entries.length`. -/
theorem intern_preserves_existing (pool : StringPool) (s : String)
    (idx : Nat) (prev : String)
    (hlt : idx < pool.entries.length)
    (hprev : pool.lookup idx = some prev) :
    (pool.intern s).1.lookup idx = some prev := by
  unfold StringPool.intern StringPool.lookup at *
  cases findStrIdx s pool.entries 0 with
  | some _ => exact hprev
  | none =>
    dsimp only
    rw [getElem?_append_lt pool.entries [s] idx hlt]
    exact hprev

/-- Interning an already-present string does not grow `pool.entries.length` or mutate `pool`. -/
theorem intern_dedup_idempotent (pool : StringPool) (s : String)
    (hmem : s ∈ pool.entries) :
    (pool.intern s).1.entries.length = pool.entries.length ∧
      (pool.intern s).1 = pool := by
  obtain ⟨idx, hsome⟩ := findStrIdx_some_of_mem s pool.entries 0 hmem
  unfold StringPool.intern
  rw [hsome]
  exact ⟨rfl, rfl⟩

/-- Interning never shrinks the string pool. -/
theorem intern_length_le (pool : StringPool) (s : String) :
    pool.entries.length ≤ (pool.intern s).1.entries.length := by
  unfold StringPool.intern
  cases findStrIdx s pool.entries 0 with
  | some _ => exact Nat.le_refl _
  | none =>
    simp only [List.length_append, List.length_singleton]
    omega

/-- The index returned by `intern` is always strictly within the resulting pool. -/
theorem intern_idx_lt (pool : StringPool) (s : String) :
    (pool.intern s).2 < (pool.intern s).1.entries.length := by
  unfold StringPool.intern
  cases hf : findStrIdx s pool.entries 0 with
  | some idx =>
    obtain ⟨_, hlt, _⟩ := findStrIdx_sound s pool.entries 0 idx hf
    rw [Nat.sub_zero] at hlt
    exact hlt
  | none =>
    simp only [List.length_append, List.length_singleton]
    omega

/-- Interning preserves duplicate-free entries. -/
theorem intern_preserves_nodup (pool : StringPool) (s : String)
    (hnodup : pool.entries.Nodup) :
    (pool.intern s).1.entries.Nodup := by
  unfold StringPool.intern
  cases hf : findStrIdx s pool.entries 0 with
  | some _ => exact hnodup
  | none =>
    exact nodup_append_singleton hnodup (not_mem_of_findStrIdx_none s pool.entries 0 hf)

/-- Re-interning a string immediately after its first intern returns the exact same pool
and index. -/
theorem intern_second_exact (pool : StringPool) (s : String) :
    let res1 := pool.intern s
    res1.1.intern s = res1 := by
  dsimp only
  unfold StringPool.intern
  cases hf0 : findStrIdx s pool.entries 0 with
  | some idx =>
    simp only [hf0]
  | none =>
    have hscan : ∀ (xs : List String) (base : Nat),
        findStrIdx s xs base = none →
        findStrIdx s (xs ++ [s]) base = some (base + xs.length) := by
      intro xs
      induction xs with
      | nil =>
        intro base _
        simp only [List.nil_append, findStrIdx, List.length_nil, Nat.add_zero]
        rw [ite_eq_left (beq_self_eq_true s)]
      | cons x rest ih =>
        intro base hn
        simp only [findStrIdx] at hn
        by_cases hx : (x == s) = true
        · rw [ite_eq_left hx] at hn
          cases hn
        · rw [ite_eq_right hx] at hn
          simp only [List.cons_append, findStrIdx, List.length_cons]
          rw [ite_eq_right hx, ih (base + 1) hn]
          congr 1
          omega
    have hfound := hscan pool.entries 0 hf0
    rw [Nat.zero_add] at hfound
    simp only [hfound]

-- Concrete string-pool witness: `"gpu"` reuses index 1 without growing the pool.
private example :
    let r1 := StringPool.empty.intern "alice"
    let r2 := r1.1.intern "gpu"
    let r3 := r2.1.intern "gpu"
    r1.2 = 0 ∧ r2.2 = 1 ∧ r3.2 = 1 ∧ r3.1.entries.length = 2 ∧
      r3.1.lookup 0 = some "alice" ∧ r3.1.lookup 1 = some "gpu" := by
  decide

/-! ## 2. Columnar `QueueRow` projection preserves filter and order -/

/-- Full server-side job record carrying inline strings and unprojected submit spec bytes. -/
structure JobRecord where
  jobId : Nat
  user : String
  partition : String
  account : String
  state : Nat
  priority : Nat
  submitSpecBytes : Nat
  deriving DecidableEq, Repr

/-- Columnar queue row storing compact string-pool indices instead of inline strings or specs. -/
structure QueueRow where
  jobId : Nat
  userIdx : Nat
  partitionIdx : Nat
  accountIdx : Nat
  state : Nat
  priority : Nat
  deriving DecidableEq, Repr

/-- Projected fields read by queue filtering, sorting, and display. -/
structure ResolvedRow where
  jobId : Nat
  user : String
  partition : String
  account : String
  state : Nat
  priority : Nat
  deriving DecidableEq, Repr

/-- Direct projection from a full `JobRecord`. -/
def JobRecord.toResolved (j : JobRecord) : ResolvedRow :=
  { jobId := j.jobId
    user := j.user
    partition := j.partition
    account := j.account
    state := j.state
    priority := j.priority }

/-- Resolve a columnar `QueueRow` against a `StringPool`. -/
def resolveRow (pool : StringPool) (row : QueueRow) : Option ResolvedRow :=
  match pool.lookup row.userIdx, pool.lookup row.partitionIdx, pool.lookup row.accountIdx with
  | some u, some p, some a =>
    some { jobId := row.jobId
           user := u
           partition := p
           account := a
           state := row.state
           priority := row.priority }
  | _, _, _ => none

/-- Intern a single `JobRecord` into `pool` and produce its columnar `QueueRow`. -/
def toQueueRow (pool : StringPool) (j : JobRecord) : StringPool × QueueRow :=
  let (p1, ui) := pool.intern j.user
  let (p2, pi) := p1.intern j.partition
  let (p3, ai) := p2.intern j.account
  (p3, { jobId := j.jobId
         userIdx := ui
         partitionIdx := pi
         accountIdx := ai
         state := j.state
         priority := j.priority })

/-- Encode an entire job list into a shared `StringPool` and list of `QueueRow`s. -/
def buildColumnarQueue (pool : StringPool) : List JobRecord → StringPool × List QueueRow
  | [] => (pool, [])
  | j :: rest =>
    let (p1, row) := toQueueRow pool j
    let (p2, rows) := buildColumnarQueue p1 rest
    (p2, row :: rows)

private theorem toQueueRow_preserves_existing (pool : StringPool) (j : JobRecord)
    (idx : Nat) (prev : String)
    (hlt : idx < pool.entries.length)
    (hprev : pool.lookup idx = some prev) :
    (toQueueRow pool j).1.lookup idx = some prev := by
  unfold toQueueRow
  dsimp only
  have hl1 : pool.entries.length ≤ (pool.intern j.user).1.entries.length :=
    intern_length_le pool j.user
  have h1 := intern_preserves_existing pool j.user idx prev hlt hprev
  have hl2 : (pool.intern j.user).1.entries.length ≤
      ((pool.intern j.user).1.intern j.partition).1.entries.length :=
    intern_length_le (pool.intern j.user).1 j.partition
  have h2 := intern_preserves_existing (pool.intern j.user).1 j.partition idx prev
    (Nat.lt_of_lt_of_le hlt hl1) h1
  exact intern_preserves_existing ((pool.intern j.user).1.intern j.partition).1 j.account idx prev
    (Nat.lt_of_lt_of_le hlt (Nat.le_trans hl1 hl2)) h2

private theorem toQueueRow_length_le (pool : StringPool) (j : JobRecord) :
    pool.entries.length ≤ (toQueueRow pool j).1.entries.length := by
  unfold toQueueRow
  dsimp only
  exact Nat.le_trans (intern_length_le pool j.user)
    (Nat.le_trans (intern_length_le (pool.intern j.user).1 j.partition)
      (intern_length_le ((pool.intern j.user).1.intern j.partition).1 j.account))

private theorem buildColumnarQueue_preserves_existing (pool : StringPool) (jobs : List JobRecord)
    (idx : Nat) (prev : String)
    (hlt : idx < pool.entries.length)
    (hprev : pool.lookup idx = some prev) :
    (buildColumnarQueue pool jobs).1.lookup idx = some prev := by
  induction jobs generalizing pool with
  | nil => exact hprev
  | cons j rest ih =>
    unfold buildColumnarQueue
    dsimp only
    have h1 := toQueueRow_preserves_existing pool j idx prev hlt hprev
    have hl1 := toQueueRow_length_le pool j
    exact ih (toQueueRow pool j).1 (Nat.lt_of_lt_of_le hlt hl1) h1

private theorem toQueueRow_resolves_exact (pool : StringPool) (j : JobRecord) :
    resolveRow (toQueueRow pool j).1 (toQueueRow pool j).2 = some j.toResolved ∧
      (toQueueRow pool j).2.userIdx < (toQueueRow pool j).1.entries.length ∧
      (toQueueRow pool j).2.partitionIdx < (toQueueRow pool j).1.entries.length ∧
      (toQueueRow pool j).2.accountIdx < (toQueueRow pool j).1.entries.length := by
  unfold toQueueRow
  dsimp only
  let p1 := (pool.intern j.user).1
  let ui := (pool.intern j.user).2
  let p2 := (p1.intern j.partition).1
  let pi := (p1.intern j.partition).2
  let p3 := (p2.intern j.account).1
  let ai := (p2.intern j.account).2
  have hu1 : p1.lookup ui = some j.user := intern_lookup_exact pool j.user
  have hui1 : ui < p1.entries.length := intern_idx_lt pool j.user
  have hp2 : p2.lookup pi = some j.partition := intern_lookup_exact p1 j.partition
  have hpi2 : pi < p2.entries.length := intern_idx_lt p1 j.partition
  have hl12 : p1.entries.length ≤ p2.entries.length := intern_length_le p1 j.partition
  have hu2 : p2.lookup ui = some j.user :=
    intern_preserves_existing p1 j.partition ui j.user hui1 hu1
  have ha3 : p3.lookup ai = some j.account := intern_lookup_exact p2 j.account
  have hai3 : ai < p3.entries.length := intern_idx_lt p2 j.account
  have hl23 : p2.entries.length ≤ p3.entries.length := intern_length_le p2 j.account
  have hu3 : p3.lookup ui = some j.user :=
    intern_preserves_existing p2 j.account ui j.user (Nat.lt_of_lt_of_le hui1 hl12) hu2
  have hp3 : p3.lookup pi = some j.partition :=
    intern_preserves_existing p2 j.account pi j.partition hpi2 hp2
  refine ⟨?_, Nat.lt_of_lt_of_le hui1 (Nat.le_trans hl12 hl23),
    Nat.lt_of_lt_of_le hpi2 hl23, hai3⟩
  unfold resolveRow JobRecord.toResolved
  change (match p3.lookup ui, p3.lookup pi, p3.lookup ai with
    | some u, some p, some a =>
      some ({ jobId := j.jobId, user := u, partition := p, account := a,
              state := j.state, priority := j.priority } : ResolvedRow)
    | _, _, _ => none) =
    some ({ jobId := j.jobId, user := j.user, partition := j.partition,
            account := j.account, state := j.state, priority := j.priority } : ResolvedRow)
  rw [hu3, hp3, ha3]

private theorem resolveRow_preserved_by_extension (p1 p2 : StringPool) (row : QueueRow)
    (r : ResolvedRow)
    (hres : resolveRow p1 row = some r)
    (hkeep : ∀ idx prev, idx < p1.entries.length → p1.lookup idx = some prev →
      p2.lookup idx = some prev)
    (huLt : row.userIdx < p1.entries.length)
    (hpLt : row.partitionIdx < p1.entries.length)
    (haLt : row.accountIdx < p1.entries.length) :
    resolveRow p2 row = some r := by
  unfold resolveRow at hres ⊢
  cases hu : p1.lookup row.userIdx with
  | none => simp [hu] at hres
  | some u =>
    cases hp : p1.lookup row.partitionIdx with
    | none => simp [hu, hp] at hres
    | some p =>
      cases ha : p1.lookup row.accountIdx with
      | none => simp [hu, hp, ha] at hres
      | some a =>
        simp only [hu, hp, ha, Option.some.injEq] at hres
        rw [hkeep row.userIdx u huLt hu,
            hkeep row.partitionIdx p hpLt hp,
            hkeep row.accountIdx a haLt ha]
        dsimp only
        rw [hres]

/-- Every encoded `QueueRow` resolves to the exact projected `JobRecord` under the final pool. -/
theorem buildColumnarQueue_resolves_exact (pool : StringPool) (jobs : List JobRecord) :
    let encoded := buildColumnarQueue pool jobs
    encoded.2.filterMap (resolveRow encoded.1) = jobs.map JobRecord.toResolved := by
  induction jobs generalizing pool with
  | nil => rfl
  | cons j rest ih =>
    dsimp only [buildColumnarQueue]
    obtain ⟨hres, huLt, hpLt, haLt⟩ := toQueueRow_resolves_exact pool j
    have hresFinal :
        resolveRow (buildColumnarQueue (toQueueRow pool j).1 rest).1 (toQueueRow pool j).2 =
          some j.toResolved :=
      resolveRow_preserved_by_extension (toQueueRow pool j).1
        (buildColumnarQueue (toQueueRow pool j).1 rest).1
        (toQueueRow pool j).2 j.toResolved hres
        (fun idx prev hlt hprev =>
          buildColumnarQueue_preserves_existing (toQueueRow pool j).1 rest idx prev hlt hprev)
        huLt hpLt haLt
    have htail := ih (toQueueRow pool j).1
    simp only [List.filterMap_cons, hresFinal, List.map_cons]
    exact congrArg (List.cons j.toResolved) htail

/-- Deterministic insertion sort parameterized by a comparison predicate. -/
def insertSorted {α : Type} (lt : α → α → Bool) (x : α) : List α → List α
  | [] => [x]
  | y :: ys => if lt x y then x :: y :: ys else y :: insertSorted lt x ys

/-- Stable sort over any list using `insertSorted`. -/
def sortBy {α : Type} (lt : α → α → Bool) : List α → List α
  | [] => []
  | x :: xs => insertSorted lt x (sortBy lt xs)

/-- Filter predicate checking optional user, partition, and state filters on a `ResolvedRow`. -/
def matchesQueueFilter (userFilter partFilter : Option String) (stateFilter : Option Nat)
    (r : ResolvedRow) : Bool :=
  (match userFilter with | none => true | some u => r.user == u) &&
  (match partFilter with | none => true | some p => r.partition == p) &&
  (match stateFilter with | none => true | some st => r.state == st)

/-- Queue ordering: descending priority, breaking ties by ascending `jobId`. -/
def queueRowLt (a b : ResolvedRow) : Bool :=
  if a.priority == b.priority then decide (a.jobId < b.jobId) else decide (b.priority < a.priority)

/-- Filtering and sorting over full `JobRecord`s projected to `JobId`s. -/
def projectFilterSortFromRecords (jobs : List JobRecord)
    (pred : ResolvedRow → Bool) (lt : ResolvedRow → ResolvedRow → Bool) : List Nat :=
  (sortBy lt ((jobs.map JobRecord.toResolved).filter pred)).map ResolvedRow.jobId

/-- Filtering and sorting over columnar `QueueRow`s resolved through the shared `StringPool`. -/
def projectFilterSortFromColumnar (pool : StringPool) (jobs : List JobRecord)
    (pred : ResolvedRow → Bool) (lt : ResolvedRow → ResolvedRow → Bool) : List Nat :=
  let encoded := buildColumnarQueue pool jobs
  (sortBy lt ((encoded.2.filterMap (resolveRow encoded.1)).filter pred)).map ResolvedRow.jobId

/-- Projecting `JobRecord`s through `toQueueRow` and filtering/sorting over resolved `QueueRow`
fields produces the exact same ordered sequence of `JobId`s as filtering/sorting over full
`JobRecord`s (for every filter predicate `pred` and ordering `lt`). -/
theorem queue_projection_preserves_filter_and_order
    (pool : StringPool) (jobs : List JobRecord)
    (pred : ResolvedRow → Bool) (lt : ResolvedRow → ResolvedRow → Bool) :
    projectFilterSortFromColumnar pool jobs pred lt =
      projectFilterSortFromRecords jobs pred lt := by
  unfold projectFilterSortFromColumnar projectFilterSortFromRecords
  have h := buildColumnarQueue_resolves_exact pool jobs
  dsimp only at h ⊢
  rw [h]

-- Concrete end-to-end check with shared user/partition strings and distinct submit spec sizes.
private example :
    let jobs : List JobRecord :=
      [ { jobId := 10, user := "alice", partition := "gpu", account := "ml",
          state := 1, priority := 50, submitSpecBytes := 4096 }
      , { jobId := 11, user := "bob", partition := "cpu", account := "sys",
          state := 1, priority := 80, submitSpecBytes := 8192 }
      , { jobId := 12, user := "alice", partition := "gpu", account := "ml",
          state := 1, priority := 90, submitSpecBytes := 2048 }
      , { jobId := 13, user := "alice", partition := "gpu", account := "ml",
          state := 0, priority := 99, submitSpecBytes := 16384 } ]
    let pred := matchesQueueFilter (some "alice") (some "gpu") (some 1)
    projectFilterSortFromColumnar StringPool.empty jobs pred queueRowLt = [12, 10] ∧
      projectFilterSortFromRecords jobs pred queueRowLt = [12, 10] := by
  decide

/-! ## 3. Columnar wire byte-size strict reduction -/

/-- For `n` jobs sharing `u < n` distinct strings of positive length `strBytes > 0` and
positive per-record spec overhead `specOverhead > 0`, the columnar representation is
strictly smaller on the wire than repeating strings and specs per record. -/
theorem columnar_wire_bytes_strictly_smaller
    (n u rowFixed strBytes specOverhead : Nat)
    (hU : u < n) (hstr : 0 < strBytes) (hS : 0 < specOverhead) :
    n * rowFixed + u * strBytes < n * (rowFixed + strBytes + specOverhead) := by
  have hdiff : n = u + (n - u) := by omega
  have hltStr : u * strBytes < n * strBytes := by
    rw [hdiff, Nat.add_mul]
    have hpos : 0 < (n - u) * strBytes := Nat.mul_pos (by omega) hstr
    omega
  have hposSpec : 0 < n * specOverhead := Nat.mul_pos (by omega) hS
  rw [Nat.mul_add, Nat.mul_add]
  omega

/-- Negative witness: without deduplication (`u = n`) and with zero spec overhead
(`specOverhead = 0`), strict wire-size reduction fails. -/
theorem refuted_columnar_without_dedup_or_overhead :
    ¬ (10 * 32 + 10 * 16 < 10 * (32 + 16 + 0)) := by
  omega

/-! ## 4. Dual-generation `QueueFrame` cache soundness -/

/-- Composite cache key binding a cached queue frame to both scheduler state and planned starts. -/
structure QueueCacheKey where
  stateGen : Nat
  plannedGen : Nat
  deriving DecidableEq, Repr

/-- Cached columnar queue frame keyed by `(stateGen, plannedGen)`. -/
structure QueueFrame where
  key : QueueCacheKey
  rows : List QueueRow
  planned : List (Nat × Int)
  deriving DecidableEq, Repr

/-- Dual-generation cache lookup: hits iff both `stateGen` and `plannedGen` match. -/
def lookupQueueFrame (cached : Option QueueFrame) (stateGen plannedGen : Nat) :
    Option QueueFrame :=
  match cached with
  | none => none
  | some frame =>
    if frame.key.stateGen == stateGen && frame.key.plannedGen == plannedGen then
      some frame
    else
      none

/-- A cached `QueueFrame` hits iff both `stateGen` and `plannedGen` match exactly. -/
theorem read_batch_queue_cache_sound (frame : QueueFrame) (stateGen plannedGen : Nat) :
    lookupQueueFrame (some frame) stateGen plannedGen = some frame ↔
      frame.key.stateGen = stateGen ∧ frame.key.plannedGen = plannedGen := by
  dsimp only [lookupQueueFrame]
  by_cases hcond :
      (frame.key.stateGen == stateGen && frame.key.plannedGen == plannedGen) = true
  · rw [ite_eq_left hcond]
    simp only [Bool.and_eq_true, beq_iff_eq] at hcond
    exact Iff.intro (fun _ => hcond) (fun _ => rfl)
  · rw [ite_eq_right hcond]
    constructor
    · intro h
      cases h
    · intro heq
      apply absurd _ hcond
      simp only [Bool.and_eq_true, beq_iff_eq]
      exact heq

/-- Changing `plannedGen` alone always invalidates the cached frame, preventing stale
planned-start answers even when `stateGen` is unchanged. -/
theorem read_batch_queue_cache_rejects_stale_planned (frame : QueueFrame)
    (stateGen plannedGen : Nat) (hstale : frame.key.plannedGen ≠ plannedGen) :
    lookupQueueFrame (some frame) stateGen plannedGen = none := by
  dsimp only [lookupQueueFrame]
  have hcond :
      ¬ ((frame.key.stateGen == stateGen && frame.key.plannedGen == plannedGen) = true) := by
    intro h
    simp only [Bool.and_eq_true, beq_iff_eq] at h
    exact hstale h.2
  rw [ite_eq_right hcond]

-- Concrete negative/positive witness: matching stateGen (7) with stale plannedGen (3 vs 4) misses.
private example :
    let frame : QueueFrame :=
      { key := { stateGen := 7, plannedGen := 3 }
        rows := [{ jobId := 101, userIdx := 0, partitionIdx := 0,
                   accountIdx := 0, state := 0, priority := 10 }]
        planned := [(101, 5000)] }
    lookupQueueFrame (some frame) 7 4 = none ∧
      lookupQueueFrame (some frame) 7 3 = some frame := by
  decide

end Purr.ColumnarQueueOpt
