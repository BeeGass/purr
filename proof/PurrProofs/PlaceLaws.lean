import PurrProofs.Place

/-!
# What placement computes

`Valid v sh s P` says that `P` is a way to run a job of shape `sh` from instant `s`:
distinct usable nodes, each taking no more than it has free all through the window,
and tasks and node counts as the shape asks. It mentions none of the rules for
*choosing* nodes, so the pass may use any of them. Under `ViewOk` and `ShapeOk` the
model's choices satisfy

* `place_valid`, `place_complete`: `place` returns a valid assignment for a start at
  `s` exactly when there is one;
* `earliest_valid`, `earliest_first`: `earliest` returns a valid assignment at the
  first instant at which there is one.

These four facts are all the pass uses. Nothing here depends on which node or device
is preferred.
-/

namespace Purr

/-- What the scheduler relies on about the nodes it looks at, at instant `now`. -/
structure ViewOk (v : View) (now : Nat) : Prop where
  early : now < FAR
  node : ∀ n ∈ v, n.node.WF
  sky : ∀ n ∈ v, n.sky.WF
  past : ∀ n ∈ v, n.sky.origin ≤ now
  below : ∀ n ∈ v, n.sky.Below n.node.cap
  /-- With all cores free a node is free altogether. -/
  idle : ∀ n ∈ v, ∀ t, now ≤ t → n.node.Idle (n.sky.value t)
  cores : ∀ n ∈ v, n.usable = true → 0 < amt n.node.cap CORES

/-- What `Scheduler::shape` guarantees, as far as placement needs it. -/
structure ShapeOk (v : View) (sh : Shape) : Prop where
  clean : ∀ n ∈ v, n.node.Clean sh
  limit_pos : 0 < sh.limit
  candidates : sh.candidates.Nodup
  required : sh.required.Nodup
  required_sub : ∀ i ∈ sh.required, i ∈ sh.candidates
  min_pos : 0 < sh.minNodes
  min_le : sh.minNodes ≤ sh.tasks
  required_le : sh.required.length ≤ sh.minNodes
  tasks_le : sh.tasks ≤ U32

/-- One node of an assignment: usable, with room all through the window. -/
def Fits1 (v : View) (sh : Shape) (s i : Nat) (d : Demand) : Prop :=
  ∃ n, v[i]? = some n ∧ n.usable = true ∧ n.node.fits sh d.tasks d.amount = true ∧
    VLe d.amount (n.sky.windowMin s (plus s sh.limit)) ∧ 0 < amt d.amount CORES

/-- `P` runs a job of shape `sh` from `s` on. -/
structure Valid (v : View) (sh : Shape) (s : Nat) (P : Places) : Prop where
  distinct : (P.map Prod.fst).Nodup
  each : ∀ p ∈ P, Fits1 v sh s p.1 p.2
  single : sh.isSingle = true → ∃ i d, P = [(i, d)] ∧ i ∈ sh.singleCandidates ∧ d.tasks = sh.tasks
  multi : sh.isSingle = false →
    (∀ p ∈ P, p.1 ∈ sh.candidates ∧ 0 < p.2.tasks ∧ p.2.tasks ≤ min sh.nodeTasks sh.tasks) ∧
    (∀ i ∈ sh.required, i ∈ P.map Prod.fst) ∧ sh.minNodes ≤ P.length ∧ P.length ≤ sh.maxNodes ∧
    (P.map fun p => p.2.tasks).sum = sh.tasks

theorem mem_of_get {v : View} {i : Nat} {n : Seen} (h : v[i]? = some n) : n ∈ v :=
  List.mem_of_getElem? h

theorem ViewOk.window_le_cap {v : View} {now : Nat} (ok : ViewOk v now) {n : Seen} (hn : n ∈ v)
    {s len : Nat} (hs : s < FAR) (hl : 0 < len) : VLe (n.sky.windowMin s (plus s len)) n.node.cap :=
  (Sky.windowMin_le (ok.sky n hn) (Nat.le_refl s) (Or.inl (lt_plus hs hl))).trans (ok.below n hn s)

