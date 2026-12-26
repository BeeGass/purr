import PurrProofs.Pass

/-!
# Order

A pass is a fold over the queue, so what it decides about a job cannot depend on the jobs
behind it.

* `walk_add`: walking the queue in two stretches is walking it in one.
* `walk_cut`: **backfilling never delays anyone ahead**. Walking the first `k` positions
  does the same, decides the same and leaves the same state, whatever is queued from
  position `k` on.
* `walk_enqueue` and `walk_continued`: **continuing a pass with a new job at the end is one
  pass over the longer queue.** This is at one instant: the walk takes `now` as a
  parameter, and a pass continued later looks at later windows for the new job.
-/

namespace Purr

/-! ## Walking in stretches -/

theorem walk_stops {hard : Shape → Shape → Bool} {now maxStarts : Nat} {s : Sched} {r : Report}
    (h : ¬ (s.pass.valid = true ∧ s.pass.next < s.queue.length ∧ r.starts.length < maxStarts)) (fuel : Nat) :
    Sched.walk hard now maxStarts fuel s r = (s, r) := by
  cases fuel with
  | zero => rfl
  | succ n =>
    unfold Sched.walk
    rw [ite_eq_right h]

theorem walk_add (hard : Shape → Shape → Bool) (now maxStarts a b : Nat) (s : Sched)
    (r : Report) :
    Sched.walk hard now maxStarts (a + b) s r
      = Sched.walk hard now maxStarts b (Sched.walk hard now maxStarts a s r).1
          (Sched.walk hard now maxStarts a s r).2 := by
  induction a generalizing s r with
  | zero => rw [Nat.zero_add]; rfl
  | succ a ih =>
    by_cases c : s.pass.valid = true ∧ s.pass.next < s.queue.length ∧ r.starts.length < maxStarts
    · have one : ∀ n, Sched.walk hard now maxStarts (n + 1) s r
          = Sched.walk hard now maxStarts n (s.visit hard now r).1 (s.visit hard now r).2 := by
        intro n
        show (if _ then _ else _) = _
        rw [ite_eq_left c]
      rw [Nat.succ_add, one, one, ih]
    · rw [walk_stops c, walk_stops c, walk_stops c]

/-! ## Adding to the queue

The pass reads the state only at the entry it looks at and at what that entry names. So
entries, shapes and ranks added elsewhere pass through it untouched. -/

/-- The state with its queue changed by `f`, and shapes and ranks added. -/
def Sched.extend (s : Sched) (f : List Entry → List Entry) (shapes : List Shape)
    (ranks : List (Nat × List Rank)) : Sched :=
  { s with queue := f s.queue, shapes := s.shapes ++ shapes, ranks := s.ranks ++ ranks }

theorem foldl_comm_removeRank {f : List Entry → List Entry} {rs : List Rank}
    (comm : ∀ r ∈ rs, ∀ q, f (removeRank q r) = removeRank (f q) r) (q : List Entry) :
    rs.foldl removeRank (f q) = f (rs.foldl removeRank q) := by
  induction rs generalizing q with
  | nil => rfl
  | cons r rs ih =>
    rw [List.foldl_cons, List.foldl_cons, ← comm r (by simp) q]
    exact ih (fun x hx => comm x (List.mem_cons_of_mem _ hx)) _


theorem extend_getD {s : Sched} {shapes : List Shape} {i : Nat} (h : i < s.shapes.length) :
    (s.shapes ++ shapes).getD i default = s.shapes.getD i default := by
  rw [List.getD_eq_getElem?_getD, List.getD_eq_getElem?_getD, List.getElem?_append_left h]

theorem knownToFail_extend (hard : Shape → Shape → Bool) (s : Sched) (id : Nat)
    (f : List Entry → List Entry) (shapes : List Shape) (ranks : List (Nat × List Rank))
    (known : id < s.shapes.length) (failed : ∀ x ∈ s.pass.failed, x < s.shapes.length) :
    (s.extend f shapes ranks).knownToFail hard id
      = (((s.knownToFail hard id).1.extend f shapes ranks), (s.knownToFail hard id).2) := by
  have any : (s.pass.failed.any fun i =>
        hard (s.shapes.getD id default) ((s.shapes ++ shapes).getD i default))
      = s.pass.failed.any fun i => hard (s.shapes.getD id default) (s.shapes.getD i default) := by
    refine Bool.eq_iff_iff.mpr ?_
    simp only [List.any_eq_true]
    constructor <;> intro ⟨x, hx, c⟩ <;> refine ⟨x, hx, ?_⟩
    · rwa [extend_getD (failed x hx)] at c
    · rwa [extend_getD (failed x hx)]
  unfold Sched.knownToFail Sched.extend
  dsimp only
  rw [extend_getD known, any]
  split
  · rfl
  split
  · rfl
  split <;> rfl

theorem wait_extend (s : Sched) (sh : Shape) (f : List Entry → List Entry) (shapes : List Shape)
    (ranks : List (Nat × List Rank)) :
    (s.extend f shapes ranks).wait sh
      = (((s.wait sh).1.extend f shapes ranks), (s.wait sh).2) := by
  have view : (s.extend f shapes ranks).view = s.view := rfl
  have blocked : (s.extend f shapes ranks).pass = s.pass := rfl
  unfold Sched.wait Sched.waitingReason
  rw [view, blocked]
  dsimp only
  split
  · rfl
  split <;> rfl

theorem planFor_extend (s : Sched) (job : Nat) (sh : Shape) (now : Nat)
    (f : List Entry → List Entry) (shapes : List Shape) (ranks : List (Nat × List Rank)) :
    (s.extend f shapes ranks).planFor job sh now
      = (s.planFor job sh now).extend f shapes ranks := by
  have view : (s.extend f shapes ranks).view = s.view := rfl
  unfold Sched.planFor
  rw [view]
  cases earliest s.view sh now <;> rfl