/-- A window in which all cores stay free has everything free. -/
theorem ViewOk.window_idle {v : View} {now : Nat} (ok : ViewOk v now) {n : Seen} (hn : n ∈ v)
    {s len : Nat} (hs : now ≤ s) (hs' : s < FAR) (hl : 0 < len) :
    n.node.Idle (n.sky.windowMin s (plus s len)) := by
  intro cores
  refine Sky.le_windowMin (ok.sky n hn) (lt_plus hs' hl) fun u a b => ?_
  -- Cores are free at every instant of the window, hence so is everything.
  have le : VLe (n.sky.windowMin s (plus s len)) (n.sky.value u) :=
    Sky.windowMin_le (ok.sky n hn) a (Or.inl b)
  exact ok.idle n hn u (by omega) (Nat.le_trans cores (le CORES))

/-- The demand computed from a window in which the tasks fit is a valid entry. -/
theorem fits1_demand {v : View} {now : Nat} (ok : ViewOk v now) {sh : Shape} (shok : ShapeOk v sh)
    {i : Nat} {n : Seen} (hn : v[i]? = some n) (us : n.usable = true) {s k : Nat} (hs : now ≤ s)
    (hs' : s < FAR) (h : n.node.fits sh k (n.sky.windowMin s (plus s sh.limit)) = true) :
    Fits1 v sh s i (n.node.demand sh k (n.sky.windowMin s (plus s sh.limit))) := by
  have mem := mem_of_get hn
  have w := ok.node n mem
  have cap := ok.window_le_cap mem hs' shok.limit_pos
  refine ⟨n, hn, us, Node.fits_demand w (shok.clean n mem) cap h,
    Node.demand_le w (fun _ => ok.window_idle mem hs hs' shok.limit_pos) h, ?_⟩
  rw [Node.demand_cores w]
  exact Node.coresFor_pos sh k (ok.cores n mem us)

/-- A valid entry means the tasks fit into the window. -/
theorem fits_of_fits1 {v : View} {now : Nat} (ok : ViewOk v now) {sh : Shape} (hl : 0 < sh.limit)
    {s i : Nat} (hs' : s < FAR) {d : Demand} (h : Fits1 v sh s i d) :
    ∃ n, v[i]? = some n ∧ n.usable = true ∧
      n.node.fits sh d.tasks (n.sky.windowMin s (plus s sh.limit)) = true := by
  obtain ⟨n, hn, us, f, le, _⟩ := h
  have mem := mem_of_get hn
  exact ⟨n, hn, us, Node.fits_mono (ok.node n mem) le (ok.window_le_cap mem hs' hl) f⟩

/-! ## One node -/

/-- Node `i` is usable and takes the whole job during `[a, b)`. -/
def Good (v : View) (sh : Shape) (a b i : Nat) : Prop :=
  ∃ n, v[i]? = some n ∧ n.usable = true ∧ n.node.fits sh sh.tasks (n.sky.windowMin a b) = true

theorem bestNodeStep_spec (v : View) (sh : Shape) (a b : Nat)
    (best : Option ((Nat × Nat) × Nat)) (i : Nat) :
    (∀ x, bestNodeStep v sh a b best i = some x → best = some x ∨ x.2 = i ∧ Good v sh a b i) ∧
      (best.isSome ∨ Good v sh a b i → (bestNodeStep v sh a b best i).isSome) := by
  unfold bestNodeStep Good
  cases hn : v[i]? with
  | none => simp
  | some n =>
    simp only [Option.some.injEq, exists_eq_left']
    cases us : n.usable
    · simp
    simp only [Bool.not_true, Bool.false_eq_true, ite_false, true_and]
    cases f : n.node.fits sh sh.tasks (n.sky.windowMin a b)
    · simp
    simp only [ite_true]
    cases best with
    | none => simp +contextual [eq_comm]
    | some s =>
      simp only
      split
      · exact ⟨fun x h => Or.inr (by cases h; simp), fun _ => rfl⟩
      · exact ⟨fun x h => Or.inl h, fun _ => rfl⟩

theorem bestNode_fold (v : View) (sh : Shape) (a b : Nat) (l : List Nat)
    (init : Option ((Nat × Nat) × Nat)) :
    (∀ x, l.foldl (bestNodeStep v sh a b) init = some x →
        init = some x ∨ x.2 ∈ l ∧ Good v sh a b x.2) ∧
      (init.isSome ∨ (∃ i ∈ l, Good v sh a b i) → (l.foldl (bestNodeStep v sh a b) init).isSome) := by
  induction l generalizing init with
  | nil => exact ⟨fun x h => Or.inl h, fun h => h.resolve_right (by simp)⟩
  | cons i l ih =>
    simp only [List.foldl_cons]
    obtain ⟨i1, i2⟩ := ih (bestNodeStep v sh a b init i)
    obtain ⟨s1, s2⟩ := bestNodeStep_spec v sh a b init i
    refine ⟨fun x h => ?_, fun h => i2 ?_⟩
    · rcases i1 x h with h | ⟨m, g⟩
      · rcases s1 x h with h | ⟨e, g⟩
        · exact Or.inl h
        · subst e; exact Or.inr ⟨by simp, g⟩
      · exact Or.inr ⟨List.mem_cons_of_mem _ m, g⟩
    · rcases h with h | ⟨j, hj, g⟩
      · exact Or.inl (s2 (Or.inl h))
      rcases List.mem_cons.mp hj with rfl | hj
      · exact Or.inl (s2 (Or.inr g))
      · exact Or.inr ⟨j, hj, g⟩

theorem bestNode_some {v : View} {sh : Shape} {a b : Nat} {p : Nat × Demand}
    (h : bestNode v sh a b = some p) :
    p.1 ∈ sh.singleCandidates ∧ ∃ n, v[p.1]? = some n ∧ n.usable = true ∧
      n.node.fits sh sh.tasks (n.sky.windowMin a b) = true ∧
      p.2 = n.node.demand sh sh.tasks (n.sky.windowMin a b) := by
  unfold bestNode at h
  split at h
  · cases h
  · rename_i x i e
    rcases (bestNode_fold v sh a b _ none).1 _ e with c | ⟨mem, n, hn, us, f⟩
    · cases c
    simp only at mem hn
    rw [hn] at h
    simp only [Option.map_some, Option.some.injEq] at h
    subst h
    exact ⟨mem, n, hn, us, f, rfl⟩

theorem bestNode_isSome {v : View} {sh : Shape} {a b i : Nat} (mem : i ∈ sh.singleCandidates)
    (g : Good v sh a b i) : (bestNode v sh a b).isSome := by
  have := (bestNode_fold v sh a b sh.singleCandidates none).2 (Or.inr ⟨i, mem, g⟩)
  unfold bestNode
  split
  · rename_i e; rw [e] at this; cases this
  · rename_i x j e
    rcases (bestNode_fold v sh a b _ none).1 _ e with c | ⟨_, n, hn, _⟩
    · cases c
    simp only at hn
    rw [hn]; rfl

/-! ## Choosing several nodes -/

/-- Sum of the second components. -/
def total (l : List (Nat × Nat)) : Nat := (l.map Prod.snd).sum

@[simp] theorem total_nil : total [] = 0 := rfl
@[simp] theorem total_cons (p : Nat × Nat) (l : List (Nat × Nat)) : total (p :: l) = p.2 + total l := by
  simp [total]
theorem total_append (a b : List (Nat × Nat)) : total (a ++ b) = total a + total b := by
  simp [total, List.sum_append]
theorem total_perm {a b : List (Nat × Nat)} (h : a.Perm b) : total a = total b :=
  (h.map _).sum_nat

theorem takeEnough_some {minN maxN need : Nat} {l : List (Nat × Nat)} {taken sum r : Nat}
    (h : takeEnough minN maxN need l taken sum = some r) (m : taken ≤ maxN) :
    ∃ j, r = taken + j ∧ j ≤ l.length ∧ minN ≤ r ∧ need ≤ sum + total (l.take j) ∧ r ≤ maxN ∧
      ∀ j' < j, ¬ (minN ≤ taken + j' ∧ need ≤ sum + total (l.take j')) := by
  induction l generalizing taken sum with
  | nil =>
    simp only [takeEnough] at h
    split at h
    · rename_i c
      cases h
      exact ⟨0, rfl, Nat.le_refl _, c.1, by simpa using c.2, m, fun j' h => absurd h (Nat.not_lt_zero _)⟩
    · cases h
  | cons p l ih =>
    simp only [takeEnough] at h
    split at h
    · rename_i c
      cases h
      exact ⟨0, rfl, Nat.zero_le _, c.1, by simpa using c.2, m, fun j' h => absurd h (Nat.not_lt_zero _)⟩
    · rename_i c
      split at h
      · cases h
      · rename_i ne
        obtain ⟨j, e, len, mn, nd, mx, least⟩ := ih h (by omega)
        refine ⟨j + 1, by omega, by simpa using len, mn, ?_, mx, fun j' hj => ?_⟩
        · simp only [List.take_succ_cons, total_cons]; omega
        · cases j' with
          | zero => simpa using c
          | succ j' =>
            have := least j' (by omega)
            simp only [List.take_succ_cons, total_cons]
            omega

theorem takeEnough_complete {minN maxN need : Nat} {l : List (Nat × Nat)} {taken sum k : Nat}
    (len : k ≤ l.length) (mn : minN ≤ taken + k) (nd : need ≤ sum + total (l.take k))
    (mx : taken + k ≤ maxN) : (takeEnough minN maxN need l taken sum).isSome := by
  induction l generalizing taken sum k with
  | nil =>
    have : k = 0 := by simpa using len
    subst this
    simp only [takeEnough]
    rw [ite_eq_left ⟨by omega, by simpa using nd⟩]; rfl
  | cons p l ih =>
    simp only [takeEnough]
    split
    · rfl
    rename_i c
    cases k with
    | zero => exact absurd ⟨by omega, by simpa using nd⟩ c
    | succ k =>
      rw [ite_eq_right (by omega)]
      refine ih (k := k) (by simpa using len) (by omega) ?_ (by omega)
      simp only [List.take_succ_cons, total_cons] at nd
      omega

/-- Among all sublists of a list sorted by decreasing room, the front has the most. -/
theorem total_take_le_cons {x : Nat × Nat} {l : List (Nat × Nat)} (h : ∀ y ∈ l, y.2 ≤ x.2) (m : Nat) :
    total (l.take m) ≤ total ((x :: l).take m) := by
  induction l generalizing m x with
  | nil => cases m <;> simp
  | cons y l ih =>
    cases m with
    | zero => simp
    | succ m =>
      simp only [List.take_succ_cons, total_cons]
      have a := h y (by simp)
      cases m with
      | zero => simpa using a
      | succ m =>
        have b := ih (x := x) (fun z hz => h z (List.mem_cons_of_mem _ hz)) (m + 1)
        simp only [List.take_succ_cons, total_cons] at b ⊢
        omega

theorem total_le_take_of_sublist {s l : List (Nat × Nat)} (h : s.Sublist l)
    (sorted : l.Pairwise fun a b => b.2 ≤ a.2) : total s ≤ total (l.take s.length) := by
  induction h with
  | slnil => simp
  | cons x _ ih =>
    rw [List.pairwise_cons] at sorted
    exact Nat.le_trans (ih sorted.2) (total_take_le_cons sorted.1 _)
  | cons_cons x _ ih =>
    rw [List.pairwise_cons] at sorted
    simp only [List.length_cons, List.take_succ_cons, total_cons]
    exact Nat.add_le_add_left (ih sorted.2) _

/-- Entries of `a` on distinct nodes, each no larger than one of `b` on the same node. -/
theorem total_le_of_matched {a b : List (Nat × Nat)} (nd : (a.map Prod.fst).Nodup)
    (h : ∀ x ∈ a, ∃ y ∈ b, y.1 = x.1 ∧ x.2 ≤ y.2) : total a ≤ total b := by
  induction a generalizing b with
  | nil => simp
  | cons x a ih =>
    rw [List.map_cons, List.nodup_cons] at nd
    obtain ⟨y, hy, e, le⟩ := h x (by simp)
    obtain ⟨pre, post, rfl⟩ := List.append_of_mem hy
    have := ih (b := pre ++ post) nd.2 fun z hz => by
      obtain ⟨w, hw, ew, lw⟩ := h z (List.mem_cons_of_mem _ hz)
      refine ⟨w, ?_, ew, lw⟩
      rcases List.mem_append.mp hw with hw | hw
      · exact List.mem_append_left _ hw
      rcases List.mem_cons.mp hw with rfl | hw
      · exact absurd (List.mem_map.mpr ⟨z, hz, by rw [← ew, e]⟩) nd.1
      · exact List.mem_append_right _ hw
    simp only [total_cons, total_append] at this ⊢
    omega

theorem filter_split_of_sorted {α : Type} {R : α → α → Prop} {p : α → Bool} {l : List α}
    (sorted : l.Pairwise R) (ordered : ∀ a b, R a b → p b = true → p a = true) :
    l = l.filter p ++ l.filter fun x => !p x := by
  induction l with
  | nil => rfl
  | cons x l ih =>
    rw [List.pairwise_cons] at sorted
    cases c : p x
    · have none : l.filter p = [] := by
        refine List.filter_eq_nil_iff.mpr fun y hy g => ?_
        rw [ordered x y (sorted.1 y hy) g] at c
        cases c
      have all : l.filter (fun x => !p x) = l := by
        refine List.filter_eq_self.mpr fun y hy => ?_
        cases g : p y
        · rfl
        · rw [ordered x y (sorted.1 y hy) g] at c
          cases c
      simp [c, none, all]
    · simp only [List.filter_cons, c, ite_true, Bool.not_true, Bool.false_eq_true, ite_false,
        List.cons_append]
      exact congrArg _ (ih sorted.2)

theorem keyLe_trans (a b c : Nat × Nat × Nat × Nat) (h : keyLe a b = true) (g : keyLe b c = true) :
    keyLe a c = true := by
  simp only [keyLe, Bool.or_eq_true, Bool.and_eq_true, decide_eq_true_eq, beq_iff_eq] at h g ⊢
  omega

theorem keyLe_total (a b : Nat × Nat × Nat × Nat) : (keyLe a b || keyLe b a) = true := by
  simp only [keyLe, Bool.or_eq_true, Bool.and_eq_true, decide_eq_true_eq, beq_iff_eq]
  omega

/-- The order in which `pick` looks at the nodes. -/
def ordered (v : View) (sh : Shape) (byRoom : Bool) (room : List (Nat × Nat)) : List (Nat × Nat) :=
  room.mergeSort fun x y => keyLe (chooseKey v sh byRoom x) (chooseKey v sh byRoom y)

theorem pick_eq (v : View) (sh : Shape) (byRoom : Bool) (room : List (Nat × Nat)) :
    pick v sh byRoom room = (takeEnough sh.minNodes sh.maxNodes sh.tasks (ordered v sh byRoom room) 0 0).map
      (ordered v sh byRoom room).take := rfl

theorem ordered_perm (v : View) (sh : Shape) (byRoom : Bool) (room : List (Nat × Nat)) :
    (ordered v sh byRoom room).Perm room := List.mergeSort_perm _ _

theorem ordered_sorted (v : View) (sh : Shape) (byRoom : Bool) (room : List (Nat × Nat)) :
    (ordered v sh byRoom room).Pairwise fun x y =>
      keyLe (chooseKey v sh byRoom x) (chooseKey v sh byRoom y) = true :=
  List.pairwise_mergeSort (le := fun x y => keyLe (chooseKey v sh byRoom x) (chooseKey v sh byRoom y))
    (fun _ _ _ => keyLe_trans _ _ _) (fun _ _ => keyLe_total _ _) room

/-- Required nodes come first. -/
theorem ordered_split (v : View) (sh : Shape) (byRoom : Bool) (room : List (Nat × Nat)) :
    ordered v sh byRoom room
      = (ordered v sh byRoom room).filter (fun p => sh.required.contains p.1)
        ++ (ordered v sh byRoom room).filter fun p => !sh.required.contains p.1 := by
  refine filter_split_of_sorted (ordered_sorted v sh byRoom room) fun a b h g => ?_
  simp only [keyLe, chooseKey, g, Bool.or_eq_true, Bool.and_eq_true, decide_eq_true_eq,
    beq_iff_eq] at h
  cases c : sh.required.contains a.1
  · rw [c] at h; simp at h
  · rfl

theorem nodup_of_perm_map {l l' : List (Nat × Nat)} (h : l.Perm l') (nd : (l'.map Prod.fst).Nodup) :
    (l.map Prod.fst).Nodup := (h.map _).nodup_iff.mpr nd

theorem required_in_order {v : View} {sh : Shape} {byRoom : Bool} {room : List (Nat × Nat)}
    (nd : (room.map Prod.fst).Nodup) (req : sh.required.Nodup)
    (all : sh.required.length ≤ (room.filter fun p => sh.required.contains p.1).length) :
    ((ordered v sh byRoom room).filter fun p => sh.required.contains p.1).length = sh.required.length ∧
      ∀ i ∈ sh.required,
        i ∈ ((ordered v sh byRoom room).filter fun p => sh.required.contains p.1).map Prod.fst := by
  have perm := (ordered_perm v sh byRoom room).filter fun p => sh.required.contains p.1
  have sub : ((room.filter fun p => sh.required.contains p.1).map Prod.fst) ⊆ sh.required := by
    intro i hi
    obtain ⟨p, hp, rfl⟩ := List.mem_map.mp hi
    simpa using (List.mem_filter.mp hp).2
  have nd' : ((room.filter fun p => sh.required.contains p.1).map Prod.fst).Nodup :=
    nd.sublist (List.filter_sublist.map _)
  have le := nd'.length_le_of_subset sub
  rw [List.length_map] at le
  refine ⟨by rw [perm.length_eq]; omega, fun i hi => ?_⟩
  refine (perm.map _).mem_iff.mpr ?_
  refine Classical.byContradiction fun c => ?_
  have sub' : ((room.filter fun p => sh.required.contains p.1).map Prod.fst) ⊆ sh.required.erase i := by
    intro j hj
    refine (req.mem_erase_iff).mpr ⟨fun e => c (e ▸ hj), sub hj⟩
  have := nd'.length_le_of_subset sub'
  rw [List.length_map, List.length_erase_of_mem hi] at this
  have : 0 < sh.required.length := List.length_pos_of_mem hi
  omega

/-- One round of dealing: each entry grows by at most one and never past its room. -/
inductive Within : List (Nat × Nat) → List Nat → List Nat → Prop where
  | nil : Within [] [] []
  | cons {r g g' rs gs gs'} : g ≤ g' → (g' ≤ r.2 ∨ g' = g) → Within rs gs gs' →
      Within (r :: rs) (g :: gs) (g' :: gs')

theorem Within.refl : ∀ (rs : List (Nat × Nat)) (gs : List Nat), rs.length = gs.length →
    Within rs gs gs
  | [], [], _ => .nil
  | _ :: rs, _ :: gs, h => .cons (Nat.le_refl _) (Or.inr rfl) (Within.refl rs gs (by simpa using h))
  | [], _ :: _, h => by simp at h
  | _ :: _, [], h => by simp at h

theorem Within.trans {rs : List (Nat × Nat)} {a b c : List Nat} (h : Within rs a b)
    (g : Within rs b c) : Within rs a c := by
  induction h generalizing c with
  | nil => exact g
  | cons le bound _ ih =>
    cases g with
    | cons le' bound' g => exact .cons (by omega) (by omega) (ih g)

theorem Within.length {rs : List (Nat × Nat)} {a b : List Nat} (h : Within rs a b) :
    a.length = rs.length ∧ b.length = rs.length := by
  induction h with
  | nil => simp
  | cons _ _ _ ih => simp [ih.1, ih.2]

/-- Room not yet used. -/
def spare : List (Nat × Nat) → List Nat → Nat
  | (_, room) :: rs, g :: gs => (room - g) + spare rs gs
  | _, _ => 0

theorem dealRound_spec (rs : List (Nat × Nat)) (gs : List Nat) (left : Nat)
    (len : rs.length = gs.length) :
    let p := dealRound rs gs left
    Within rs gs p.1 ∧ p.2 ≤ left ∧ p.1.sum + p.2 = gs.sum + left ∧ spare rs p.1 + left = spare rs gs + p.2 ∧
      (0 < left → 0 < spare rs gs → p.2 < left) ∧
      (rs.length ≤ left → (∀ q ∈ rs.zip gs, q.2 < q.1.2) → p.1 = gs.map (· + 1)) := by
  induction rs generalizing gs left with
  | nil =>
    cases gs with
    | nil => simp [dealRound, Within.nil, spare]
    | cons g gs => simp at len
  | cons r rs ih =>
    cases gs with
    | nil => simp at len
    | cons g gs =>
      have len' : rs.length = gs.length := by simpa using len
      simp only [dealRound]
      split
      · rename_i c
        obtain ⟨w, le, s, sp, dec, all⟩ := ih gs (left - 1) len'
        refine ⟨.cons (by omega) (Or.inl (by omega)) w, by omega, by simp only [List.sum_cons]; omega,
          by simp only [spare]; omega, fun _ _ => by omega, fun l h => ?_⟩
        rw [all (by simp at l; omega) fun q hq => h q (by simp [hq])]
        rfl
      · rename_i c
        obtain ⟨w, le, s, sp, dec, all⟩ := ih gs left len'
        refine ⟨.cons (Nat.le_refl _) (Or.inr rfl) w, le, by simp only [List.sum_cons]; omega,
          by simp only [spare]; omega, fun l h => ?_, fun l h => ?_⟩
        · simp only [spare] at h
          exact dec l (by omega)
        · have := h (r, g) (by simp)
          simp at l this
          omega

theorem deal_spec (rs : List (Nat × Nat)) (fuel : Nat) (given out : List Nat) (left : Nat)
    (len : rs.length = given.length) (h : deal rs fuel given left = some out) :
    Within rs given out ∧ out.sum = given.sum + left := by
  induction fuel generalizing given left with
  | zero =>
    simp only [deal] at h
    split at h
    · rename_i z
      cases h
      exact ⟨Within.refl _ _ len, by omega⟩
    · cases h
  | succ fuel ih =>
    simp only [deal] at h
    split at h
    · rename_i z
      cases h
      exact ⟨Within.refl _ _ len, by omega⟩
    · split at h
      · cases h
      · obtain ⟨w, _, s, _, _, _⟩ := dealRound_spec rs given left len
        obtain ⟨w', s'⟩ := ih (dealRound rs given left).1 (dealRound rs given left).2 w.length.2.symm h
        exact ⟨w.trans w', by omega⟩

theorem deal_isSome (rs : List (Nat × Nat)) (fuel : Nat) (given : List Nat) (left : Nat)
    (len : rs.length = given.length) (room : left ≤ spare rs given) (f : left ≤ fuel) :
    (deal rs fuel given left).isSome := by
  induction fuel generalizing given left with
  | zero =>
    have : left = 0 := by omega
    simp [deal, this]
  | succ fuel ih =>
    simp only [deal]
    split
    · rfl
    · obtain ⟨w, _, _, sp, dec, _⟩ := dealRound_spec rs given left len
      have less := dec (by omega) (by omega)
      rw [ite_eq_right (by omega)]
      exact ih _ _ w.length.2.symm (by omega) (by omega)

theorem spare_zeros (rs : List (Nat × Nat)) : spare rs (List.replicate rs.length 0) = total rs := by
  induction rs with
  | nil => rfl
  | cons r rs ih => simp [spare, List.replicate_succ, ih]

/-- Once every node has a task, later rounds keep it. -/
theorem Within.pos {rs : List (Nat × Nat)} {a b : List Nat} (h : Within rs a b)
    (p : ∀ x ∈ a, 0 < x) : ∀ x ∈ b, 0 < x := by
  induction h with
  | nil => simp
  | cons le _ _ ih =>
    intro x hx
    rcases List.mem_cons.mp hx with rfl | hx
    · exact Nat.lt_of_lt_of_le (p _ (by simp)) le
    · exact ih (fun y hy => p y (List.mem_cons_of_mem _ hy)) x hx

theorem total_pos_entries {l : List (Nat × Nat)} (h : ∀ p ∈ l, 0 < p.2) : l.length ≤ total l := by
  induction l with
  | nil => simp
  | cons p l ih =>
    have := h p (by simp)
    have := ih fun q hq => h q (List.mem_cons_of_mem _ hq)
    simp only [List.length_cons, total_cons]
    omega

/-- What `choose` returns. -/
theorem choose_spec {v : View} {sh : Shape} {room out : List (Nat × Nat)}
    (nd : (room.map Prod.fst).Nodup) (req : sh.required.Nodup) (pos : ∀ p ∈ room, 0 < p.2)
    (mt : sh.minNodes ≤ sh.tasks) (rm : sh.required.length ≤ sh.minNodes)
    (h : choose v sh room = some out) :
    (out.map Prod.fst).Nodup ∧ (∀ p ∈ out, ∃ t, (p.1, t) ∈ room ∧ 0 < p.2 ∧ p.2 ≤ t) ∧
      (∀ i ∈ sh.required, i ∈ out.map Prod.fst) ∧ sh.minNodes ≤ out.length ∧
      out.length ≤ sh.maxNodes ∧ (out.map Prod.snd).sum = sh.tasks := by
  unfold choose at h
  split at h
  · cases h
  rename_i check
  split at h
  · cases h
  rename_i chosen picked
  -- Either order gave the choice.
  have from_order : ∃ byRoom, pick v sh byRoom room = some chosen := by
    cases e : pick v sh false room with
    | some c => rw [e] at picked; exact ⟨false, e.trans (by simpa using picked)⟩
    | none => rw [e] at picked; exact ⟨true, by simpa using picked⟩
  obtain ⟨byRoom, e⟩ := from_order
  rw [pick_eq] at e
  obtain ⟨r, er, rfl⟩ := Option.map_eq_some_iff.mp e
  obtain ⟨j, ej, jl, mn, nd_tasks, mx, least⟩ := takeEnough_some er (Nat.zero_le _)
  have rj : r = j := by omega
  subst rj
  simp only [Nat.zero_add] at least nd_tasks
  have perm := ordered_perm v sh byRoom room
  have pos' : ∀ p ∈ ordered v sh byRoom room, 0 < p.2 := fun p hp => pos p (perm.mem_iff.mp hp)
  have short : r ≤ sh.tasks := by
    refine Nat.le_of_not_lt fun c => least sh.tasks c ⟨mt, ?_⟩
    have := total_pos_entries (l := (ordered v sh byRoom room).take sh.tasks)
      fun p hp => pos' p (List.mem_of_mem_take hp)
    rw [List.length_take, Nat.min_eq_left (by omega)] at this
    exact this
  simp only at h
  split at h
  · cases h
  rename_i given dealt
  simp only [Option.some.injEq] at h
  subst h
  have sortperm : ((ordered v sh byRoom room).take r).mergeSort (fun a b => decide (a.1 ≤ b.1))
      |>.Perm ((ordered v sh byRoom room).take r) := List.mergeSort_perm _ _
  generalize hc : ((ordered v sh byRoom room).take r).mergeSort (fun a b => decide (a.1 ≤ b.1)) = cs
    at sortperm dealt ⊢
  have clen : cs.length = r := by
    rw [sortperm.length_eq, List.length_take]; omega
  have cmem : ∀ p ∈ cs, p ∈ room := fun p hp =>
    perm.mem_iff.mp (List.mem_of_mem_take (sortperm.mem_iff.mp hp))
  obtain ⟨within, sum⟩ := deal_spec cs sh.tasks _ given sh.tasks (by simp) dealt
  have glen := within.length.2
  have keys : (cs.zip given).map (fun p => p.1.1) = cs.map Prod.fst := by
    have : (cs.zip given).map (fun p => p.1.1) = ((cs.zip given).map Prod.fst).map Prod.fst := by
      rw [List.map_map]; rfl
    rw [this, List.map_fst_zip (by omega)]
  have vals : (cs.zip given).map (fun p => p.2) = given := by
    exact List.map_snd_zip (by omega)
  have allpos : ∀ x ∈ given, 0 < x := by
    cases t : sh.tasks with
    | zero =>
      -- No tasks, no nodes.
      have : cs = [] := List.eq_nil_of_length_eq_zero (by omega)
      intro x hx
      have : given = [] := List.eq_nil_of_length_eq_zero (by rw [glen, this]; rfl)
      rw [this] at hx; cases hx
    | succ n =>
      rw [t] at dealt
      simp only [deal, Nat.add_one_ne_zero, ite_false] at dealt
      split at dealt
      · cases dealt
      have first := (dealRound_spec cs (List.replicate cs.length 0) (n + 1) (by simp)).2.2.2.2.2
        (by omega) fun q hq => by
          have a := (List.of_mem_zip hq).2
          have b := (List.of_mem_zip hq).1
          rw [List.eq_of_mem_replicate a]
          exact pos _ (cmem _ b)
      have w1 := (dealRound_spec cs (List.replicate cs.length 0) (n + 1) (by simp)).1
      have w2 := (deal_spec cs n _ given _ w1.length.2.symm dealt).1
      refine w2.pos fun x hx => ?_
      rw [first] at hx
      obtain ⟨_, _, rfl⟩ := List.mem_map.mp hx
      omega
  refine ⟨?_, ?_, ?_, ?_, ?_, ?_⟩
  · rw [List.map_map]
    show ((cs.zip given).map fun p => p.1.1).Nodup
    rw [keys]
    refine nodup_of_perm_map sortperm ?_
    exact (nodup_of_perm_map perm nd).sublist ((List.take_sublist _ _).map _)
  · intro p hp
    obtain ⟨q, hq, rfl⟩ := List.mem_map.mp hp
    have bounds : ∀ (rs : List (Nat × Nat)) (a b : List Nat), Within rs a b → (∀ x ∈ a, x = 0) →
        ∀ q ∈ rs.zip b, q.2 = 0 ∨ q.2 ≤ q.1.2 := by
      intro rs a b w
      induction w with
      | nil => intro _ q hq; cases hq
      | cons _ bound _ ih =>
        intro zero q hq
        rcases List.mem_cons.mp hq with rfl | hq
        · rcases bound with bound | bound
          · exact Or.inr bound
          · exact Or.inl (by rw [bound]; exact zero _ (by simp))
        · exact ih (fun x hx => zero x (List.mem_cons_of_mem _ hx)) q hq
    have qpos := allpos q.2 (List.of_mem_zip hq).2
    have qle := bounds _ _ _ within (fun x hx => List.eq_of_mem_replicate hx) q hq
    exact ⟨q.1.2, cmem _ (List.of_mem_zip hq).1, qpos, qle.resolve_left (by omega)⟩
  · intro i hi
    rw [List.map_map]
    show i ∈ (cs.zip given).map fun p => p.1.1
    rw [keys]
    refine (sortperm.map _).mem_iff.mpr ?_
    obtain ⟨len, has⟩ := required_in_order (v := v) (byRoom := byRoom) nd req (Nat.le_of_not_lt check)
    have : (ordered v sh byRoom room).filter (fun p => sh.required.contains p.1)
        <+: (ordered v sh byRoom room).take r := by
      refine List.prefix_take_iff.mpr ⟨?_, by omega⟩
      conv => rhs; rw [ordered_split v sh byRoom room]
      exact List.prefix_append _ _
    exact (this.sublist.map _).subset (has i hi)
  · rw [List.length_map, List.length_zip, glen, Nat.min_self, clen]; exact mn
  · rw [List.length_map, List.length_zip, glen, Nat.min_self, clen]; exact mx
  · rw [List.map_map]
    show ((cs.zip given).map fun p => p.2).sum = sh.tasks
    rw [vals, sum]
    simp

/-- `choose` finds a choice whenever there is one. -/
theorem choose_complete {v : View} {sh : Shape} {room : List (Nat × Nat)}
    (nd : (room.map Prod.fst).Nodup) (req : sh.required.Nodup)
    (bound : ∀ p ∈ room, p.2 ≤ U32) (S : List (Nat × Nat)) (snd : (S.map Prod.fst).Nodup)
    (in_room : ∀ p ∈ S, ∃ t, (p.1, t) ∈ room ∧ p.2 ≤ t)
    (required : ∀ i ∈ sh.required, i ∈ S.map Prod.fst)
    (mn : sh.minNodes ≤ S.length) (mx : S.length ≤ sh.maxNodes) (enough : sh.tasks ≤ total S) :
    (choose v sh room).isSome := by
  -- Every required node is among those with room.
  have check : ¬ (room.filter fun p => sh.required.contains p.1).length < sh.required.length := by
    refine Nat.not_lt.mpr ?_
    have sub : sh.required ⊆ (room.filter fun p => sh.required.contains p.1).map Prod.fst := by
      intro i hi
      obtain ⟨p, hp, rfl⟩ := List.mem_map.mp (required i hi)
      obtain ⟨t, ht, _⟩ := in_room p hp
      exact List.mem_map.mpr ⟨(p.1, t), List.mem_filter.mpr ⟨ht, by simpa using hi⟩, rfl⟩
    have := req.length_le_of_subset sub
    simpa using this
  -- Taking as many nodes as `S` has, by room, gives at least as many tasks.
  have greedy : (pick v sh true room).isSome := by
    rw [pick_eq, Option.isSome_map]
    have perm := ordered_perm v sh true room
    have split := ordered_split v sh true room
    obtain ⟨rlen, rhas⟩ := required_in_order (v := v) (byRoom := true) nd req (Nat.le_of_not_lt check)
    have sorted := ordered_sorted v sh true room
    generalize hR : (ordered v sh true room).filter (fun p => sh.required.contains p.1) = R at split rlen rhas
    generalize hO : (ordered v sh true room).filter (fun p => !sh.required.contains p.1) = O at split
    have o_sorted : O.Pairwise fun a b => b.2 ≤ a.2 := by
      rw [← hO]
      refine (sorted.filter _).imp_of_mem fun {a b} ha hb h => ?_
      have na := (List.mem_filter.mp ha).2
      have nb := (List.mem_filter.mp hb).2
      simp only [Bool.not_eq_true'] at na nb
      have ua := bound a (perm.mem_iff.mp (List.mem_filter.mp ha).1)
      have ub := bound b (perm.mem_iff.mp (List.mem_filter.mp hb).1)
      simp only [keyLe, chooseKey, na, nb, ite_true, Bool.or_eq_true, Bool.and_eq_true,
        decide_eq_true_eq, beq_iff_eq, Bool.false_eq_true, ite_false] at h
      omega
    have o_nd : (O.map Prod.fst).Nodup := by
      rw [← hO]
      exact (nodup_of_perm_map perm nd).sublist (List.filter_sublist.map _)
    have r_nd : (R.map Prod.fst).Nodup := by
      rw [← hR]
      exact (nodup_of_perm_map perm nd).sublist (List.filter_sublist.map _)
    -- The two halves of `S`.
    have part : S.Perm ((S.filter fun p => sh.required.contains p.1)
        ++ S.filter fun p => !sh.required.contains p.1) := (List.filter_append_perm _ _).symm
    generalize hSr : S.filter (fun p => sh.required.contains p.1) = Sr at part
    generalize hSo : S.filter (fun p => !sh.required.contains p.1) = So at part
    have sr_nd : (Sr.map Prod.fst).Nodup := by
      rw [← hSr]; exact snd.sublist (List.filter_sublist.map _)
    have so_nd : (So.map Prod.fst).Nodup := by
      rw [← hSo]; exact snd.sublist (List.filter_sublist.map _)
    have sr_len : Sr.length = sh.required.length := by
      have a : sh.required ⊆ Sr.map Prod.fst := by
        intro i hi
        obtain ⟨p, hp, rfl⟩ := List.mem_map.mp (required i hi)
        rw [← hSr]
        exact List.mem_map.mpr ⟨p, List.mem_filter.mpr ⟨hp, by simpa using hi⟩, rfl⟩
      have b : Sr.map Prod.fst ⊆ sh.required := by
        intro i hi
        obtain ⟨p, hp, rfl⟩ := List.mem_map.mp hi
        rw [← hSr] at hp
        simpa using (List.mem_filter.mp hp).2
      have x := req.length_le_of_subset a
      have y := sr_nd.length_le_of_subset b
      rw [List.length_map] at x y
      omega
    have slen : S.length = Sr.length + So.length := by rw [part.length_eq, List.length_append]
    -- The nodes of `So`, as they appear in `O`.
    have matched : ∀ p ∈ So, ∃ q ∈ O.filter (fun q => (So.map Prod.fst).contains q.1),
        q.1 = p.1 ∧ p.2 ≤ q.2 := by
      intro p hp
      have hp' : p ∈ S := by rw [← hSo] at hp; exact (List.mem_filter.mp hp).1
      have np : sh.required.contains p.1 = false := by
        rw [← hSo] at hp
        simpa using (List.mem_filter.mp hp).2
      obtain ⟨t, ht, le⟩ := in_room p hp'
      refine ⟨(p.1, t), List.mem_filter.mpr ⟨?_, ?_⟩, rfl, le⟩
      · rw [← hO]
        exact List.mem_filter.mpr ⟨perm.mem_iff.mpr ht, by simpa using np⟩
      · simp only [List.contains_eq_mem, decide_eq_true_eq]
        exact List.mem_map.mpr ⟨p, hp, rfl⟩
    have t_len : (O.filter fun q => (So.map Prod.fst).contains q.1).length = So.length := by
      have nd_t : ((O.filter fun q => (So.map Prod.fst).contains q.1).map Prod.fst).Nodup :=
        o_nd.sublist (List.filter_sublist.map _)
      have a : ((O.filter fun q => (So.map Prod.fst).contains q.1).map Prod.fst) ⊆ So.map Prod.fst := by
        intro i hi
        obtain ⟨q, hq, rfl⟩ := List.mem_map.mp hi
        simpa using (List.mem_filter.mp hq).2
      have b : So.map Prod.fst ⊆ (O.filter fun q => (So.map Prod.fst).contains q.1).map Prod.fst := by
        intro i hi
        obtain ⟨p, hp, rfl⟩ := List.mem_map.mp hi
        obtain ⟨q, hq, e, _⟩ := matched p hp
        exact List.mem_map.mpr ⟨q, hq, e⟩
      have x := nd_t.length_le_of_subset a
      have y := so_nd.length_le_of_subset b
      simp only [List.length_map] at x y
      omega
    have so_le : total So ≤ total (O.take So.length) := by
      have := total_le_of_matched so_nd matched
      have := total_le_take_of_sublist (List.filter_sublist (p := fun q => (So.map Prod.fst).contains q.1)
        (l := O)) o_sorted
      rw [t_len] at this
      omega
    have sr_le : total Sr ≤ total R := by
      refine total_le_of_matched sr_nd fun p hp => ?_
      rw [← hSr] at hp
      obtain ⟨hp, c⟩ := List.mem_filter.mp hp
      have hi : p.1 ∈ sh.required := by simpa using c
      obtain ⟨q, hq, e⟩ := List.mem_map.mp (rhas p.1 hi)
      obtain ⟨t, ht, le⟩ := in_room p hp
      have : q ∈ room := by
        rw [← hR] at hq; exact perm.mem_iff.mp (List.mem_filter.mp hq).1
      -- A node appears once in `room`.
      have : q.2 = t := by
        have same : ∀ (l : List (Nat × Nat)), (l.map Prod.fst).Nodup → ∀ a ∈ l, ∀ b ∈ l, a.1 = b.1 → a = b := by
          intro l
          induction l with
          | nil => intro _ a ha; cases ha
          | cons x l ih =>
            intro nd a ha b hb e
            rw [List.map_cons, List.nodup_cons] at nd
            have notin : ∀ c ∈ l, c.1 ≠ x.1 := fun c hc ec => nd.1 (List.mem_map.mpr ⟨c, hc, ec⟩)
            rcases List.mem_cons.mp ha with ha1 | ha1 <;> rcases List.mem_cons.mp hb with hb1 | hb1
            · rw [ha1, hb1]
            · exact absurd (by rw [← e, ha1]) (notin b hb1)
            · exact absurd (by rw [e, hb1]) (notin a ha1)
            · exact ih nd.2 a ha1 b hb1 e
        have := same room nd q this (p.1, t) ht e
        rw [this]
      exact ⟨q, hq, e, by omega⟩
    have len : S.length ≤ (ordered v sh true room).length := by
      have : S.map Prod.fst ⊆ (ordered v sh true room).map Prod.fst := by
        intro i hi
        obtain ⟨p, hp, rfl⟩ := List.mem_map.mp hi
        obtain ⟨t, ht, _⟩ := in_room p hp
        exact List.mem_map.mpr ⟨(p.1, t), perm.mem_iff.mpr ht, rfl⟩
      simpa using snd.length_le_of_subset this
    have front : total ((ordered v sh true room).take S.length) = total R + total (O.take So.length) := by
      rw [split, List.take_append, total_append]
      have a : R.take S.length = R := List.take_of_length_le (by omega)
      have b : S.length - R.length = So.length := by omega
      rw [a, b]
    refine takeEnough_complete (k := S.length) len (by omega) ?_ (by omega)
    have := total_perm part
    rw [total_append] at this
    omega
  unfold choose
  rw [ite_eq_right check]
  have some_pick : ((pick v sh false room).or (pick v sh true room)).isSome := by
    rw [Option.isSome_or, greedy, Bool.or_true]
  split
  · rename_i e
    rw [e] at some_pick; cases some_pick
  rename_i chosen e
  -- Whatever was picked has room for every task.
  have from_order : ∃ byRoom, pick v sh byRoom room = some chosen := by
    cases e' : pick v sh false room with
    | some c => rw [e'] at e; exact ⟨false, e'.trans (by simpa using e)⟩
    | none => rw [e'] at e; exact ⟨true, by simpa using e⟩
  obtain ⟨byRoom, e'⟩ := from_order
  rw [pick_eq] at e'
  obtain ⟨r, er, rfl⟩ := Option.map_eq_some_iff.mp e'
  obtain ⟨j, ej, _, _, nd_tasks, _, _⟩ := takeEnough_some er (Nat.zero_le _)
  have rj : r = j := by omega
  subst rj
  simp only [Nat.zero_add] at nd_tasks
  have sortperm : (((ordered v sh byRoom room).take r).mergeSort fun a b => decide (a.1 ≤ b.1)).Perm
      ((ordered v sh byRoom room).take r) := List.mergeSort_perm _ _
  simp only
  generalize (((ordered v sh byRoom room).take r).mergeSort fun a b => decide (a.1 ≤ b.1)) = cs at sortperm ⊢
  have fits : sh.tasks ≤ spare cs (List.replicate cs.length 0) := by
    rw [spare_zeros, total_perm sortperm]; exact nd_tasks
  obtain ⟨given, g⟩ := Option.isSome_iff_exists.mp
    (deal_isSome cs sh.tasks _ sh.tasks (by simp) fits (Nat.le_refl _))
  rw [g]; rfl

/-! ## Several nodes -/

theorem sum_le_length_mul {l : List Nat} {k : Nat} (most : ∀ y ∈ l, y ≤ k) :
    l.sum ≤ l.length * k := by
  induction l with
  | nil => simp
  | cons y l ih =>
    have a := most y (by simp)
    have b := ih fun z hz => most z (List.mem_cons_of_mem _ hz)
    rw [List.sum_cons, List.length_cons, Nat.succ_mul]
    omega

/-- What the others leave for one. -/
theorem sum_le_of_mem {l : List Nat} {x k : Nat} (h : x ∈ l) (most : ∀ y ∈ l, y ≤ k) :
    l.sum ≤ x + (l.length - 1) * k := by
  induction l with
  | nil => cases h
  | cons y l ih =>
    have rest : ∀ z ∈ l, z ≤ k := fun z hz => most z (List.mem_cons_of_mem _ hz)
    rw [List.sum_cons, List.length_cons, Nat.add_sub_cancel]
    rcases List.mem_cons.mp h with rfl | h
    · have := sum_le_length_mul rest
      omega
    · have a := most y (by simp)
      have b := ih h rest
      have c : l.length = l.length - 1 + 1 := by
        have := List.length_pos_of_mem h
        omega
      rw [c, Nat.succ_mul]
      omega

/-- **No node of an assignment takes less than `floor` says.** So those that have room for less
can be left out. -/
theorem Valid.floor_le {v : View} {sh : Shape} {s : Nat} {P : Places} (valid : Valid v sh s P)
    (shok : ShapeOk v sh) {p : Nat × Demand} (hp : p ∈ P) : sh.floor ≤ p.2.tasks := by
  unfold Shape.floor
  cases single : sh.isSingle with
  | true =>
    obtain ⟨i, d, rfl, _, tasks⟩ := valid.single single
    rw [List.mem_singleton] at hp
    subst hp
    have a := shok.min_pos
    have b := shok.min_le
    simp only
    omega
  | false =>
    obtain ⟨each, _, _, most, sum⟩ := valid.multi single
    have a := (each p hp).2.1
    have b := sum_le_of_mem (l := P.map fun p => p.2.tasks) (k := sh.nodeTasks)
      (List.mem_map_of_mem hp) (fun y hy => by
        obtain ⟨q, hq, rfl⟩ := List.mem_map.mp hy
        exact Nat.le_trans (each q hq).2.2 (Nat.min_le_left _ _))
    rw [sum, List.length_map] at b
    have c := Nat.mul_le_mul_right sh.nodeTasks (Nat.sub_le_sub_right most 1)
    have d := shok.tasks_le
    unfold satMul
    omega

theorem mem_rooms {v : View} {sh : Shape} {a b : Nat} {p : Nat × Nat} :
    p ∈ rooms v sh a b ↔ p.1 ∈ sh.candidates ∧ ∃ n, v[p.1]? = some n ∧ n.usable = true ∧
      p.2 = n.node.maxTasks sh (min sh.nodeTasks sh.tasks) (n.sky.windowMin a b) ∧
      sh.floor ≤ p.2 := by
  simp only [rooms, List.mem_filterMap, Option.bind_eq_some_iff]
  constructor
  · rintro ⟨i, hi, n, hn, h⟩
    split at h
    · rename_i us
      split at h
      · rename_i t
        cases h
        exact ⟨hi, n, hn, us, rfl, t⟩
      · cases h
    · cases h
  · rintro ⟨hi, n, hn, us, e, t⟩
    refine ⟨p.1, hi, n, hn, ?_⟩
    rw [ite_eq_left us, ite_eq_left (e ▸ t), ← e]

theorem rooms_nodup {v : View} {sh : Shape} (a b : Nat) (nd : sh.candidates.Nodup) :
    ((rooms v sh a b).map Prod.fst).Nodup := by
  refine nd.sublist ?_
  unfold rooms
  induction sh.candidates with
  | nil => exact List.Sublist.slnil
  | cons i l ih =>
    simp only [List.filterMap_cons]
    split
    · exact ih.cons _
    · rename_i p e
      obtain ⟨n, hn, h⟩ := Option.bind_eq_some_iff.mp e
      split at h
      · split at h
        · cases h
          exact ih.cons_cons _
        · cases h
      · cases h

theorem bestSet_valid {v : View} {now : Nat} (ok : ViewOk v now) {sh : Shape} (shok : ShapeOk v sh)
    (multi : sh.isSingle = false) {s : Nat} (hs : now ≤ s) (hs' : s < FAR) {P : Places}
    (h : bestSet v sh s (plus s sh.limit) = some P) : Valid v sh s P := by
  unfold bestSet at h
  obtain ⟨chosen, c, rfl⟩ := Option.map_eq_some_iff.mp h
  have pos : ∀ p ∈ rooms v sh s (plus s sh.limit), 0 < p.2 := fun p hp => by
    obtain ⟨_, _, _, _, _, t⟩ := mem_rooms.mp hp
    exact Nat.lt_of_lt_of_le sh.floor_pos t
  obtain ⟨nd, each, required, mn, mx, sum⟩ := choose_spec (rooms_nodup _ _ shok.candidates)
    shok.required pos shok.min_le shok.required_le c
  -- Every chosen node exists, so nothing is dropped.
  have node : ∀ p ∈ chosen, ∃ n, v[p.1]? = some n ∧ n.usable = true ∧ p.1 ∈ sh.candidates ∧
      n.node.fits sh p.2 (n.sky.windowMin s (plus s sh.limit)) = true ∧
      0 < p.2 ∧ p.2 ≤ min sh.nodeTasks sh.tasks := by
    intro p hp
    obtain ⟨t, ht, p0, pt⟩ := each p hp
    obtain ⟨cand, n, hn, us, et, t0⟩ := mem_rooms.mp ht
    have := sh.floor_pos
    simp only at cand hn et
    have spec := n.node.maxTasks_spec sh (min sh.nodeTasks sh.tasks) (n.sky.windowMin s (plus s sh.limit))
    refine ⟨n, hn, us, cand, ?_, p0, by omega⟩
    refine Node.fits_antitone (t := t) pt ?_
    rw [et]
    exact spec.2.1 (by omega)
  have eq : (chosen.filterMap fun p => v[p.1]?.map fun n =>
        (p.1, n.node.demand sh p.2 (n.sky.windowMin s (plus s sh.limit))))
      = chosen.map fun p => (p.1, (v[p.1]?.map fun n =>
        n.node.demand sh p.2 (n.sky.windowMin s (plus s sh.limit))).getD default) := by
    clear nd required mn mx sum c h each
    induction chosen with
    | nil => rfl
    | cons p l ih =>
      obtain ⟨n, hn, _⟩ := node p (by simp)
      simp only [List.filterMap_cons, hn, Option.map_some, List.map_cons, Option.getD_some]
      exact congrArg _ (ih fun q hq => node q (List.mem_cons_of_mem _ hq))
  rw [eq]
  have keys : (chosen.map fun p => (p.1, (v[p.1]?.map fun n =>
      n.node.demand sh p.2 (n.sky.windowMin s (plus s sh.limit))).getD default)).map Prod.fst
      = chosen.map Prod.fst := by
    rw [List.map_map]; rfl
  refine ⟨by rw [keys]; exact nd, fun q hq => ?_, fun c => (by rw [multi] at c; cases c),
    fun _ => ⟨fun q hq => ?_, fun i hi => by rw [keys]; exact required i hi, by simpa using mn,
      by simpa using mx, ?_⟩⟩
  · obtain ⟨p, hp, rfl⟩ := List.mem_map.mp hq
    obtain ⟨n, hn, us, _, f, _, _⟩ := node p hp
    simp only [hn, Option.map_some, Option.getD_some]
    exact fits1_demand ok shok hn us hs hs' f
  · obtain ⟨p, hp, rfl⟩ := List.mem_map.mp hq
    obtain ⟨n, hn, _, cand, _, p0, pt⟩ := node p hp
    simp only [hn, Option.map_some, Option.getD_some]
    exact ⟨cand, p0, pt⟩
  · rw [List.map_map, ← sum]
    refine congrArg _ (List.map_congr_left fun p hp => ?_)
    obtain ⟨n, hn, _⟩ := node p hp
    simp only [Function.comp, hn, Option.map_some, Option.getD_some]
    rfl

theorem bestSet_complete {v : View} {now : Nat} (ok : ViewOk v now) {sh : Shape} (shok : ShapeOk v sh)
    (multi : sh.isSingle = false) {s : Nat} (hs' : s < FAR) {P : Places} (h : Valid v sh s P) :
    (bestSet v sh s (plus s sh.limit)).isSome := by
  obtain ⟨cand, required, mn, mx, sum⟩ := h.multi multi
  unfold bestSet
  rw [Option.isSome_map]
  refine choose_complete (rooms_nodup _ _ shok.candidates) shok.required ?_
    (P.map fun p => (p.1, p.2.tasks)) ?_ ?_ ?_ (by simpa using mn) (by simpa using mx) ?_
  · intro p hp
    obtain ⟨_, n, _, _, e, _⟩ := mem_rooms.mp hp
    have := (n.node.maxTasks_spec sh (min sh.nodeTasks sh.tasks) (n.sky.windowMin s (plus s sh.limit))).1
    have := shok.tasks_le
    omega
  · rw [List.map_map]; exact h.distinct
  · intro q hq
    obtain ⟨p, hp, rfl⟩ := List.mem_map.mp hq
    obtain ⟨n, hn, us, f⟩ := fits_of_fits1 ok shok.limit_pos hs' (h.each p hp)
    obtain ⟨c, p0, pt⟩ := cand p hp
    have spec := n.node.maxTasks_spec sh (min sh.nodeTasks sh.tasks) (n.sky.windowMin s (plus s sh.limit))
    have le := spec.2.2 p.2.tasks p0 pt f
    exact ⟨_, mem_rooms.mpr ⟨c, n, hn, us, rfl, Nat.le_trans (h.floor_le shok hp) le⟩, le⟩
  · intro i hi
    have := required i hi
    rw [List.map_map]
    exact this
  · rw [← sum, total, List.map_map]
    exact Nat.le_refl _

/-! ## Starting now -/

/-- `place` returns only valid assignments. -/
theorem place_valid {v : View} {now : Nat} (ok : ViewOk v now) {sh : Shape} (shok : ShapeOk v sh)
    {s : Nat} (hs : now ≤ s) (hs' : s < FAR) {P : Places} (h : place v sh s (plus s sh.limit) = some P) :
    Valid v sh s P := by
  unfold place at h
  split at h
  · rename_i single
    obtain ⟨p, b, rfl⟩ := Option.map_eq_some_iff.mp h
    obtain ⟨mem, n, hn, us, f, e⟩ := bestNode_some b
    have fit : Fits1 v sh s p.1 p.2 := by rw [e]; exact fits1_demand ok shok hn us hs hs' f
    refine ⟨by simp, fun q hq => ?_, fun _ => ⟨p.1, p.2, rfl, mem, by rw [e]; rfl⟩,
      fun c => by rw [single] at c; cases c⟩
    rw [List.mem_singleton] at hq
    subst hq
    exact fit
  · rename_i multi
    exact bestSet_valid ok shok (by simpa using multi) hs hs' h

/-- `place` finds an assignment whenever there is a valid one. -/
theorem place_complete {v : View} {now : Nat} (ok : ViewOk v now) {sh : Shape} (shok : ShapeOk v sh)
    {s : Nat} (hs' : s < FAR) {P : Places} (h : Valid v sh s P) :
    (place v sh s (plus s sh.limit)).isSome := by
  unfold place
  split
  · rename_i single
    obtain ⟨i, d, rfl, mem, tasks⟩ := h.single single
    obtain ⟨n, hn, us, f⟩ := fits_of_fits1 ok shok.limit_pos hs' (h.each (i, d) (by simp))
    rw [Option.isSome_map]
    exact bestNode_isSome mem ⟨n, hn, us, by rw [← tasks]; exact f⟩
  · rename_i multi
    exact bestSet_complete ok shok (by simpa using multi) hs' h

/-! ## The earliest start -/

/-- Where node `i` alone could first take the whole job. -/
def firstAt (v : View) (sh : Shape) (now i : Nat) : Option (Nat × Vec) :=
  v[i]?.bind fun n =>
    if n.usable then n.sky.earliest now sh.limit (n.node.fits sh sh.tasks) else none

theorem earliestNodeStep_spec (v : View) (sh : Shape) (now : Nat)
    (best : Option ((Nat × Nat × Nat) × Nat)) (i : Nat) :
    (∀ x, earliestNodeStep v sh now best i = some x → best = some x ∨
        x.2 = i ∧ ∃ low, firstAt v sh now i = some (x.1.1, low)) ∧
      (best.isSome → (earliestNodeStep v sh now best i).isSome) ∧
      (∀ t low, firstAt v sh now i = some (t, low) →
        ∃ x, earliestNodeStep v sh now best i = some x ∧ x.1.1 ≤ t) ∧
      (∀ x y, best = some x → earliestNodeStep v sh now best i = some y → y.1.1 ≤ x.1.1) := by
  unfold earliestNodeStep firstAt
  cases hn : v[i]? with
  | none => simp +contextual
  | some n =>
    simp only [Option.bind_some]
    cases us : n.usable
    · simp +contextual
    simp only [Bool.not_true, Bool.false_eq_true, ite_false, ite_true]
    cases e : n.sky.earliest now sh.limit (n.node.fits sh sh.tasks) with
    | none => simp +contextual
    | some r =>
      obtain ⟨start, low⟩ := r
      simp only [Option.some.injEq, Prod.mk.injEq]
      cases best with
      | none =>
        refine ⟨fun x h => Or.inr ?_, fun _ => rfl, fun t l h => ⟨_, rfl, ?_⟩, fun x y c => by cases c⟩
        · cases h; exact ⟨rfl, low, rfl, rfl⟩
        · exact Nat.le_of_eq h.1
      | some b =>
        simp only
        split
        · rename_i c
          simp only [less3, Bool.or_eq_true, Bool.and_eq_true, decide_eq_true_eq, beq_iff_eq] at c
          refine ⟨fun x h => Or.inr ?_, fun _ => rfl, fun t l h => ⟨_, rfl, ?_⟩, fun x y a b' => ?_⟩
          · cases h; exact ⟨rfl, low, rfl, rfl⟩
          · exact Nat.le_of_eq h.1
          · cases a; cases b'
            show start ≤ _
            omega
        · rename_i c
          have le : b.1.1 ≤ start := by
            refine Nat.le_of_not_lt fun d => c ?_
            simp only [less3, Bool.or_eq_true, decide_eq_true_eq]
            exact Or.inl d
          refine ⟨fun x h => Or.inl h, fun _ => rfl, fun t l h => ⟨_, rfl, by omega⟩, fun x y a b' => ?_⟩
          cases a; cases b'
          exact Nat.le_refl _

theorem earliestNode_fold (v : View) (sh : Shape) (now : Nat) (l : List Nat)
    (init : Option ((Nat × Nat × Nat) × Nat)) :
    (∀ x, l.foldl (earliestNodeStep v sh now) init = some x → init = some x ∨
        x.2 ∈ l ∧ ∃ low, firstAt v sh now x.2 = some (x.1.1, low)) ∧
      (∀ y x, init = some y → l.foldl (earliestNodeStep v sh now) init = some x → x.1.1 ≤ y.1.1) ∧
      (∀ i ∈ l, ∀ t low, firstAt v sh now i = some (t, low) →
        ∃ x, l.foldl (earliestNodeStep v sh now) init = some x ∧ x.1.1 ≤ t) ∧
      (init.isSome → (l.foldl (earliestNodeStep v sh now) init).isSome) := by
  induction l generalizing init with
  | nil =>
    refine ⟨fun x h => Or.inl h, fun y x a b => ?_, by simp, fun h => h⟩
    rw [a] at b
    cases b
    exact Nat.le_refl _
  | cons i l ih =>
    simp only [List.foldl_cons]
    obtain ⟨i1, i2, i3, i4⟩ := ih (earliestNodeStep v sh now init i)
    obtain ⟨s1, s2, s3, s4⟩ := earliestNodeStep_spec v sh now init i
    refine ⟨fun x h => ?_, fun y x a b => ?_, fun j hj t low f => ?_, fun h => i4 (s2 h)⟩
    · rcases i1 x h with h | ⟨m, g⟩
      · rcases s1 x h with h | ⟨e, g⟩
        · exact Or.inl h
        · subst e; exact Or.inr ⟨by simp, g⟩
      · exact Or.inr ⟨List.mem_cons_of_mem _ m, g⟩
    · obtain ⟨z, hz⟩ := Option.isSome_iff_exists.mp (s2 (by rw [a]; rfl))
      exact Nat.le_trans (i2 z x hz b) (s4 y z a hz)
    · rcases List.mem_cons.mp hj with rfl | hj
      · obtain ⟨z, hz, le⟩ := s3 t low f
        obtain ⟨x, hx⟩ := Option.isSome_iff_exists.mp (i4 (by rw [hz]; rfl))
        exact ⟨x, hx, Nat.le_trans (i2 z x hz hx) le⟩
      · exact i3 j hj t low f

theorem earliestNode_valid {v : View} {now : Nat} (ok : ViewOk v now) {sh : Shape}
    (shok : ShapeOk v sh) (single : sh.isSingle = true) {s : Nat} {P : Places}
    (h : earliestNode v sh now = some (s, P)) : now ≤ s ∧ s < FAR ∧ Valid v sh s P := by
  unfold earliestNode at h
  split at h
  · cases h
  rename_i x score i e
  rcases (earliestNode_fold v sh now _ none).1 _ e with c | ⟨mem, low, f⟩
  · cases c
  simp only at mem f
  unfold firstAt at f
  obtain ⟨n, hn, f⟩ := Option.bind_eq_some_iff.mp f
  split at f
  case isFalse => cases f
  rename_i us
  have m := mem_of_get hn
  have mono : Monotone n.node.cap (n.node.fits sh sh.tasks) :=
    fun a b le cap g => Node.fits_mono (ok.node n m) le cap g
  obtain ⟨from_now, far, lw, fits, _⟩ := Sky.earliest_some (ok.sky n m) (ok.below n m) mono
    ok.early shok.limit_pos f
  rw [hn] at h
  simp only [Option.map_some, Option.some.injEq, Prod.mk.injEq] at h
  obtain ⟨rfl, rfl⟩ := h
  rw [lw] at fits
  have fit := fits1_demand ok shok hn us from_now far fits
  refine ⟨from_now, far, by simp, fun q hq => ?_,
    fun _ => ⟨i, n.node.demand sh sh.tasks (n.sky.windowMin score.1 (plus score.1 sh.limit)), rfl, mem, rfl⟩,
    fun c => by rw [single] at c; cases c⟩
  rw [List.mem_singleton] at hq
  subst hq
  exact fit

theorem earliestNode_first {v : View} {now : Nat} (ok : ViewOk v now) {sh : Shape}
    (shok : ShapeOk v sh) (single : sh.isSingle = true) {s : Nat} (hs : now ≤ s) (hs' : s < FAR)
    {P : Places} (h : Valid v sh s P) :
    ∃ s' P', earliestNode v sh now = some (s', P') ∧ s' ≤ s := by
  obtain ⟨i, d, rfl, mem, tasks⟩ := h.single single
  obtain ⟨n, hn, us, f⟩ := fits_of_fits1 ok shok.limit_pos hs' (h.each (i, d) (by simp))
  simp only at f
  rw [tasks] at f
  have m := mem_of_get hn
  have mono : Monotone n.node.cap (n.node.fits sh sh.tasks) :=
    fun a b le cap g => Node.fits_mono (ok.node n m) le cap g
  -- The node's own earliest start is no later than `s`.
  have own : ∃ t low, firstAt v sh now i = some (t, low) ∧ t ≤ s := by
    unfold firstAt
    rw [hn, Option.bind_some, ite_eq_left us]
    cases e : n.sky.earliest now sh.limit (n.node.fits sh sh.tasks) with
    | none =>
      have := Sky.earliest_none (ok.sky n m) (ok.below n m) mono ok.early shok.limit_pos e hs hs'
      rw [f] at this; cases this
    | some r =>
      obtain ⟨t, low⟩ := r
      obtain ⟨_, _, _, _, before⟩ := Sky.earliest_some (ok.sky n m) (ok.below n m) mono
        ok.early shok.limit_pos e
      refine ⟨t, low, rfl, Nat.le_of_not_lt fun c => ?_⟩
      rw [before s hs c] at f
      cases f
  obtain ⟨t, low, ft, le⟩ := own
  obtain ⟨x, hx, xle⟩ := (earliestNode_fold v sh now _ none).2.2.1 i mem t low ft
  unfold earliestNode
  rw [hx]
  simp only
  rcases (earliestNode_fold v sh now _ none).1 _ hx with c | ⟨_, low', f'⟩
  · cases c
  unfold firstAt at f'
  obtain ⟨n', hn', _⟩ := Option.bind_eq_some_iff.mp f'
  rw [hn']
  exact ⟨_, _, rfl, Nat.le_trans xle le⟩

theorem sorted_getD_le {l : List Nat} (sorted : l.Pairwise (· ≤ ·)) {k s : Nat}
    (h : k < (l.filter fun x => decide (x ≤ s)).length) : l.getD k 0 ≤ s := by
  induction l generalizing k with
  | nil => simp at h
  | cons x l ih =>
    rw [List.pairwise_cons] at sorted
    by_cases c : x ≤ s
    · cases k with
      | zero => simpa using c
      | succ k =>
        rw [List.filter_cons_of_pos (by simpa using c)] at h
        simp only [List.getD_cons_succ]
        exact ih sorted.2 (by simpa using h)
    · have : (x :: l).filter (fun y => decide (y ≤ s)) = [] := by
        refine List.filter_eq_nil_iff.mpr fun y hy => ?_
        rcases List.mem_cons.mp hy with rfl | hy
        · simpa using c
        · have := sorted.1 y hy
          simp only [decide_eq_true_eq]
          omega
      rw [this] at h
      cases h

/-- No start is possible before `min_nodes` nodes each have room for one task. -/
theorem opens_bound {v : View} {now : Nat} (ok : ViewOk v now) {sh : Shape} (shok : ShapeOk v sh)
    (multi : sh.isSingle = false) {t s : Nat} (hn : now ≤ t) (ht : t < FAR) (hs : t ≤ s) (hs' : s < FAR)
    {P : Places} (h : Valid v sh s P) :
    let o := (opens v sh t).mergeSort fun a b => decide (a ≤ b)
    max sh.minNodes 1 - 1 < o.length ∧ o.getD (max sh.minNodes 1 - 1) 0 ≤ s := by
  obtain ⟨cand, _, mn, _, _⟩ := h.multi multi
  intro o
  -- Every node of `P` has opened by `s`.
  have opened : ∀ p ∈ P, ∃ e, (v[p.1]?.bind fun n =>
      if n.usable then (n.sky.earliest t sh.limit (n.node.fits sh 1)).map Prod.fst else none) = some e
        ∧ e ≤ s := by
    intro p hp
    obtain ⟨n, hn', us, f⟩ := fits_of_fits1 ok shok.limit_pos hs' (h.each p hp)
    obtain ⟨_, p0, _⟩ := cand p hp
    have one := Node.fits_antitone (s := 1) (by omega) f
    have m := mem_of_get hn'
    have mono : Monotone n.node.cap (n.node.fits sh 1) :=
      fun a b le cap g => Node.fits_mono (ok.node n m) le cap g
    have past : n.sky.origin ≤ t := Nat.le_trans (ok.past n m) hn
    rw [hn', Option.bind_some, ite_eq_left us]
    cases e : n.sky.earliest t sh.limit (n.node.fits sh 1) with
    | none =>
      have := Sky.earliest_none (ok.sky n m) (ok.below n m) mono ht shok.limit_pos e hs hs'
      rw [one] at this; cases this
    | some r =>
      obtain ⟨st, low⟩ := r
      obtain ⟨_, _, _, _, before⟩ := Sky.earliest_some (ok.sky n m) (ok.below n m) mono
        ht shok.limit_pos e
      refine ⟨st, rfl, Nat.le_of_not_lt fun c => ?_⟩
      rw [before s hs c] at one
      cases one
  have count : P.length ≤ ((opens v sh t).filter fun x => decide (x ≤ s)).length := by
    have key : ∀ (l : List Nat), (l.filter fun i => decide (∃ p ∈ P, p.1 = i)).length
        ≤ ((l.filterMap fun i => v[i]?.bind fun n =>
            if n.usable then (n.sky.earliest t sh.limit (n.node.fits sh 1)).map Prod.fst else none).filter
              fun x => decide (x ≤ s)).length := by
      intro l
      induction l with
      | nil => exact Nat.le_refl _
      | cons i l ih =>
        by_cases c : ∃ p ∈ P, p.1 = i
        · obtain ⟨p, hp, rfl⟩ := c
          obtain ⟨e, he, le⟩ := opened p hp
          rw [List.filter_cons_of_pos (by simpa using ⟨p.2, hp⟩)]
          simp only [List.filterMap_cons, he]
          rw [List.filter_cons_of_pos (by simpa using le)]
          simpa using ih
        · rw [List.filter_cons_of_neg (by simpa using c), List.filterMap_cons]
          split
          · exact ih
          · rw [List.filter_cons]
            split
            · exact Nat.le_trans ih (Nat.le_succ _)
            · exact ih
    refine Nat.le_trans ?_ (key sh.candidates)
    have sub : P.map Prod.fst ⊆ sh.candidates.filter fun i => decide (∃ p ∈ P, p.1 = i) := by
      intro i hi
      obtain ⟨p, hp, rfl⟩ := List.mem_map.mp hi
      exact List.mem_filter.mpr ⟨(cand p hp).1, by simpa using ⟨p.2, hp⟩⟩
    simpa using h.distinct.length_le_of_subset sub
  have perm : o.Perm (opens v sh t) := List.mergeSort_perm _ _
  have count' : max sh.minNodes 1 - 1 < (o.filter fun x => decide (x ≤ s)).length := by
    rw [(perm.filter _).length_eq]
    have := shok.min_pos
    omega
  refine ⟨Nat.lt_of_lt_of_le count' (List.length_filter_le _ _), sorted_getD_le ?_ count'⟩
  have := List.pairwise_mergeSort (le := fun a b : Nat => decide (a ≤ b))
    (fun a b c h g => by simp only [decide_eq_true_eq] at h g ⊢; omega)
    (fun a b => by simp only [Bool.or_eq_true, decide_eq_true_eq]; omega) (opens v sh t)
  exact this.imp fun h => by simpa using h

/-- Instants at which some opening is found are real instants. -/
theorem opens_lt {v : View} {now : Nat} (ok : ViewOk v now) {sh : Shape} (shok : ShapeOk v sh)
    {t : Nat} (ht : t < FAR) : ∀ e ∈ opens v sh t, e < FAR := by
  intro e he
  simp only [opens, List.mem_filterMap, Option.bind_eq_some_iff] at he
  obtain ⟨i, _, n, hn, f⟩ := he
  split at f
  case isFalse => cases f
  obtain ⟨⟨st, low⟩, f', rfl⟩ := Option.map_eq_some_iff.mp f
  have m := mem_of_get hn
  have mono : Monotone n.node.cap (n.node.fits sh 1) :=
    fun a b le cap g => Node.fits_mono (ok.node n m) le cap g
  exact (Sky.earliest_some (ok.sky n m) (ok.below n m) mono ht shok.limit_pos f').2.1

theorem count_above_lt {l : List Nat} {a b : Nat} (hab : a < b) (hb : b ∈ l) :
    (l.filter fun x => decide (b < x)).length < (l.filter fun x => decide (a < x)).length := by
  induction l with
  | nil => cases hb
  | cons x l ih =>
    have mono : (l.filter fun x => decide (b < x)).length ≤ (l.filter fun x => decide (a < x)).length :=
      length_filter_mono fun y _ h => by simp only [decide_eq_true_eq] at h ⊢; omega
    rcases List.mem_cons.mp hb with rfl | hb
    · rw [List.filter_cons_of_neg (by simp), List.filter_cons_of_pos (by simpa using hab)]
      simpa using Nat.lt_succ_of_le mono
    · have := ih hb
      simp only [List.filter_cons]
      split <;> split
      · simpa using this
      · rename_i c d
        simp only [decide_eq_true_eq] at c d
        omega
      · simp only [List.length_cons]; omega
      · exact this

/-- The loop of `earliest_set` finds the first instant with a valid assignment. -/
theorem earliestSetGo_spec {v : View} {now : Nat} (ok : ViewOk v now) {sh : Shape}
    (shok : ShapeOk v sh) (multi : sh.isSingle = false) :
    ∀ (fuel t : Nat), now ≤ t → t < FAR →
      (∀ s P, now ≤ s → s < t → ¬ Valid v sh s P) →
      ((boundaries v).filter fun x => decide (t < x)).length < fuel →
      match earliestSetGo v sh fuel t with
      | some (s, P) => now ≤ s ∧ s < FAR ∧ Valid v sh s P ∧
          ∀ s' P', now ≤ s' → s' < s → ¬ Valid v sh s' P'
      | none => ∀ s P, now ≤ s → s < FAR → ¬ Valid v sh s P := by
  intro fuel
  induction fuel with
  | zero => intro t _ _ _ f; omega
  | succ fuel ih =>
    intro t hn ht before f
    simp only [earliestSetGo]
    have bound := fun (s : Nat) (P : Places) (hs : t ≤ s) (hs' : s < FAR) (h : Valid v sh s P) =>
      opens_bound ok shok multi hn ht hs hs' h
    by_cases short : ((opens v sh t).mergeSort fun a b => decide (a ≤ b)).length ≤ max sh.minNodes 1 - 1
    · rw [ite_eq_left short]
      intro s P hs hs' h
      by_cases c : s < t
      · exact before s P hs c h
      · have := (bound s P (by omega) hs' h).1
        omega
    · rw [ite_eq_right short]
      have long := short
      generalize ht' : max t (((opens v sh t).mergeSort fun a b => decide (a ≤ b)).getD
        (max sh.minNodes 1 - 1) 0) = t'
      have tt' : t ≤ t' := by omega
      have t'far : t' < FAR := by
        rw [← ht', Nat.max_lt]
        refine ⟨ht, ?_⟩
        have lt : max sh.minNodes 1 - 1
            < ((opens v sh t).mergeSort fun a b => decide (a ≤ b)).length := by omega
        have : ((opens v sh t).mergeSort fun a b => decide (a ≤ b))[max sh.minNodes 1 - 1]
            ∈ opens v sh t := (List.mergeSort_perm _ _).mem_iff.mp (List.getElem_mem lt)
        rw [List.getD_eq_getElem?_getD, List.getElem?_eq_getElem lt]
        exact opens_lt ok shok ht _ this
      have none_before : ∀ s P, now ≤ s → s < t' → ¬ Valid v sh s P := by
        intro s P hs lt h
        by_cases c : s < t
        · exact before s P hs c h
        · have := (bound s P (by omega) (by omega) h).2
          omega
      cases e : bestSet v sh t' (plus t' sh.limit) with
      | some places =>
        exact ⟨by omega, t'far, bestSet_valid ok shok multi (by omega) t'far e, none_before⟩
      | none =>
        -- Nothing fits at `t'`, nor anywhere up to the next change.
        have not_here : ∀ P, ¬ Valid v sh t' P := by
          intro P h
          have := bestSet_complete ok shok multi t'far h
          rw [e] at this
          cases this
        have same : ∀ s, t' ≤ s → s < FAR →
            (∀ i ∈ sh.candidates, ∀ n, v[i]? = some n → n.usable = true →
              ∀ b ∈ n.sky.origin :: n.sky.rest.map Prod.fst, t' < b → s < b) →
            ∀ P, ¬ Valid v sh s P := by
          intro s le far quiet P h
          refine not_here P ⟨h.distinct, fun p hp => ?_, h.single, h.multi⟩
          obtain ⟨n, hn', us, fit, room, cores⟩ := h.each p hp
          have m := mem_of_get hn'
          have cand := (h.multi multi).1 p hp
          refine ⟨n, hn', us, fit, room.trans ?_, cores⟩
          refine windowMin_le_at_start (vj := n.sky.value t') (ok.sky n m) le far shok.limit_pos fun u a b => ?_
          -- No segment starts in `(t', s]`, so the value stays.
          have none : ∀ q ∈ n.sky.rest, q.1 ≤ t' ∨ s < q.1 := by
            intro q hq
            rcases Nat.lt_or_ge t' q.1 with c | c
            · exact Or.inr (quiet p.1 cand.1 n hn' us q.1
                (List.mem_cons_of_mem _ (List.mem_map.mpr ⟨q, hq, rfl⟩)) c)
            · exact Or.inl c
          have constant : ∀ (cur : Vec) (lo : Nat) (r : List (Nat × Vec)), Incr lo r →
              (∀ q ∈ r, q.1 ≤ t' ∨ s < q.1) → valueFrom cur r u = valueFrom cur r t' := by
            intro cur lo r
            induction r generalizing cur lo with
            | nil => intro _ _; rfl
            | cons q r ih' =>
              intro inc h'
              obtain ⟨_, _, inc'⟩ := inc
              simp only [valueFrom]
              rcases h' q (by simp) with c | c
              · rw [ite_eq_left (by omega), ite_eq_left c]
                exact ih' _ _ inc' fun x hx => h' x (List.mem_cons_of_mem _ hx)
              · rw [ite_eq_right (by omega), ite_eq_right (by omega)]
          exact constant _ _ _ (ok.sky n m).incr none
        cases next : nextOpening v sh t' with
        | none =>
          intro s P hs hs' h
          by_cases c : s < t'
          · exact none_before s P hs c h
          refine same s (by omega) hs' (fun i hi n hn' us b hb tb => ?_) P h
          exfalso
          unfold nextOpening at next
          rw [List.min?_eq_none_iff] at next
          have : n.sky.nextChange t' = none := by
            cases g : n.sky.nextChange t' with
            | none => rfl
            | some x =>
              have : x ∈ sh.candidates.filterMap fun i => v[i]?.bind fun n =>
                  if n.usable then n.sky.nextChange t' else none := by
                refine List.mem_filterMap.mpr ⟨i, hi, ?_⟩
                rw [hn', Option.bind_some, ite_eq_left us, g]
              rw [next] at this
              cases this
          unfold Sky.nextChange at this
          rw [List.find?_eq_none] at this
          exact this b hb (by simpa using tb)
        | some x =>
          simp only
          unfold nextOpening at next
          have xmem := List.min?_mem next
          have least := (List.min?_eq_some_iff.mp next).2
          obtain ⟨i, hi, gx⟩ := List.mem_filterMap.mp xmem
          obtain ⟨n, hn', gx⟩ := Option.bind_eq_some_iff.mp gx
          split at gx
          case isFalse => cases gx
          rename_i us
          have m := mem_of_get hn'
          unfold Sky.nextChange at gx
          have xb := List.mem_of_find?_eq_some gx
          have t'x : t' < x := by simpa using List.find?_some gx
          have xfar : x < FAR := by
            rcases List.mem_cons.mp xb with rfl | h
            · exact (ok.sky n m).origin_lt
            · obtain ⟨q, hq, rfl⟩ := List.mem_map.mp h
              exact ((ok.sky n m).incr.lt_of_mem q hq).2
          have xin : x ∈ boundaries v :=
            List.mem_flatMap.mpr ⟨n, m, xb⟩
          refine ih x (by omega) xfar (fun s P hs lt h => ?_) ?_
          · by_cases c : s < t'
            · exact none_before s P hs c h
            refine same s (by omega) (by omega) (fun i' hi' n' hn'' us' b hb tb => ?_) P h
            -- The next change of that node is at `x` or later.
            have : ∃ y, n'.sky.nextChange t' = some y ∧ y ≤ b := by
              unfold Sky.nextChange
              have nd := (ok.sky n' (mem_of_get hn''))
              have sorted : (n'.sky.origin :: n'.sky.rest.map Prod.fst).Pairwise (· < ·) := by
                have inc : ∀ (lo : Nat) (r : List (Nat × Vec)), Incr lo r →
                    (lo :: r.map Prod.fst).Pairwise (· < ·) := by
                  intro lo r
                  induction r generalizing lo with
                  | nil => intro _; simp
                  | cons q r ih' =>
                    intro h
                    have tail := ih' q.1 h.2.2
                    rw [List.map_cons, List.pairwise_cons]
                    refine ⟨fun y hy => ?_, tail⟩
                    rcases List.mem_cons.mp hy with rfl | hy
                    · exact h.1
                    · exact Nat.lt_trans h.1 ((List.pairwise_cons.mp tail).1 y hy)
                exact inc _ _ nd.incr
              have first : ∀ (l : List Nat), l.Pairwise (· < ·) → b ∈ l →
                  ∃ y, l.find? (fun s => decide (t' < s)) = some y ∧ y ≤ b := by
                intro l
                induction l with
                | nil => intro _ h; cases h
                | cons z l ih' =>
                  intro pw hb'
                  rw [List.pairwise_cons] at pw
                  by_cases c' : t' < z
                  · refine ⟨z, List.find?_cons_of_pos (by simpa using c'), ?_⟩
                    rcases List.mem_cons.mp hb' with rfl | hb'
                    · exact Nat.le_refl _
                    · exact Nat.le_of_lt (pw.1 b hb')
                  · rcases List.mem_cons.mp hb' with rfl | hb'
                    · exact absurd tb c'
                    · obtain ⟨y, hy, le⟩ := ih' pw.2 hb'
                      exact ⟨y, (List.find?_cons_of_neg (by simpa using c')).trans hy, le⟩
              exact first _ sorted hb
            obtain ⟨y, hy, le⟩ := this
            have : x ≤ y := by
              refine least y (List.mem_filterMap.mpr ⟨i', hi', ?_⟩)
              rw [hn'', Option.bind_some, ite_eq_left us', hy]
            omega
          · have := count_above_lt t'x xin
            have mono : ((boundaries v).filter fun y => decide (t' < y)).length
                ≤ ((boundaries v).filter fun y => decide (t < y)).length :=
              length_filter_mono fun y _ h => by simp only [decide_eq_true_eq] at h ⊢; omega
            omega

theorem earliestSet_spec {v : View} {now : Nat} (ok : ViewOk v now) {sh : Shape}
    (shok : ShapeOk v sh) (multi : sh.isSingle = false) :
    match earliestSet v sh now with
    | some (s, P) => now ≤ s ∧ s < FAR ∧ Valid v sh s P ∧
        ∀ s' P', now ≤ s' → s' < s → ¬ Valid v sh s' P'
    | none => ∀ s P, now ≤ s → s < FAR → ¬ Valid v sh s P :=
  earliestSetGo_spec ok shok multi _ now (Nat.le_refl _) ok.early
    (fun _ _ h g _ => by omega) (Nat.lt_succ_of_le (List.length_filter_le _ _))

/-- `earliest` returns a valid assignment at a real instant. -/
theorem earliest_valid {v : View} {now : Nat} (ok : ViewOk v now) {sh : Shape} (shok : ShapeOk v sh)
    {s : Nat} {P : Places} (h : earliest v sh now = some (s, P)) :
    now ≤ s ∧ s < FAR ∧ Valid v sh s P := by
  unfold earliest at h
  split at h
  · rename_i single
    exact earliestNode_valid ok shok single h
  · rename_i multi
    have := earliestSet_spec ok shok (by simpa using multi)
    rw [h] at this
    exact ⟨this.1, this.2.1, this.2.2.1⟩

/-- And no valid assignment exists before the one returned. -/
theorem earliest_first {v : View} {now : Nat} (ok : ViewOk v now) {sh : Shape} (shok : ShapeOk v sh)
    {s : Nat} (hs : now ≤ s) (hs' : s < FAR) {P : Places} (h : Valid v sh s P) :
    ∃ s' P', earliest v sh now = some (s', P') ∧ s' ≤ s := by
  unfold earliest
  split
  · rename_i single
    exact earliestNode_first ok shok single hs hs' h
  · rename_i multi
    have spec := earliestSet_spec ok shok (by simpa using multi)
    revert spec
    cases earliestSet v sh now with
    | none => intro spec; exact absurd h (spec s P hs hs')
    | some r =>
      intro spec
      exact ⟨r.1, r.2, rfl, Nat.le_of_not_lt fun c => spec.2.2.2 s P hs c h⟩

end Purr