theorem start_extend (s : Sched) (e : Entry) (sh : Shape) (places : Places) (now : Nat)
    (f : List Entry → List Entry) (shapes : List Shape) (ranks : List (Nat × List Rank))
    (comm : ∀ r ∈ s.ranksOf e.job, ∀ q, f (removeRank q r) = removeRank (f q) r)
    (other : ∀ x ∈ ranks, x.1 ≠ e.job) :
    (s.extend f shapes ranks).start e sh places now
      = (((s.start e sh places now).1.extend f shapes ranks), (s.start e sh places now).2) := by
  have found : ((s.ranks ++ ranks).find? (·.1 == e.job)) = s.ranks.find? (·.1 == e.job) := by
    have : ranks.find? (·.1 == e.job) = none :=
      List.find?_eq_none.mpr fun x hx => by simpa using other x hx
    rw [List.find?_append, this, Option.or_none]
  have filtered : (s.ranks ++ ranks).filter (·.1 != e.job)
      = s.ranks.filter (·.1 != e.job) ++ ranks := by
    rw [List.filter_append]
    congr 1
    exact List.filter_eq_self.mpr fun x hx => by simpa using other x hx
  have comm' : ∀ r ∈ ((s.ranks.find? (·.1 == e.job)).map (·.2)).getD [], ∀ q,
      f (removeRank q r) = removeRank (f q) r := comm
  unfold Sched.start Sched.track Sched.extend
  dsimp only
  rw [found, filtered, foldl_comm_removeRank comm']

theorem settle_extend (s : Sched) (e : Entry) (sh : Shape) (now : Nat) (mayPlan hopeless : Bool)
    (f : List Entry → List Entry) (shapes : List Shape) (ranks : List (Nat × List Rank))
    (comm : ∀ r ∈ s.ranksOf e.job, ∀ q, f (removeRank q r) = removeRank (f q) r)
    (other : ∀ x ∈ ranks, x.1 ≠ e.job) :
    (s.extend f shapes ranks).settle e sh now mayPlan hopeless
      = (((s.settle e sh now mayPlan hopeless).1.extend f shapes ranks),
          (s.settle e sh now mayPlan hopeless).2) := by
  have view : (s.extend f shapes ranks).view = s.view := rfl
  have counted : ({ (s.extend f shapes ranks) with
        remembered := (s.extend f shapes ranks).remembered + 1 } : Sched)
      = ({ s with remembered := s.remembered + 1 } : Sched).extend f shapes ranks := rfl
  have remembered : (s.extend f shapes ranks).remember e.shape sh
      = (s.remember e.shape sh).extend f shapes ranks := rfl
  have found : (s.extend f shapes ranks).found sh now hopeless = s.found sh now hopeless := rfl
  have noted : (if hopeless then s.extend f shapes ranks
        else (s.extend f shapes ranks).remember e.shape sh)
      = (if hopeless then s else s.remember e.shape sh).extend f shapes ranks := by
    split
    · rfl
    · exact remembered
  unfold Sched.settle
  rw [found, counted, noted]
  split
  · exact wait_extend _ _ _ _ _
  cases s.found sh now hopeless with
  | some places =>
    dsimp only
    rw [start_extend s e sh places now f shapes ranks comm other]
  | none =>
    dsimp only
    split
    · rw [planFor_extend, wait_extend]
    · exact wait_extend _ _ _ _ _

theorem consider_extend (hard : Shape → Shape → Bool) (s : Sched) (e : Entry) (now : Nat)
    (f : List Entry → List Entry) (shapes : List Shape) (ranks : List (Nat × List Rank))
    (comm : ∀ r ∈ s.ranksOf e.job, ∀ q, f (removeRank q r) = removeRank (f q) r)
    (known : e.shape < s.shapes.length) (failed : ∀ id ∈ s.pass.failed, id < s.shapes.length)
    (other : ∀ x ∈ ranks, x.1 ≠ e.job) :
    (s.extend f shapes ranks).consider hard e now
      = (((s.consider hard e now).1.extend f shapes ranks), (s.consider hard e now).2) := by
  have shape : (s.extend f shapes ranks).shapes.getD e.shape default
      = s.shapes.getD e.shape default := extend_getD known
  have ask : (if (s.extend f shapes ranks).plain then (s.extend f shapes ranks, false)
        else (s.extend f shapes ranks).knownToFail hard e.shape)
      = (((if s.plain then (s, false) else s.knownToFail hard e.shape).1.extend f shapes ranks),
          (if s.plain then (s, false) else s.knownToFail hard e.shape).2) := by
    show (if s.plain then _ else _) = _
    split
    · rfl
    · exact knownToFail_extend hard s e.shape f shapes ranks known failed
  have asked : (if s.plain then (s, false) else s.knownToFail hard e.shape).1.ranksOf e.job
      = s.ranksOf e.job := by
    split
    · rfl
    · obtain ⟨_, eq⟩ := s.knownToFail_eq hard e.shape
      rw [eq]
      rfl
  unfold Sched.consider
  dsimp only
  rw [shape, show (s.extend f shapes ranks).throttled e = s.throttled e from rfl, ask,
    show (s.extend f shapes ranks).pass.plans = s.pass.plans from rfl,
    show (s.extend f shapes ranks).reserveDepth = s.reserveDepth from rfl]
  cases (s.shapes.getD e.shape default).blocked with
  | some r => rfl
  | none =>
    dsimp only
    split
    · rfl
    exact settle_extend _ e _ now _ _ f shapes ranks (fun r hr => comm r (asked ▸ hr)) other

/-! ## What a pass keeps -/

/-- What walking never changes: the machine, the shapes, the limits of arrays and what each
queue position is about. -/
structure Keeps (s t : Sched) : Prop where
  nodes : t.nodes.map (·.node) = s.nodes.map (·.node)
  parts : t.parts = s.parts
  selectMemory : t.selectMemory = s.selectMemory
  grace : t.grace = s.grace
  shapes : t.shapes = s.shapes
  limits : t.throttles.map (fun x => (x.1, x.2.2)) = s.throttles.map fun x => (x.1, x.2.2)
  queue : t.queue.map Entry.what = s.queue.map Entry.what
  ranks : t.ranks.Sublist s.ranks
  /-- Only shapes of queued jobs are remembered as failed. -/
  failed : ∀ id ∈ t.pass.failed, id ∈ s.pass.failed ∨ ∃ e ∈ s.queue, id = e.shape

theorem Keeps.refl (s : Sched) : Keeps s s :=
  ⟨rfl, rfl, rfl, rfl, rfl, rfl, rfl, List.Sublist.refl _, fun _ h => Or.inl h⟩

theorem entry_of_what {q q' : List Entry} (same : q'.map Entry.what = q.map Entry.what)
    {e : Entry} (h : e ∈ q') : ∃ x ∈ q, x.rank = e.rank ∧ x.job = e.job ∧ x.shape = e.shape := by
  obtain ⟨x, hx, k⟩ := List.mem_map.mp (same ▸ List.mem_map_of_mem (f := Entry.what) h)
  simp only [Entry.what, Prod.mk.injEq] at k
  exact ⟨x, hx, k.1, k.2.1, k.2.2⟩

theorem Keeps.trans {s t u : Sched} (a : Keeps s t) (b : Keeps t u) : Keeps s u := by
  refine ⟨b.nodes.trans a.nodes, b.parts.trans a.parts, b.selectMemory.trans a.selectMemory,
    b.grace.trans a.grace, b.shapes.trans a.shapes, b.limits.trans a.limits,
    b.queue.trans a.queue, b.ranks.trans a.ranks, fun id h => ?_⟩
  rcases b.failed id h with c | ⟨e, he, c⟩
  · exact a.failed id c
  · obtain ⟨x, hx, _, _, same⟩ := entry_of_what a.queue he
    exact Or.inr ⟨x, hx, c.trans same.symm⟩

/-- A state reached by a pass, at the same queue position. -/
def Along (s t : Sched) : Prop := Keeps s t ∧ t.pass.next = s.pass.next

theorem Along.refl (s : Sched) : Along s s := ⟨.refl s, rfl⟩

theorem Along.trans {s t u : Sched} (a : Along s t) (b : Along t u) : Along s u :=
  ⟨a.1.trans b.1, b.2.trans a.2⟩

theorem along_wait (s : Sched) (sh : Shape) : Along s (s.wait sh).1 := by
  obtain ⟨_, eq⟩ := s.waitingReason_eq sh
  show Along s (s.waitingReason sh).1
  rw [eq]
  exact ⟨⟨rfl, rfl, rfl, rfl, rfl, rfl, rfl, List.Sublist.refl _, fun _ h => Or.inl h⟩, rfl⟩

theorem along_planFor (s : Sched) (job : Nat) (sh : Shape) (now : Nat) :
    Along s (s.planFor job sh now) := by
  unfold Sched.planFor
  split
  · rename_i a places _
    refine ⟨⟨?_, rfl, rfl, rfl, rfl, rfl, rfl, List.Sublist.refl _, fun _ h => Or.inl h⟩, rfl⟩
    exact map_foldl_modify_of_keeps Prod.fst
      (fun p n => n.reserve a (plus a sh.limit) p.2.amount) (·.node) (fun _ _ => rfl) places s.nodes
  · exact .refl s

theorem along_start (s : Sched) (e : Entry) (sh : Shape) (places : Places) (now : Nat) :
    Along s (s.start e sh places now).1 := by
  refine ⟨⟨?_, rfl, rfl, rfl, rfl, ?_, foldl_removeRank_what _ _, List.filter_sublist,
    fun _ h => Or.inl h⟩, rfl⟩
  · exact map_foldl_modify_of_keeps Prod.fst
      (fun p n => n.start now (plus now sh.limit) p.2.amount) (·.node) (fun _ _ => rfl)
      places s.nodes
  -- Running counts of arrays change, their limits do not.
  show (List.map _ _) = _
  unfold Sched.start Sched.track
  dsimp only
  cases t : e.throttle.bind fun a => (s.throttles.find? (·.1 == a)).map fun t => (a, t.2.2) with
  | none => rfl
  | some x =>
    obtain ⟨a, m⟩ := x
    obtain ⟨b, _, found⟩ := Option.bind_eq_some_iff.mp t
    obtain ⟨y, hy, eq⟩ := Option.map_eq_some_iff.mp found
    have any : s.throttles.any (·.1 == a) = true := by
      have : y.1 = b := by simpa using List.find?_some hy
      simp only [Prod.mk.injEq] at eq
      exact List.any_eq_true.mpr ⟨y, List.mem_of_find?_eq_some hy, by simp [this, eq.1]⟩
    simp only [any, ite_true, List.map_map]
    refine List.map_congr_left fun z _ => ?_
    simp only [Function.comp]
    split <;> rfl

theorem along_settle (s : Sched) (e : Entry) (sh : Shape) (now : Nat) (mayPlan hopeless : Bool)
    (he : e ∈ s.queue) : Along s (s.settle e sh now mayPlan hopeless).1 := by
  unfold Sched.settle
  have counted : Along s { s with remembered := s.remembered + 1 } :=
    ⟨⟨rfl, rfl, rfl, rfl, rfl, rfl, rfl, List.Sublist.refl _, fun _ h => Or.inl h⟩, rfl⟩
  have noted : Along s (s.remember e.shape sh) := by
    refine ⟨⟨rfl, rfl, rfl, rfl, rfl, rfl, rfl, List.Sublist.refl _, fun id h => ?_⟩, rfl⟩
    unfold Sched.remember at h
    dsimp only at h
    split at h
    · rcases List.mem_append.mp h with c | c
      · exact Or.inl c
      · exact Or.inr ⟨e, he, List.mem_singleton.mp c⟩
    · exact Or.inl h
  split
  · exact counted.trans (along_wait _ _)
  cases s.found sh now hopeless with
  | some places => exact along_start _ _ _ _ _
  | none =>
    dsimp only
    have looked : Along s (if hopeless then s else s.remember e.shape sh) := by
      split
      · exact .refl s
      · exact noted
    generalize (if hopeless then s else s.remember e.shape sh) = t at looked ⊢
    refine looked.trans (Along.trans ?_ (along_wait _ _))
    split
    · exact along_planFor _ _ _ _
    · exact .refl _

theorem along_consider (hard : Shape → Shape → Bool) (s : Sched) (e : Entry) (now : Nat)
    (he : e ∈ s.queue) : Along s (s.consider hard e now).1 := by
  unfold Sched.consider
  dsimp only
  split
  · exact .refl s
  split
  · exact .refl s
  have asked : ∃ failedIn, (if s.plain then (s, false) else s.knownToFail hard e.shape).1
      = { s with pass := { s.pass with failedIn := failedIn } } := by
    split
    · exact ⟨_, rfl⟩
    · exact s.knownToFail_eq hard e.shape
  obtain ⟨failedIn, asked⟩ := asked
  rw [asked]
  have first : Along s { s with pass := { s.pass with failedIn := failedIn } } :=
    ⟨⟨rfl, rfl, rfl, rfl, rfl, rfl, rfl, List.Sublist.refl _, fun _ h => Or.inl h⟩, rfl⟩
  exact first.trans (along_settle _ e _ now _ _ he)

theorem keeps_visit (hard : Shape → Shape → Bool) (s : Sched) (now : Nat) (r : Report) :
    Keeps s (s.visit hard now r).1 ∧ (s.visit hard now r).1.pass.next = s.pass.next + 1 := by
  unfold Sched.visit
  dsimp only
  have moved : Keeps s { s with pass := { s.pass with next := s.pass.next + 1 } } :=
    ⟨rfl, rfl, rfl, rfl, rfl, rfl, rfl, List.Sublist.refl _, fun _ h => Or.inl h⟩
  split
  · exact ⟨moved, rfl⟩
  rename_i e found
  split
  · exact ⟨moved, rfl⟩
  have mem : e ∈ s.queue := List.mem_of_getElem? found
  have considered := along_consider hard
    { s with pass := { s.pass with next := s.pass.next + 1 } } e now mem
  have all := moved.trans considered.1
  split
  · exact ⟨all, considered.2⟩
  split
  · exact ⟨all, considered.2⟩
  refine ⟨{ all with queue := Eq.trans ?_ all.queue }, considered.2⟩
  refine map_modify_of_keeps Entry.what (fun _ => ?_) _ _
  rfl

/-! ## One position of an extended state -/

theorem visit_extend (hard : Shape → Shape → Bool) (s : Sched) (now : Nat) (r : Report)
    (f : List Entry → List Entry) (shapes : List Shape) (ranks : List (Nat × List Rank))
    (get : (f s.queue)[s.pass.next]? = s.queue[s.pass.next]?)
    (modify : ∀ q : List Entry, q.length = s.queue.length → ∀ g,
      f (q.modify s.pass.next g) = (f q).modify s.pass.next g)
    (comm : ∀ e ∈ s.queue, ∀ x ∈ s.ranksOf e.job, ∀ q,
      f (removeRank q x) = removeRank (f q) x)
    (known : ∀ e ∈ s.queue, e.shape < s.shapes.length)
    (failed : ∀ id ∈ s.pass.failed, id < s.shapes.length)
    (other : ∀ e ∈ s.queue, ∀ x ∈ ranks, x.1 ≠ e.job) :
    (s.extend f shapes ranks).visit hard now r
      = (((s.visit hard now r).1.extend f shapes ranks), (s.visit hard now r).2) := by
  unfold Sched.visit
  dsimp only
  rw [show (s.extend f shapes ranks).pass = s.pass from rfl,
    show (s.extend f shapes ranks).queue = f s.queue from rfl, get]
  cases found : s.queue[s.pass.next]? with
  | none => rfl
  | some e =>
    dsimp only
    split
    · rfl
    have mem : e ∈ s.queue := List.mem_of_getElem? found
    have asked : ({ (s.extend f shapes ranks) with
          pass := { s.pass with next := s.pass.next + 1 } } : Sched).consider hard e now
        = ((({ s with pass := { s.pass with next := s.pass.next + 1 } } : Sched).consider hard e
              now).1.extend f shapes ranks,
            (({ s with pass := { s.pass with next := s.pass.next + 1 } } : Sched).consider hard e
              now).2) :=
      consider_extend hard { s with pass := { s.pass with next := s.pass.next + 1 } } e now f
        shapes ranks (comm e mem) (known e mem) failed (other e mem)
    erw [asked]
    dsimp only
    have keeps := (along_consider hard
      { s with pass := { s.pass with next := s.pass.next + 1 } } e now mem).1
    have length : (({ s with pass := { s.pass with next := s.pass.next + 1 } } : Sched).consider
        hard e now).1.queue.length = s.queue.length := by
      have := congrArg List.length keeps.queue
      simpa using this
    generalize ({ s with pass := { s.pass with next := s.pass.next + 1 } } : Sched).consider hard e
      now = c at length ⊢
    split
    · rfl
    split
    · rfl
    refine Prod.ext ?_ rfl
    show ({ (c.1.extend f shapes ranks) with queue := _ } : Sched) = _
    unfold Sched.extend
    dsimp only
    rw [← modify _ length]

/-! ## Jobs behind -/

/-- The state with the queue cut off after position `k`. -/
def Sched.cut (s : Sched) (k : Nat) : Sched := { s with queue := s.queue.take k }

theorem cut_eq (s : Sched) (k : Nat) : s.cut k = s.extend (List.take k) [] [] := by
  simp [Sched.cut, Sched.extend]

theorem removeRank_cons (x : Entry) (q : List Entry) (r : Rank) :
    removeRank (x :: q) r
      = if x.rank == r && !x.dead then { x with dead := true } :: q else x :: removeRank q r := by
  unfold removeRank
  rw [List.findIdx?_cons]
  cases c : (x.rank == r && !x.dead)
  · simp only [Bool.false_eq_true, ite_false]
    cases q.findIdx? fun e => e.rank == r && !e.dead <;> rfl
  · rfl

theorem removeRank_take (q : List Entry) (r : Rank) (k : Nat) :
    (removeRank q r).take k = removeRank (q.take k) r := by
  induction q generalizing k with
  | nil => simp [removeRank]
  | cons x q ih =>
    cases k with
    | zero => simp [removeRank]
    | succ k =>
      rw [List.take_succ_cons, removeRank_cons, removeRank_cons]
      split
      · rfl
      · rw [List.take_succ_cons, ih]

theorem removeRank_append {tail : List Entry} {r : Rank} (none_ : ∀ x ∈ tail, x.rank ≠ r)
    (q : List Entry) : removeRank q r ++ tail = removeRank (q ++ tail) r := by
  induction q with
  | nil =>
    have no : tail.findIdx? (fun e => e.rank == r && !e.dead) = none :=
      List.findIdx?_eq_none_iff.mpr fun x hx => by simp [none_ x hx]
    show tail = removeRank tail r
    unfold removeRank
    rw [no]
  | cons x q ih =>
    rw [List.cons_append, removeRank_cons, removeRank_cons]
    split
    · rfl
    · rw [List.cons_append, ih]

theorem modify_append {tail : List Entry} (g : Entry → Entry) (q : List Entry) {i : Nat}
    (h : i < q.length) : q.modify i g ++ tail = (q ++ tail).modify i g := by
  induction q generalizing i with
  | nil => cases h
  | cons x q ih =>
    cases i with
    | zero => rfl
    | succ i =>
      rw [List.cons_append, List.modify_succ_cons, List.modify_succ_cons, List.cons_append,
        ih (by simpa using h)]

/-- What a pass needs of the state it is in: names in range. -/
structure Named (s : Sched) : Prop where
  known : ∀ e ∈ s.queue, e.shape < s.shapes.length
  failed : ∀ id ∈ s.pass.failed, id < s.shapes.length

theorem Named.kept {s t : Sched} (h : Named s) (k : Keeps s t) : Named t := by
  refine ⟨fun e he => ?_, fun id hid => ?_⟩
  · obtain ⟨x, hx, _, _, same⟩ := entry_of_what k.queue he
    rw [k.shapes, ← same]
    exact h.known x hx
  · rw [k.shapes]
    rcases k.failed id hid with c | ⟨x, hx, c⟩
    · exact h.failed id c
    · exact c ▸ h.known x hx

theorem walk_step {hard : Shape → Shape → Bool} {now maxStarts : Nat} {s : Sched} {r : Report}
    (h : s.pass.valid = true ∧ s.pass.next < s.queue.length ∧ r.starts.length < maxStarts) (fuel : Nat) :
    Sched.walk hard now maxStarts (fuel + 1) s r
      = Sched.walk hard now maxStarts fuel (s.visit hard now r).1 (s.visit hard now r).2 := by
  show (if _ then _ else _) = _
  rw [ite_eq_left h]

/-- **Backfilling never delays anyone ahead.** A pass walked up to position `k` decides the
same, and leaves the same state, whatever is queued from position `k` on. -/
theorem walk_cut (hard : Shape → Shape → Bool) (now maxStarts k : Nat) :
    ∀ fuel s r, s.pass.next + fuel ≤ k → Named s →
      Sched.walk hard now maxStarts fuel (s.cut k) r
        = (((Sched.walk hard now maxStarts fuel s r).1.cut k),
            (Sched.walk hard now maxStarts fuel s r).2) := by
  intro fuel
  induction fuel with
  | zero => intros; rfl
  | succ n ih =>
    intro s r le named
    have lt : s.pass.next < k := by omega
    have cond : ((s.cut k).pass.valid = true ∧ (s.cut k).pass.next < (s.cut k).queue.length ∧
          r.starts.length < maxStarts)
        ↔ (s.pass.valid = true ∧ s.pass.next < s.queue.length ∧ r.starts.length < maxStarts) := by
      refine and_congr Iff.rfl ?_
      show (s.pass.next < (s.queue.take k).length ∧ _) ↔ _
      rw [List.length_take]
      omega
    by_cases c : s.pass.valid = true ∧ s.pass.next < s.queue.length ∧ r.starts.length < maxStarts
    · obtain ⟨keeps, next⟩ := keeps_visit hard s now r
      have visit : (s.cut k).visit hard now r
          = (((s.visit hard now r).1.cut k), (s.visit hard now r).2) := by
        rw [cut_eq, cut_eq]
        exact visit_extend hard s now r (List.take k) [] [] (List.getElem?_take_of_lt lt)
          (fun q _ g => List.take_modify _ _ _ _) (fun _ _ x _ q => removeRank_take q x k)
          named.known named.failed (fun _ _ _ h => by cases h)
      rw [walk_step c, walk_step (cond.mpr c), visit]
      exact ih _ _ (by omega) (named.kept keeps)
    · rw [walk_stops c, walk_stops (fun h => c (cond.mp h))]

/-! ## Entries, shapes and ranks added at the end -/

/-- What walking needs to know of an addition: it is about other jobs than the queue. -/
structure Apart (s : Sched) (tail : List Entry) (ranks : List (Nat × List Rank))
    (jobs : List Nat) : Prop where
  queue : ∀ e ∈ s.queue, e.job ∉ jobs
  tail : ∀ x ∈ tail, x.rank.job ∈ jobs
  ranks : ∀ x ∈ ranks, x.1 ∈ jobs
  named : ∀ p ∈ s.ranks, ∀ x ∈ p.2, x.job = p.1

theorem Apart.kept {s t : Sched} {tail : List Entry} {ranks : List (Nat × List Rank)}
    {jobs : List Nat} (h : Apart s tail ranks jobs) (k : Keeps s t) : Apart t tail ranks jobs := by
  refine ⟨fun e he => ?_, h.tail, h.ranks, fun p hp => h.named p (k.ranks.subset hp)⟩
  obtain ⟨x, hx, _, job, _⟩ := entry_of_what k.queue he
  exact job ▸ h.queue x hx

theorem walk_append (hard : Shape → Shape → Bool) (now maxStarts : Nat) (tail : List Entry)
    (shapes : List Shape) (ranks : List (Nat × List Rank)) (jobs : List Nat) :
    ∀ fuel s r, s.pass.next + fuel ≤ s.queue.length → Named s → Apart s tail ranks jobs →
      Sched.walk hard now maxStarts fuel (s.extend (· ++ tail) shapes ranks) r
        = (((Sched.walk hard now maxStarts fuel s r).1.extend (· ++ tail) shapes ranks),
            (Sched.walk hard now maxStarts fuel s r).2) := by
  intro fuel
  induction fuel with
  | zero => intros; rfl
  | succ n ih =>
    intro s r le named apart
    have cond : ((s.extend (· ++ tail) shapes ranks).pass.valid = true ∧
          (s.extend (· ++ tail) shapes ranks).pass.next
            < (s.extend (· ++ tail) shapes ranks).queue.length ∧ r.starts.length < maxStarts)
        ↔ (s.pass.valid = true ∧ s.pass.next < s.queue.length ∧ r.starts.length < maxStarts) := by
      refine and_congr Iff.rfl ?_
      show (s.pass.next < (s.queue ++ tail).length ∧ _) ↔ _
      rw [List.length_append]
      omega
    by_cases c : s.pass.valid = true ∧ s.pass.next < s.queue.length ∧ r.starts.length < maxStarts
    · obtain ⟨keeps, next⟩ := keeps_visit hard s now r
      have comm : ∀ e ∈ s.queue, ∀ x ∈ s.ranksOf e.job, ∀ q : List Entry,
          removeRank q x ++ tail = removeRank (q ++ tail) x := by
        intro e he x hx q
        refine removeRank_append (fun y hy same => apart.queue e he ?_) q
        obtain ⟨p, hp, pj, xp⟩ := ranksOf_mem hx
        have := apart.tail y hy
        rwa [same, apart.named p hp x xp, pj] at this
      have visit := visit_extend hard s now r (· ++ tail) shapes ranks
        (List.getElem?_append_left c.2.1)
        (fun q length g => modify_append g q (by rw [length]; exact c.2.1))
        comm named.known named.failed
        (fun e he x hx same => apart.queue e he (same ▸ apart.ranks x hx))
      have length : (s.visit hard now r).1.queue.length = s.queue.length := by
        have := congrArg List.length keeps.queue
        simpa using this
      rw [walk_step c, walk_step (cond.mpr c), visit]
      exact ih _ _ (by omega) (named.kept keeps) (apart.kept keeps)
    · rw [walk_stops c, walk_stops (fun h => c (cond.mp h))]

/-! ## Queueing a job behind everyone -/

/-- The partition's tier, which ranks come from. -/
def Sched.tierOf (s : Sched) (part : Nat) : Nat :=
  ((s.parts.getD part none).map (·.priorityTier)).getD 1

/-- What `enqueue` adds when everything queued is ahead of the job: the shapes known
afterwards, the job's entries in order, and their ranks. -/
def additions (shapeFor : Nat → Except Impossible Shape) (rankFor : Nat → Rank) (job : Nat)
    (array : Option Nat) : List Nat → List Shape → List Entry →
    List Shape × List Entry × List Rank
  | [], shapes, tail => (shapes, tail, [])
  | part :: rest, shapes, tail =>
    match shapeFor part with
    | .error _ => additions shapeFor rankFor job array rest shapes tail
    | .ok sh =>
      let found := shapes.findIdx? (· == sh)
      let entry : Entry := ⟨rankFor part, job, found.getD shapes.length, array, .none, false⟩
      let out := additions shapeFor rankFor job array rest
        (if found.isSome then shapes else shapes ++ [sh])
        (tail.insertIdx (insertPos tail (rankFor part)) entry)
      (out.1, out.2.1, rankFor part :: out.2.2)

theorem additions_grows (shapeFor : Nat → Except Impossible Shape) (rankFor : Nat → Rank)
    (job : Nat) (array : Option Nat) (parts : List Nat) (shapes : List Shape) (tail : List Entry) :
    ∃ extra, (additions shapeFor rankFor job array parts shapes tail).1 = shapes ++ extra := by
  induction parts generalizing shapes tail with
  | nil => exact ⟨[], (List.append_nil _).symm⟩
  | cons part rest ih =>
    unfold additions
    split
    · exact ih _ _
    rename_i sh _
    dsimp only
    split
    · exact ih _ _
    · obtain ⟨extra, e⟩ := ih (shapes ++ [sh]) _
      exact ⟨sh :: extra, by rw [e, List.append_assoc]; rfl⟩

theorem additions_tail_job (shapeFor : Nat → Except Impossible Shape) (rankFor : Nat → Rank)
    (job : Nat) (array : Option Nat) (mine : ∀ p, (rankFor p).job = job) (parts : List Nat)
    (shapes : List Shape) (tail : List Entry) (h : ∀ x ∈ tail, x.rank.job = job) :
    ∀ x ∈ (additions shapeFor rankFor job array parts shapes tail).2.1, x.rank.job = job := by
  induction parts generalizing shapes tail with
  | nil => exact h
  | cons part rest ih =>
    unfold additions
    split
    · exact ih _ _ h
    dsimp only
    refine ih _ _ fun x hx => ?_
    rcases mem_insert hx with c | c
    · rw [c]
      exact mine part
    · exact h x c

theorem insertIdx_append {α : Type} (q tail : List α) (k : Nat) (a : α) :
    (q ++ tail).insertIdx (q.length + k) a = q ++ tail.insertIdx k a := by
  induction q with
  | nil => simp
  | cons x q ih =>
    rw [List.cons_append, List.length_cons, show q.length + 1 + k = (q.length + k) + 1 by omega,
      List.insertIdx_succ_cons, ih, List.cons_append]

theorem insertPos_append {q tail : List Entry} {r : Rank} (ahead : ∀ e ∈ q, e.rank.le r = true) :
    insertPos (q ++ tail) r = q.length + insertPos tail r := by
  unfold insertPos
  rw [List.takeWhile_append_of_pos ahead, List.length_append]

theorem enqueueIn_behind (s : Sched) (q : List Entry) (job priority : Nat) (res : Request)
    (limit : Nat) (oneClient : Bool) (throttle : Option (Nat × Nat))
    (gres nodeName : String → Option Nat) (seen : s.pass.next ≤ q.length) (part : Nat)
    (ahead : ∀ e ∈ q, e.rank.le (Rank.new (s.tierOf part) priority job) = true)
    (shapes : List Shape) (tail : List Entry) (acc : List Rank) :
    Sched.enqueueIn job priority res limit oneClient throttle gres nodeName
        ({ s with queue := q ++ tail, shapes := shapes }, acc) part
      = match s.shapeFor part res limit oneClient gres nodeName with
        | .error _ => ({ s with queue := q ++ tail, shapes := shapes }, acc)
        | .ok sh =>
          let rank := Rank.new (s.tierOf part) priority job
          ({ s with
              queue := q ++ tail.insertIdx (insertPos tail rank)
                ⟨rank, job, (shapes.findIdx? (· == sh)).getD shapes.length, throttle.map (·.1),
                  .none, false⟩,
              shapes := if (shapes.findIdx? (· == sh)).isSome then shapes else shapes ++ [sh] },
            acc ++ [rank]) := by
  have shape : ({ s with queue := q ++ tail, shapes := shapes } : Sched).shapeFor part res limit
      oneClient gres nodeName = s.shapeFor part res limit oneClient gres nodeName := rfl
  unfold Sched.enqueueIn
  dsimp only
  rw [shape]
  cases s.shapeFor part res limit oneClient gres nodeName with
  | error x => rfl
  | ok sh =>
    have intern : ({ s with queue := q ++ tail, shapes := shapes } : Sched).intern sh
        = ({ s with queue := q ++ tail, shapes :=
              if (shapes.findIdx? (· == sh)).isSome then shapes else shapes ++ [sh] },
            (shapes.findIdx? (· == sh)).getD shapes.length) := by
      unfold Sched.intern
      cases shapes.findIdx? (· == sh) <;> simp
    have tier : ((s.parts.getD part none).map (·.priorityTier)).getD 1 = s.tierOf part := rfl
    have pos : insertPos (q ++ tail) (Rank.new (s.tierOf part) priority job)
        = q.length + insertPos tail (Rank.new (s.tierOf part) priority job) :=
      insertPos_append ahead
    have behind : ¬ q.length + insertPos tail (Rank.new (s.tierOf part) priority job)
        < s.pass.next := by omega
    dsimp only
    rw [intern]
    dsimp only
    rw [tier, pos, ite_eq_right behind, insertIdx_append]

theorem foldl_enqueueIn (s : Sched) (q : List Entry) (job priority : Nat) (res : Request)
    (limit : Nat) (oneClient : Bool) (throttle : Option (Nat × Nat))
    (gres nodeName : String → Option Nat) (seen : s.pass.next ≤ q.length) (parts : List Nat)
    (ahead : ∀ p ∈ parts, ∀ e ∈ q, e.rank.le (Rank.new (s.tierOf p) priority job) = true)
    (shapes : List Shape) (tail : List Entry) (acc : List Rank) :
    parts.foldl (Sched.enqueueIn job priority res limit oneClient throttle gres nodeName)
        ({ s with queue := q ++ tail, shapes := shapes }, acc)
      = ({ s with
            queue := q ++ (additions (fun p => s.shapeFor p res limit oneClient gres nodeName)
              (fun p => Rank.new (s.tierOf p) priority job) job (throttle.map (·.1)) parts shapes
              tail).2.1,
            shapes := (additions (fun p => s.shapeFor p res limit oneClient gres nodeName)
              (fun p => Rank.new (s.tierOf p) priority job) job (throttle.map (·.1)) parts shapes
              tail).1 },
          acc ++ (additions (fun p => s.shapeFor p res limit oneClient gres nodeName)
            (fun p => Rank.new (s.tierOf p) priority job) job (throttle.map (·.1)) parts shapes
            tail).2.2) := by
  induction parts generalizing shapes tail acc with
  | nil => simp [additions]
  | cons part rest ih =>
    have later : ∀ p ∈ rest, ∀ e ∈ q, e.rank.le (Rank.new (s.tierOf p) priority job) = true :=
      fun p hp => ahead p (List.mem_cons_of_mem _ hp)
    rw [List.foldl_cons, enqueueIn_behind s q job priority res limit oneClient throttle gres
      nodeName seen part (ahead part (by simp))]
    unfold additions
    cases s.shapeFor part res limit oneClient gres nodeName with
    | error x => exact ih later _ _ _
    | ok sh =>
      dsimp only
      rw [ih later, List.append_assoc]
      rfl

/-- The additions of queueing a job in `s`. -/
def Sched.additionsFor (s : Sched) (job priority : Nat) (parts : List Nat) (res : Request)
    (limit : Nat) (oneClient : Bool) (throttle : Option (Nat × Nat))
    (gres nodeName : String → Option Nat) : List Shape × List Entry × List Rank :=
  additions (fun p => s.shapeFor p res limit oneClient gres nodeName)
    (fun p => Rank.new (s.tierOf p) priority job) job (throttle.map (·.1)) parts s.shapes []

/-- An array that is already known with this limit, or no array: nothing to note. -/
def QuietArray (s : Sched) (throttle : Option (Nat × Nat)) : Prop :=
  ∀ a m, throttle = some (a, m) →
    (∃ t ∈ s.throttles, t.1 = a) ∧ ∀ t ∈ s.throttles, t.1 = a → t.2.2 = m

theorem map_eq_self_of {α : Type} {f : α → α} {l : List α} (h : ∀ x ∈ l, f x = x) :
    l.map f = l := by
  induction l with
  | nil => rfl
  | cons a l ih => rw [List.map_cons, h a (by simp), ih fun x hx => h x (List.mem_cons_of_mem _ hx)]

theorem limitArray_quiet {s : Sched} {throttle : Option (Nat × Nat)} (h : QuietArray s throttle) :
    s.limitArray throttle = s := by
  unfold Sched.limitArray
  cases throttle with
  | none => rfl
  | some x =>
    obtain ⟨a, m⟩ := x
    obtain ⟨⟨t, ht, ta⟩, limits⟩ := h a m rfl
    have any : s.throttles.any (·.1 == a) = true := List.any_eq_true.mpr ⟨t, ht, by simp [ta]⟩
    dsimp only
    rw [ite_eq_left any]
    have same : s.throttles.map (fun t => if t.1 == a then (t.1, t.2.1, m) else t)
        = s.throttles := by
      refine map_eq_self_of fun x hx => ?_
      split
      · rename_i xa
        have := limits x hx (by simpa using xa)
        rw [← this]
      · rfl
    rw [same]

theorem QuietArray.kept {s t : Sched} {throttle : Option (Nat × Nat)} (h : QuietArray s throttle)
    (k : Keeps s t) : QuietArray t throttle := by
  intro a m e
  obtain ⟨⟨x, hx, xa⟩, limits⟩ := h a m e
  have there : ∀ y ∈ s.throttles, ∃ z ∈ t.throttles, z.1 = y.1 ∧ z.2.2 = y.2.2 := by
    intro y hy
    have : (y.1, y.2.2) ∈ t.throttles.map fun x => (x.1, x.2.2) := by
      rw [k.limits]
      exact List.mem_map.mpr ⟨y, hy, rfl⟩
    obtain ⟨z, hz, eq⟩ := List.mem_map.mp this
    simp only [Prod.mk.injEq] at eq
    exact ⟨z, hz, eq.1, eq.2⟩
  have back : ∀ z ∈ t.throttles, ∃ y ∈ s.throttles, y.1 = z.1 ∧ y.2.2 = z.2.2 := by
    intro z hz
    have : (z.1, z.2.2) ∈ s.throttles.map fun x => (x.1, x.2.2) := by
      rw [← k.limits]
      exact List.mem_map.mpr ⟨z, hz, rfl⟩
    obtain ⟨y, hy, eq⟩ := List.mem_map.mp this
    simp only [Prod.mk.injEq] at eq
    exact ⟨y, hy, eq.1, eq.2⟩
  obtain ⟨z, hz, za, _⟩ := there x hx
  refine ⟨⟨z, hz, za.trans xa⟩, fun w hw wa => ?_⟩
  obtain ⟨y, hy, yj, ym⟩ := back w hw
  rw [← ym]
  exact limits y hy (yj.trans wa)

/-- Queueing a job behind everyone only adds to the queue, the shapes and the ranks. -/
theorem enqueue_behind (s : Sched) (job priority : Nat) (parts : List Nat) (res : Request)
    (limit : Nat) (oneClient : Bool) (throttle : Option (Nat × Nat))
    (gres nodeName : String → Option Nat) (seen : s.pass.next ≤ s.queue.length)
    (ahead : ∀ p ∈ parts, ∀ e ∈ s.queue,
      e.rank.le (Rank.new (s.tierOf p) priority job) = true)
    (quiet : QuietArray s throttle) (new : ∀ x ∈ s.ranks, x.1 ≠ job) (extra : List Shape)
    (grown : (s.additionsFor job priority parts res limit oneClient throttle gres nodeName).1
      = s.shapes ++ extra) :
    s.enqueue job priority parts res limit oneClient throttle gres nodeName
      = s.extend
          (· ++ (s.additionsFor job priority parts res limit oneClient throttle gres nodeName).2.1)
          extra
          [(job, (s.additionsFor job priority parts res limit oneClient throttle gres nodeName).2.2)] := by
  unfold Sched.enqueue
  dsimp only
  rw [limitArray_quiet quiet]
  have start : (s, ([] : List Rank))
      = ({ s with queue := s.queue ++ [], shapes := s.shapes }, []) := by
    rw [List.append_nil]
  rw [start, foldl_enqueueIn s s.queue job priority res limit oneClient throttle gres nodeName
    seen parts ahead]
  have ranks : s.ranks.filter (·.1 != job) = s.ranks :=
    List.filter_eq_self.mpr fun x hx => by simpa using new x hx
  unfold Sched.additionsFor at grown ⊢
  unfold Sched.extend
  dsimp only
  rw [ranks, grown, List.nil_append]

/-! ## Views of the same machine give the same shapes -/

theorem any_nodes {v v' : View} (same : v'.map Seen.node = v.map Seen.node) (f : Node → Bool) :
    (v'.any fun n => f n.node) = v.any fun n => f n.node := by
  have : ∀ w : View, (w.any fun n => f n.node) = (w.map Seen.node).any f := fun w => by
    rw [List.any_map]
    rfl
  rw [this, this, same]

theorem get_nodes {α : Type} {v v' : View} (same : v'.map Seen.node = v.map Seen.node)
    (f : Node → α) (i : Nat) :
    ((v'[i]?).map fun n => f n.node) = (v[i]?).map fun n => f n.node := by
  have : ∀ w : View, ((w[i]?).map fun n => f n.node) = ((w.map Seen.node)[i]?).map f := fun w => by
    rw [List.getElem?_map, Option.map_map]
    rfl
  rw [this, this, same]

theorem choose_nodes {v v' : View} (same : v'.map Seen.node = v.map Seen.node) (sh : Shape)
    (room : List (Nat × Nat)) : choose v' sh room = choose v sh room := by
  have key : chooseKey v' sh = chooseKey v sh := by
    funext byRoom p
    unfold chooseKey
    rw [get_nodes same (·.weight)]
  unfold choose pick
  rw [key]

theorem checkPossible_nodes {v v' : View} (same : v'.map Seen.node = v.map Seen.node)
    (sh : Shape) (l : List Nat) : checkPossible v' sh l = checkPossible v sh l := by
  have filter : ∀ {α : Type} (f : Nat → Node → α) (l : List Nat),
      (l.filterMap fun i => v'[i]?.map fun n => f i n.node)
        = l.filterMap fun i => v[i]?.map fun n => f i n.node := by
    intro α f l
    congr 1
    funext i
    exact get_nodes same (f i) i
  unfold checkPossible wholeRooms
  simp only [filter (fun i n => (i, n.maxTasks sh (min sh.nodeTasks sh.tasks) n.cap)),
    filter (fun _ n => n), choose_nodes same]

theorem shapeOf_nodes {v v' : View} (same : v'.map Seen.node = v.map Seen.node)
    (parts : List (Option Partition)) (selectMemory : Bool) (part : Nat) (res : Request)
    (limit grace : Nat) (oneClient : Bool) (gres nodeName : String → Option Nat) :
    shapeOf v' parts selectMemory part res limit grace oneClient gres nodeName
      = shapeOf v parts selectMemory part res limit grace oneClient gres nodeName := by
  have step : ∀ a b, gresStep v' a b gres = gresStep v a b gres := by
    intro a b
    funext out g
    have any : ∀ kind o, (v'.any fun n => n.node.isSharedAs kind o)
        = v.any fun n => n.node.isSharedAs kind o := fun kind o =>
      any_nodes same (·.isSharedAs kind o)
    unfold gresStep
    simp only [any]
  have raw : ∀ (p : Partition) (required : List Nat),
      rawShape v' p selectMemory part res limit grace oneClient required gres
        = rawShape v p selectMemory part res limit grace oneClient required gres := by
    intro p required
    unfold rawShape shapeGres
    simp only [step]
  have holds : ∀ sh : Shape, couldHoldAt v' sh = couldHoldAt v sh := by
    intro sh
    funext i
    have := get_nodes same (·.couldHold sh) i
    unfold couldHoldAt
    cases a : v'[i]? <;> cases b : v[i]? <;> rw [a, b] at this <;> simp at this ⊢ <;>
      exact this
  unfold shapeOf
  simp only [raw, holds, checkPossible_nodes same]

/-! ## Continuing a pass -/

/-- **Continuing a pass with a new job at the end is one pass over the longer queue.**
Queueing a job behind everyone and walking the part of the queue ahead of it give the same
in either order: the same reports, and the same state afterwards. -/
theorem walk_enqueue (hard : Shape → Shape → Bool) {s : Sched} {now : Nat} (w : Walking s now)
    (job priority : Nat) (parts : List Nat) (res : Request) (limit : Nat) (oneClient : Bool)
    (throttle : Option (Nat × Nat)) (gres nodeName : String → Option Nat)
    (failed : ∀ id ∈ s.pass.failed, id < s.shapes.length)
    (new : ∀ e ∈ s.queue, e.job ≠ job) (unranked : ∀ x ∈ s.ranks, x.1 ≠ job)
    (quiet : QuietArray s throttle)
    (ahead : ∀ p ∈ parts, ∀ e ∈ s.queue,
      e.rank.le (Rank.new (s.tierOf p) priority job) = true)
    (maxStarts fuel : Nat) (r : Report) (within : s.pass.next + fuel ≤ s.queue.length) :
    Sched.walk hard now maxStarts fuel
        (s.enqueue job priority parts res limit oneClient throttle gres nodeName) r
      = ((Sched.walk hard now maxStarts fuel s r).1.enqueue job priority parts res limit
            oneClient throttle gres nodeName,
          (Sched.walk hard now maxStarts fuel s r).2) := by
  have named : Named s := ⟨fun e he => (w.inv.sound.entries e he).1, failed⟩
  -- What walking keeps, and that it stays within the queue.
  have kept : ∀ fuel s r, Keeps s (Sched.walk hard now maxStarts fuel s r).1 ∧
      (s.pass.next + fuel ≤ s.queue.length →
        (Sched.walk hard now maxStarts fuel s r).1.pass.next
          ≤ (Sched.walk hard now maxStarts fuel s r).1.queue.length) := by
    intro fuel
    induction fuel with
    | zero =>
      intro s r
      refine ⟨.refl s, fun h => ?_⟩
      show s.pass.next ≤ s.queue.length
      omega
    | succ n ih =>
      intro s r
      by_cases c : s.pass.valid = true ∧ s.pass.next < s.queue.length ∧ r.starts.length < maxStarts
      · obtain ⟨k, next⟩ := keeps_visit hard s now r
        rw [walk_step c]
        obtain ⟨k', le⟩ := ih (s.visit hard now r).1 (s.visit hard now r).2
        refine ⟨k.trans k', fun h => le ?_⟩
        have : (s.visit hard now r).1.queue.length = s.queue.length := by
          have := congrArg List.length k.queue
          simpa using this
        omega
      · rw [walk_stops c]
        exact ⟨.refl s, fun h => by
          show s.pass.next ≤ s.queue.length
          omega⟩
  obtain ⟨keeps, stays⟩ := kept fuel s r
  have stays := stays within
  -- The same is added to the state before the walk and after it.
  have basis : (Sched.walk hard now maxStarts fuel s r).1.view.map Seen.node
      = s.view.map Seen.node := by
    rw [view_nodes, view_nodes, keeps.nodes]
  have same : (Sched.walk hard now maxStarts fuel s r).1.additionsFor job priority parts res limit
      oneClient throttle gres nodeName
      = s.additionsFor job priority parts res limit oneClient throttle gres nodeName := by
    have shape : (fun p => (Sched.walk hard now maxStarts fuel s r).1.shapeFor p res limit
        oneClient gres nodeName) = fun p => s.shapeFor p res limit oneClient gres nodeName := by
      funext p
      unfold Sched.shapeFor
      rw [keeps.parts, keeps.selectMemory, keeps.grace, shapeOf_nodes basis]
    have rank : (fun p => Rank.new ((Sched.walk hard now maxStarts fuel s r).1.tierOf p) priority
        job) = fun p => Rank.new (s.tierOf p) priority job := by
      funext p
      unfold Sched.tierOf
      rw [keeps.parts]
    unfold Sched.additionsFor
    rw [shape, rank, keeps.shapes]
  obtain ⟨extra, grown⟩ : ∃ extra, (s.additionsFor job priority parts res limit oneClient
      throttle gres nodeName).1 = s.shapes ++ extra := by
    unfold Sched.additionsFor
    exact additions_grows _ _ _ _ _ _ _
  have before := enqueue_behind s job priority parts res limit oneClient throttle gres nodeName
    (by omega) ahead quiet unranked extra grown
  have after := enqueue_behind (Sched.walk hard now maxStarts fuel s r).1 job priority parts res
    limit oneClient throttle gres nodeName stays
    (fun p hp e he => by
      obtain ⟨x, hx, rank, _, _⟩ := entry_of_what keeps.queue he
      have tier : (Sched.walk hard now maxStarts fuel s r).1.tierOf p = s.tierOf p := by
        unfold Sched.tierOf
        rw [keeps.parts]
      rw [tier, ← rank]
      exact ahead p hp x hx)
    (quiet.kept keeps) (fun x hx => unranked x (keeps.ranks.subset hx)) extra
    (by rw [same, keeps.shapes]; exact grown)
  rw [same] at after
  rw [before, after]
  refine walk_append hard now maxStarts _ extra _ [job] fuel s r within named
    ⟨fun e he c => new e he (List.mem_singleton.mp c), fun x hx => ?_, fun x hx => ?_,
      w.inv.sound.ranks_jobs⟩
  · exact List.mem_singleton.mpr (additions_tail_job _ _ job _ (fun _ => rfl) _ _ _
      (fun _ h => by cases h) x hx)
  · rw [List.mem_singleton.mp hx]
    exact List.mem_singleton_self _

/-- So a pass over the longer queue is the pass over the old queue, continued after the new
job was queued. -/
theorem walk_continued (hard : Shape → Shape → Bool) {s : Sched} {now : Nat} (w : Walking s now)
    (job priority : Nat) (parts : List Nat) (res : Request) (limit : Nat) (oneClient : Bool)
    (throttle : Option (Nat × Nat)) (gres nodeName : String → Option Nat)
    (failed : ∀ id ∈ s.pass.failed, id < s.shapes.length)
    (new : ∀ e ∈ s.queue, e.job ≠ job) (unranked : ∀ x ∈ s.ranks, x.1 ≠ job)
    (quiet : QuietArray s throttle)
    (ahead : ∀ p ∈ parts, ∀ e ∈ s.queue,
      e.rank.le (Rank.new (s.tierOf p) priority job) = true)
    (maxStarts fuel more : Nat) (r : Report) (within : s.pass.next + fuel ≤ s.queue.length) :
    Sched.walk hard now maxStarts (fuel + more)
        (s.enqueue job priority parts res limit oneClient throttle gres nodeName) r
      = Sched.walk hard now maxStarts more
          ((Sched.walk hard now maxStarts fuel s r).1.enqueue job priority parts res limit
            oneClient throttle gres nodeName)
          (Sched.walk hard now maxStarts fuel s r).2 := by
  rw [walk_add, walk_enqueue hard w job priority parts res limit oneClient throttle gres nodeName
    failed new unranked quiet ahead maxStarts fuel r within]

end Purr
