/-!
# Heterogeneous job placement, live node resize, partial-node reservations, and energy deltas

Models and verifies four scheduling and accounting subsystems:

1. Multi-component `HetJob` atomic all-or-nothing placement (`placeHetJob`, `placeHetJobAtomic`):
   - `hetjob_component_disjointness`: accepted placements assign pairwise-disjoint node sets
     across all components.
   - `hetjob_capacity_conservation_per_node` and `hetjob_capacity_conservation_total`:
     remaining free capacity plus committed demand equals pre-placement capacity.
   - `hetjob_failure_zero_partial_hold`: any failure leaves the capacity map 100% unchanged.

2. Live running-job `NumNodes` shrink (`resizeJobShrink`, `resizeJobGrow`):
   - `resize_shrink_capacity_conservation` and `resize_shrink_no_oversubscription`:
     shrinking conserves `held + free` and never oversubscribes `totalNodes`.
   - `resize_shrink_preserves_disjoint_nodup` and `resize_shrink_preserves_nonempty_held`:
     keeps `held` and `free` duplicate-free and disjoint with at least one running node left.
   - `resize_shrink_enables_waiting_job`: released nodes become immediately eligible for
     waiting demand.
   - `resize_grow_unauthorized_rejected`: growing without authorization is always refused.

3. `CoreCnt=` partial-node core reservation + `Accounts=` allow/deny ACL + fallback list:
   - `acl_deny_overrides_allow`, `acl_allow_empty_permits_non_denied`, and
     `acl_allow_nonempty_requires_mem`.
   - `select_first_eligible_sound`, `select_first_eligible_fallback`, and
     `admit_on_resv_preserves_wf`.

4. Monotonic RAPL + NVML energy counter delta with hardware wrap-around modulus:
   - `counterDelta_lt_mod`, `counterDelta_no_wrap`, `counterDelta_single_wrap`,
     `counterDelta_telescoping_single_wrap`, and `multiDeviceEnergy_telescoping`.
-/

namespace Purr.HetJobResizeAndResv

/-! ## Shared helpers -/

/-- Decidable `Nat` membership test using `BEq`. -/
def memNat (x : Nat) : List Nat → Bool
  | [] => false
  | y :: rest => (x == y) || memNat x rest

theorem memNat_iff_mem (x : Nat) (xs : List Nat) :
    memNat x xs = true ↔ x ∈ xs := by
  induction xs with
  | nil =>
    simp only [memNat, Bool.false_eq_true, List.not_mem_nil]
  | cons y rest ih =>
    simp only [memNat, Bool.or_eq_true, beq_iff_eq, List.mem_cons, ih]

/-- Decidable duplicate-free check over `List Nat`. -/
def nodupBool : List Nat → Bool
  | [] => true
  | x :: rest => !memNat x rest && nodupBool rest

theorem nodupBool_iff_nodup (xs : List Nat) :
    nodupBool xs = true ↔ xs.Nodup := by
  induction xs with
  | nil =>
    simp only [nodupBool, List.nodup_nil]
  | cons x rest ih =>
    simp only [nodupBool, Bool.and_eq_true, List.nodup_cons, ih]
    constructor
    · rintro ⟨hnot, hrest⟩
      refine ⟨?_, hrest⟩
      intro hmem
      have ht := (memNat_iff_mem x rest).mpr hmem
      rw [ht] at hnot
      cases hnot
    · rintro ⟨hnot, hrest⟩
      refine ⟨?_, hrest⟩
      cases hm : memNat x rest with
      | false => rfl
      | true => exact absurd ((memNat_iff_mem x rest).mp hm) hnot

/-- Decidable subset check over `List Nat`. -/
def subsetBool : List Nat → List Nat → Bool
  | [], _ => true
  | x :: rest, ys => memNat x ys && subsetBool rest ys

theorem subsetBool_iff_subset (xs ys : List Nat) :
    subsetBool xs ys = true ↔ ∀ x ∈ xs, x ∈ ys := by
  induction xs with
  | nil =>
    simp only [subsetBool, List.not_mem_nil, false_implies, implies_true]
  | cons x rest ih =>
    simp only [subsetBool, Bool.and_eq_true, memNat_iff_mem, ih, List.mem_cons]
    constructor
    · rintro ⟨hx, hrest⟩ z hz
      cases hz with
      | inl heq => subst heq; exact hx
      | inr htail => exact hrest z htail
    · intro hall
      exact ⟨hall x (Or.inl rfl), fun z hz => hall z (Or.inr hz)⟩

/-- Decidable disjointness check over `List Nat`. -/
def listDisjointBool : List Nat → List Nat → Bool
  | [], _ => true
  | x :: rest, ys => !memNat x ys && listDisjointBool rest ys

theorem listDisjointBool_iff (xs ys : List Nat) :
    listDisjointBool xs ys = true ↔ ∀ x ∈ xs, x ∉ ys := by
  induction xs with
  | nil =>
    simp only [listDisjointBool, List.not_mem_nil, false_implies, implies_true]
  | cons x rest ih =>
    simp only [listDisjointBool, Bool.and_eq_true, ih, List.mem_cons]
    constructor
    · rintro ⟨hnot, hrest⟩ z hz
      cases hz with
      | inl heq =>
        subst heq
        intro hmem
        have ht := (memNat_iff_mem z ys).mpr hmem
        rw [ht] at hnot
        cases hnot
      | inr htail => exact hrest z htail
    · intro hall
      refine ⟨?_, fun z hz => hall z (Or.inr hz)⟩
      cases hm : memNat x ys with
      | false => rfl
      | true => exact absurd ((memNat_iff_mem x ys).mp hm) (hall x (Or.inl rfl))

/-- Remove all elements present in `removed` from `xs`. -/
def removeAll (xs removed : List Nat) : List Nat :=
  xs.filter (fun x => !memNat x removed)

theorem mem_removeAll_iff (xs removed : List Nat) (x : Nat) :
    x ∈ removeAll xs removed ↔ x ∈ xs ∧ x ∉ removed := by
  induction xs with
  | nil =>
    simp only [removeAll, List.filter_nil, List.not_mem_nil, false_and]
  | cons y rest ih =>
    unfold removeAll
    rw [List.filter_cons]
    by_cases hy : (!memNat y removed) = true
    · rw [ite_eq_left hy, List.mem_cons, List.mem_cons]
      have hyNot : y ∉ removed := by
        intro hmem
        have ht := (memNat_iff_mem y removed).mpr hmem
        rw [ht] at hy
        cases hy
      rw [show rest.filter (fun z => !memNat z removed) = removeAll rest removed from rfl, ih]
      constructor
      · intro h
        cases h with
        | inl heq => subst heq; exact ⟨Or.inl rfl, hyNot⟩
        | inr htail => exact ⟨Or.inr htail.1, htail.2⟩
      · rintro ⟨hor, hnot⟩
        cases hor with
        | inl heq => exact Or.inl heq
        | inr htail => exact Or.inr ⟨htail, hnot⟩
    · rw [ite_eq_right hy, List.mem_cons]
      have hyIn : y ∈ removed := by
        cases hm : memNat y removed with
        | true => exact (memNat_iff_mem y removed).mp hm
        | false =>
          have : (!memNat y removed) = true := by rw [hm]; rfl
          exact absurd this hy
      rw [show rest.filter (fun z => !memNat z removed) = removeAll rest removed from rfl, ih]
      constructor
      · rintro ⟨hmem, hnot⟩
        exact ⟨Or.inr hmem, hnot⟩
      · rintro ⟨hor, hnot⟩
        cases hor with
        | inl heq => subst heq; exact absurd hyIn hnot
        | inr htail => exact ⟨htail, hnot⟩

private theorem nodup_filter_bool {α : Type} (p : α → Bool) (xs : List α)
    (hnodup : xs.Nodup) :
    (xs.filter p).Nodup := by
  induction xs with
  | nil => exact List.nodup_nil
  | cons x rest ih =>
    obtain ⟨hx, hrest⟩ := List.nodup_cons.mp hnodup
    rw [List.filter_cons]
    by_cases hp : p x = true
    · rw [ite_eq_left hp]
      refine List.nodup_cons.mpr ⟨?_, ih hrest⟩
      intro hmem
      exact hx (List.mem_filter.mp hmem).1
    · rw [ite_eq_right hp]
      exact ih hrest

private theorem filter_ne_of_not_mem (xs : List Nat) (r : Nat) (hnot : r ∉ xs) :
    xs.filter (fun z => !(z == r)) = xs := by
  induction xs with
  | nil => rfl
  | cons y ys ih =>
    have hne : y ≠ r := fun h => hnot (h ▸ List.mem_cons_self)
    have hny : r ∉ ys := fun h => hnot (List.mem_cons_of_mem y h)
    rw [List.filter_cons]
    have hcond : (!(y == r)) = true := by
      rw [beq_false_of_ne hne]
      rfl
    rw [ite_eq_left hcond]
    exact congrArg (List.cons y) (ih hny)

private theorem length_filter_ne_of_mem_nodup (xs : List Nat) (r : Nat)
    (hnodup : xs.Nodup) (hmem : r ∈ xs) :
    (xs.filter (fun x => !(x == r))).length + 1 = xs.length := by
  induction xs with
  | nil => cases hmem
  | cons x rest ih =>
    obtain ⟨hx, hrest⟩ := List.nodup_cons.mp hnodup
    rw [List.filter_cons]
    cases List.mem_cons.mp hmem with
    | inl heq =>
      subst heq
      have hcond : (!(r == r)) = false := by
        rw [beq_self_eq_true]
        rfl
      rw [hcond]
      simp only [Bool.false_eq_true, ite_false, List.length_cons]
      rw [filter_ne_of_not_mem rest r hx]
    | inr htail =>
      have hne : x ≠ r := fun h => hx (h ▸ htail)
      have hcond : (!(x == r)) = true := by
        rw [beq_false_of_ne hne]
        rfl
      rw [ite_eq_left hcond, List.length_cons, List.length_cons]
      have h := ih hrest htail
      omega

private theorem removeAll_cons_eq (xs : List Nat) (r : Nat) (rest : List Nat) :
    removeAll xs (r :: rest) = (removeAll xs rest).filter (fun x => !(x == r)) := by
  induction xs with
  | nil => rfl
  | cons x xs ih =>
    unfold removeAll at ih ⊢
    rw [List.filter_cons, List.filter_cons]
    by_cases hmem : memNat x rest = true
    · have h1 : (!(memNat x (r :: rest))) = false := by
        simp only [memNat, hmem, Bool.or_true, Bool.not_true]
      have h2 : (!(memNat x rest)) = false := by
        rw [hmem]; rfl
      rw [h1, h2]
      simp only [Bool.false_eq_true, ite_false]
      exact ih
    · have hmf : memNat x rest = false := Bool.eq_false_iff.mpr hmem
      have h2 : (!(memNat x rest)) = true := by rw [hmf]; rfl
      rw [ite_eq_left h2, List.filter_cons]
      by_cases hxr : (x == r) = true
      · have h1 : (!(memNat x (r :: rest))) = false := by
          simp only [memNat, hxr, Bool.true_or, Bool.not_true]
        have h3 : (!(x == r)) = false := by rw [hxr]; rfl
        rw [h1, h3]
        simp only [Bool.false_eq_true, ite_false]
        exact ih
      · have hxrf : (x == r) = false := Bool.eq_false_iff.mpr hxr
        have h1 : (!(memNat x (r :: rest))) = true := by
          simp only [memNat, hxrf, hmf, Bool.false_or, Bool.not_false]
        have h3 : (!(x == r)) = true := by rw [hxrf]; rfl
        rw [ite_eq_left h1, ite_eq_left h3]
        exact congrArg (List.cons x) ih

private theorem removeAll_nil (xs : List Nat) : removeAll xs [] = xs := by
  induction xs with
  | nil => rfl
  | cons y ys ih =>
    unfold removeAll at ih ⊢
    rw [List.filter_cons]
    have ht : (!memNat y []) = true := rfl
    rw [ite_eq_left ht]
    exact congrArg (List.cons y) ih

private theorem length_removeAll_of_nodup_subset (xs rs : List Nat)
    (hxs : xs.Nodup) (hrs : rs.Nodup) (hsub : ∀ r ∈ rs, r ∈ xs) :
    (removeAll xs rs).length + rs.length = xs.length := by
  induction rs with
  | nil =>
    rw [removeAll_nil, List.length_nil, Nat.add_zero]
  | cons r rest ih =>
    obtain ⟨hrNot, hrestNodup⟩ := List.nodup_cons.mp hrs
    have hrIn : r ∈ xs := hsub r List.mem_cons_self
    have hrestSub : ∀ z ∈ rest, z ∈ xs := fun z hz => hsub z (List.mem_cons_of_mem r hz)
    have hremLen := ih hrestNodup hrestSub
    have hrInRem : r ∈ removeAll xs rest := (mem_removeAll_iff xs rest r).mpr ⟨hrIn, hrNot⟩
    have hremNodup : (removeAll xs rest).Nodup := nodup_filter_bool _ xs hxs
    rw [removeAll_cons_eq, List.length_cons]
    have hstep := length_filter_ne_of_mem_nodup (removeAll xs rest) r hremNodup hrInRem
    omega

/-! ## 1. Multi-component `HetJob` atomic all-or-nothing placement -/

/-- One component of a heterogeneous job listing `(nodeId, demand)` allocations. -/
structure HetComponent where
  compId : Nat
  allocs : List (Nat × Nat)
  deriving DecidableEq, Repr

/-- Node IDs requested by one component. -/
def compNodes (c : HetComponent) : List Nat :=
  c.allocs.map Prod.fst

/-- Flat concatenation of all node IDs across components. -/
def allCompNodes : List HetComponent → List Nat
  | [] => []
  | c :: rest => compNodes c ++ allCompNodes rest

/-- Aggregate demand of one allocation list on node `n`. -/
def demandOnNode (allocs : List (Nat × Nat)) (n : Nat) : Nat :=
  allocs.foldr (fun p acc => if p.1 == n then p.2 + acc else acc) 0

/-- Aggregate demand of a heterogeneous job on node `n`. -/
def hetDemandOnNode (cs : List HetComponent) (n : Nat) : Nat :=
  cs.foldr (fun c acc => demandOnNode c.allocs n + acc) 0

/-- Check pairwise node disjointness across all components. -/
def compsDisjointBool : List HetComponent → Bool
  | [] => true
  | c :: rest => listDisjointBool (compNodes c) (allCompNodes rest) && compsDisjointBool rest

/-- Check whether node `n` appears in the free-capacity association list. -/
def hasNode (cap : List (Nat × Nat)) (n : Nat) : Bool :=
  match cap with
  | [] => false
  | p :: rest => (p.1 == n) || hasNode rest n

/-- Check that every node in `cap` has sufficient free capacity and every requested node exists. -/
def fitsAllNodes (cap : List (Nat × Nat)) (cs : List HetComponent) : Bool :=
  cap.all (fun p => decide (hetDemandOnNode cs p.1 ≤ p.2)) &&
    (allCompNodes cs).all (fun n => hasNode cap n)

/-- Subtract aggregate heterogeneous-job demand from every entry of `cap`. -/
def applyDemand (cap : List (Nat × Nat)) (cs : List HetComponent) : List (Nat × Nat) :=
  cap.map (fun p => (p.1, p.2 - hetDemandOnNode cs p.1))

/-- Sum of capacities across all node entries. -/
def totalCap (cap : List (Nat × Nat)) : Nat :=
  cap.foldr (fun p acc => p.2 + acc) 0

/-- Sum of `hetDemandOnNode cs n` over all entries in `cap`. -/
def sumHetDemand (cap : List (Nat × Nat)) (cs : List HetComponent) : Nat :=
  cap.foldr (fun p acc => hetDemandOnNode cs p.1 + acc) 0

/-- Atomic placement returning either updated capacities and committed components or `none`. -/
def placeHetJob (cap : List (Nat × Nat)) (cs : List HetComponent) :
    Option (List (Nat × Nat) × List HetComponent) :=
  if !cs.isEmpty && compsDisjointBool cs && fitsAllNodes cap cs then
    some (applyDemand cap cs, cs)
  else
    none

/-- Transactional wrapper leaving `cap` 100% unchanged on failure. -/
def placeHetJobAtomic (cap : List (Nat × Nat)) (cs : List HetComponent) :
    List (Nat × Nat) × Bool :=
  match placeHetJob cap cs with
  | some (cap', _) => (cap', true)
  | none => (cap, false)

private theorem mem_allCompNodes_iff (cs : List HetComponent) (n : Nat) :
    n ∈ allCompNodes cs ↔ ∃ c ∈ cs, n ∈ compNodes c := by
  induction cs with
  | nil =>
    simp only [allCompNodes, List.not_mem_nil, false_and, exists_false]
  | cons c rest ih =>
    simp only [allCompNodes, List.mem_append, ih, List.mem_cons]
    constructor
    · intro h
      cases h with
      | inl hc => exact ⟨c, Or.inl rfl, hc⟩
      | inr hr =>
        obtain ⟨c', hc', hn⟩ := hr
        exact ⟨c', Or.inr hc', hn⟩
    · rintro ⟨c', hor, hn⟩
      cases hor with
      | inl heq => subst heq; exact Or.inl hn
      | inr htail => exact Or.inr ⟨c', htail, hn⟩

private theorem mem_of_getElem? {α : Type} (xs : List α) (k : Nat) (x : α)
    (hx : xs[k]? = some x) : x ∈ xs := by
  induction xs generalizing k with
  | nil => simp at hx
  | cons a rest ih =>
    cases k with
    | zero =>
      have ha : a = x := Option.some.inj hx
      subst ha
      exact List.mem_cons_self
    | succ k' => exact List.mem_cons_of_mem a (ih k' hx)

private theorem mem_of_all_eq_true {α : Type} (p : α → Bool) (xs : List α)
    (hall : xs.all p = true) (x : α) (hx : x ∈ xs) : p x = true := by
  induction xs with
  | nil => cases hx
  | cons y ys ih =>
    simp only [List.all_cons, Bool.and_eq_true] at hall
    cases List.mem_cons.mp hx with
    | inl heq => subst heq; exact hall.1
    | inr htail => exact ih hall.2 htail

private theorem compsDisjoint_getElem?_spec (cs : List HetComponent)
    (hdisj : compsDisjointBool cs = true)
    (i j : Nat) (c1 c2 : HetComponent)
    (hlt : i < j) (h1 : cs[i]? = some c1) (h2 : cs[j]? = some c2) :
    ∀ n, n ∈ compNodes c1 → n ∉ compNodes c2 := by
  induction cs generalizing i j with
  | nil => simp at h1
  | cons c rest ih =>
    simp only [compsDisjointBool, Bool.and_eq_true] at hdisj
    cases i with
    | zero =>
      cases j with
      | zero => omega
      | succ j' =>
        have hc1 : c = c1 := Option.some.inj h1
        subst hc1
        have hc2Mem : c2 ∈ rest := mem_of_getElem? rest j' c2 h2
        intro n hn1 hn2
        have hnAll : n ∈ allCompNodes rest := (mem_allCompNodes_iff rest n).mpr ⟨c2, hc2Mem, hn2⟩
        exact (listDisjointBool_iff (compNodes c) (allCompNodes rest)).mp hdisj.1 n hn1 hnAll
    | succ i' =>
      cases j with
      | zero => omega
      | succ j' =>
        exact ih hdisj.2 i' j' (by omega) h1 h2

private theorem all_cap_fits_of_fitsAllNodes (cap : List (Nat × Nat)) (cs : List HetComponent)
    (hfits : fitsAllNodes cap cs = true) (p : Nat × Nat) (hmem : p ∈ cap) :
    hetDemandOnNode cs p.1 ≤ p.2 := by
  simp only [fitsAllNodes, Bool.and_eq_true] at hfits
  have h := mem_of_all_eq_true (fun q => decide (hetDemandOnNode cs q.1 ≤ q.2)) cap hfits.1 p hmem
  exact of_decide_eq_true h

private theorem hasNode_iff_exists_mem (cap : List (Nat × Nat)) (n : Nat) :
    hasNode cap n = true ↔ ∃ p ∈ cap, p.1 = n := by
  induction cap with
  | nil =>
    simp only [hasNode, Bool.false_eq_true, List.not_mem_nil, false_and, exists_false]
  | cons p rest ih =>
    simp only [hasNode, Bool.or_eq_true, beq_iff_eq, ih, List.mem_cons]
    constructor
    · intro h
      cases h with
      | inl hp => exact ⟨p, Or.inl rfl, hp⟩
      | inr hr =>
        obtain ⟨q, hq, hqn⟩ := hr
        exact ⟨q, Or.inr hq, hqn⟩
    · rintro ⟨q, hor, hqn⟩
      cases hor with
      | inl heq => subst heq; exact Or.inl hqn
      | inr htail => exact Or.inr ⟨q, htail, hqn⟩

private theorem totalCap_applyDemand_add (cap : List (Nat × Nat)) (cs : List HetComponent)
    (hfits : ∀ p ∈ cap, hetDemandOnNode cs p.1 ≤ p.2) :
    totalCap (applyDemand cap cs) + sumHetDemand cap cs = totalCap cap := by
  induction cap with
  | nil => rfl
  | cons p rest ih =>
    have hp : hetDemandOnNode cs p.1 ≤ p.2 := hfits p List.mem_cons_self
    have hrest : ∀ q ∈ rest, hetDemandOnNode cs q.1 ≤ q.2 :=
      fun q hq => hfits q (List.mem_cons_of_mem p hq)
    have hih := ih hrest
    unfold totalCap sumHetDemand applyDemand at hih
    simp only [applyDemand, List.map_cons, totalCap, sumHetDemand, List.foldr_cons]
    omega

/-- Any accepted `HetJob` placement assigns pairwise-disjoint node sets across distinct positions. -/
theorem hetjob_component_disjointness (cap cap' : List (Nat × Nat))
    (cs placed : List HetComponent)
    (hok : placeHetJob cap cs = some (cap', placed)) :
    placed = cs ∧
      compsDisjointBool cs = true ∧
      ∀ (i j : Nat) (c1 c2 : HetComponent), i ≠ j → cs[i]? = some c1 → cs[j]? = some c2 →
        ∀ n, n ∈ compNodes c1 → n ∉ compNodes c2 := by
  unfold placeHetJob at hok
  by_cases hcond : (!cs.isEmpty && compsDisjointBool cs && fitsAllNodes cap cs) = true
  · rw [ite_eq_left hcond] at hok
    have hplaced : placed = cs := (congrArg Prod.snd (Option.some.inj hok)).symm
    simp only [Bool.and_eq_true] at hcond
    have hdisj : compsDisjointBool cs = true := hcond.1.2
    refine ⟨hplaced, hdisj, ?_⟩
    intro i j c1 c2 hne h1 h2 n hn1 hn2
    by_cases hlt : i < j
    · exact compsDisjoint_getElem?_spec cs hdisj i j c1 c2 hlt h1 h2 n hn1 hn2
    · exact compsDisjoint_getElem?_spec cs hdisj j i c2 c1 (by omega) h2 h1 n hn2 hn1
  · rw [ite_eq_right hcond] at hok
    cases hok

/-- Per-node capacity conservation on every entry of an accepted `HetJob` placement. -/
theorem hetjob_capacity_conservation_per_node (cap cap' : List (Nat × Nat))
    (cs placed : List HetComponent)
    (hok : placeHetJob cap cs = some (cap', placed))
    (n avail : Nat) (hmem : (n, avail) ∈ cap) :
    hetDemandOnNode cs n ≤ avail ∧
      (n, avail - hetDemandOnNode cs n) ∈ cap' ∧
      (avail - hetDemandOnNode cs n) + hetDemandOnNode cs n = avail := by
  unfold placeHetJob at hok
  by_cases hcond : (!cs.isEmpty && compsDisjointBool cs && fitsAllNodes cap cs) = true
  · rw [ite_eq_left hcond] at hok
    have hcapEq : cap' = applyDemand cap cs := (congrArg Prod.fst (Option.some.inj hok)).symm
    simp only [Bool.and_eq_true] at hcond
    have hle := all_cap_fits_of_fitsAllNodes cap cs hcond.2 (n, avail) hmem
    dsimp only at hle
    refine ⟨hle, ?_, by omega⟩
    rw [hcapEq]
    unfold applyDemand
    exact List.mem_map.mpr ⟨(n, avail), hmem, rfl⟩
  · rw [ite_eq_right hcond] at hok
    cases hok

/-- Aggregate capacity conservation across the entire cluster for an accepted `HetJob`. -/
theorem hetjob_capacity_conservation_total (cap cap' : List (Nat × Nat))
    (cs placed : List HetComponent)
    (hok : placeHetJob cap cs = some (cap', placed)) :
    totalCap cap' + sumHetDemand cap cs = totalCap cap := by
  unfold placeHetJob at hok
  by_cases hcond : (!cs.isEmpty && compsDisjointBool cs && fitsAllNodes cap cs) = true
  · rw [ite_eq_left hcond] at hok
    have hcapEq : cap' = applyDemand cap cs := (congrArg Prod.fst (Option.some.inj hok)).symm
    simp only [Bool.and_eq_true] at hcond
    rw [hcapEq]
    exact totalCap_applyDemand_add cap cs (all_cap_fits_of_fitsAllNodes cap cs hcond.2)
  · rw [ite_eq_right hcond] at hok
    cases hok

/-- Failed `HetJob` placement rolls back atomically with zero partial hold. -/
theorem hetjob_failure_zero_partial_hold (cap : List (Nat × Nat)) (cs : List HetComponent)
    (hfail : placeHetJob cap cs = none) :
    placeHetJobAtomic cap cs = (cap, false) := by
  unfold placeHetJobAtomic
  rw [hfail]

/-- An empty heterogeneous job is always rejected. -/
theorem hetjob_empty_rejected (cap : List (Nat × Nat)) :
    placeHetJob cap [] = none := by
  unfold placeHetJob
  rfl

/-- Insufficient capacity on any node rejects the entire heterogeneous job atomically. -/
theorem hetjob_insufficient_node_rejected (cap : List (Nat × Nat)) (cs : List HetComponent)
    (n avail : Nat) (hmem : (n, avail) ∈ cap) (hover : avail < hetDemandOnNode cs n) :
    placeHetJob cap cs = none := by
  unfold placeHetJob
  have hbad : ¬ ((!cs.isEmpty && compsDisjointBool cs && fitsAllNodes cap cs) = true) := by
    intro hcond
    simp only [Bool.and_eq_true] at hcond
    have hle := all_cap_fits_of_fitsAllNodes cap cs hcond.2 (n, avail) hmem
    dsimp only at hle
    omega
  rw [ite_eq_right hbad]

/-- Requesting an unknown node rejects the entire heterogeneous job atomically. -/
theorem hetjob_unknown_node_rejected (cap : List (Nat × Nat)) (cs : List HetComponent)
    (n : Nat) (hreq : n ∈ allCompNodes cs) (hmissing : ∀ p ∈ cap, p.1 ≠ n) :
    placeHetJob cap cs = none := by
  unfold placeHetJob
  have hbad : ¬ ((!cs.isEmpty && compsDisjointBool cs && fitsAllNodes cap cs) = true) := by
    intro hcond
    simp only [Bool.and_eq_true] at hcond
    have hall := hcond.2
    simp only [fitsAllNodes, Bool.and_eq_true] at hall
    have hex : hasNode cap n = true := mem_of_all_eq_true (fun x => hasNode cap x) (allCompNodes cs) hall.2 n hreq
    obtain ⟨p, hp, hpn⟩ := (hasNode_iff_exists_mem cap n).mp hex
    exact hmissing p hp hpn
  rw [ite_eq_right hbad]

/-! ## 2. Live running-job `NumNodes` shrink and unauthorized-grow refusal -/

/-- Node ownership snapshot for a running job participating in live resize. -/
structure ResizeState where
  totalNodes : Nat
  heldNodes : List Nat
  freeNodes : List Nat
  deriving DecidableEq, Repr

/-- Well-formedness: disjoint, duplicate-free `heldNodes` and `freeNodes` summing to `totalNodes`. -/
structure ResizeState.wf (st : ResizeState) : Prop where
  heldNodup : st.heldNodes.Nodup
  freeNodup : st.freeNodes.Nodup
  disjoint : ∀ n, n ∈ st.heldNodes → n ∉ st.freeNodes
  conserved : st.heldNodes.length + st.freeNodes.length = st.totalNodes

/-- Shrink a running job by releasing a non-empty strict subset of its held nodes. -/
def resizeJobShrink (st : ResizeState) (released : List Nat) : Option ResizeState :=
  if !released.isEmpty && nodupBool released && subsetBool released st.heldNodes &&
      decide (released.length < st.heldNodes.length) then
    some { totalNodes := st.totalNodes
           heldNodes := removeAll st.heldNodes released
           freeNodes := released ++ st.freeNodes }
  else
    none

/-- Attempt to grow a running job; refused unless explicitly authorized. -/
def resizeJobGrow (st : ResizeState) (extra : List Nat) (authorized : Bool) :
    Option ResizeState :=
  if authorized && !extra.isEmpty && nodupBool extra && subsetBool extra st.freeNodes then
    some { totalNodes := st.totalNodes
           heldNodes := extra ++ st.heldNodes
           freeNodes := removeAll st.freeNodes extra }
  else
    none

private theorem nodup_append_disjoint (xs ys : List Nat)
    (hx : xs.Nodup) (hy : ys.Nodup) (hdisj : ∀ n, n ∈ xs → n ∉ ys) :
    (xs ++ ys).Nodup := by
  induction xs with
  | nil => exact hy
  | cons a rest ih =>
    obtain ⟨ha, hrest⟩ := List.nodup_cons.mp hx
    simp only [List.cons_append]
    refine List.nodup_cons.mpr ⟨?_, ih hrest (fun n hn => hdisj n (List.mem_cons_of_mem a hn))⟩
    intro hmem
    cases List.mem_append.mp hmem with
    | inl h => exact ha h
    | inr h => exact hdisj a List.mem_cons_self h

private theorem resizeJobShrink_inv (st st' : ResizeState) (released : List Nat)
    (hok : resizeJobShrink st released = some st') :
    !released.isEmpty = true ∧
      released.Nodup ∧
      (∀ r ∈ released, r ∈ st.heldNodes) ∧
      released.length < st.heldNodes.length ∧
      st' = { totalNodes := st.totalNodes
              heldNodes := removeAll st.heldNodes released
              freeNodes := released ++ st.freeNodes } := by
  unfold resizeJobShrink at hok
  by_cases hcond :
      (!released.isEmpty && nodupBool released && subsetBool released st.heldNodes &&
        decide (released.length < st.heldNodes.length)) = true
  · rw [ite_eq_left hcond] at hok
    have heq := (Option.some.inj hok).symm
    simp only [Bool.and_eq_true, decide_eq_true_eq] at hcond
    exact ⟨hcond.1.1.1,
      (nodupBool_iff_nodup released).mp hcond.1.1.2,
      (subsetBool_iff_subset released st.heldNodes).mp hcond.1.2,
      hcond.2, heq⟩
  · rw [ite_eq_right hcond] at hok
    cases hok

/-- Live shrink conserves total allocated plus free nodes identically. -/
theorem resize_shrink_capacity_conservation (st st' : ResizeState) (released : List Nat)
    (hwf : st.wf) (hok : resizeJobShrink st released = some st') :
    st'.heldNodes.length + st'.freeNodes.length = st.heldNodes.length + st.freeNodes.length := by
  obtain ⟨_, hrelNodup, hrelSub, _, heq⟩ := resizeJobShrink_inv st st' released hok
  subst heq
  dsimp only
  rw [List.length_append]
  have hrem := length_removeAll_of_nodup_subset st.heldNodes released hwf.heldNodup hrelNodup hrelSub
  omega

/-- Live shrink never oversubscribes `totalNodes`. -/
theorem resize_shrink_no_oversubscription (st st' : ResizeState) (released : List Nat)
    (hwf : st.wf) (hok : resizeJobShrink st released = some st') :
    st'.heldNodes.length ≤ st.totalNodes ∧
      st'.freeNodes.length ≤ st.totalNodes ∧
      st'.heldNodes.length + st'.freeNodes.length = st.totalNodes := by
  have hcons := resize_shrink_capacity_conservation st st' released hwf hok
  have htot := hwf.conserved
  omega

/-- Live shrink preserves non-empty remaining allocation (`heldNodes.length ≥ 1`). -/
theorem resize_shrink_preserves_nonempty_held (st st' : ResizeState) (released : List Nat)
    (hwf : st.wf) (hok : resizeJobShrink st released = some st') :
    1 ≤ st'.heldNodes.length := by
  obtain ⟨_, hrelNodup, hrelSub, hlt, heq⟩ := resizeJobShrink_inv st st' released hok
  subst heq
  dsimp only
  have hrem := length_removeAll_of_nodup_subset st.heldNodes released hwf.heldNodup hrelNodup hrelSub
  omega

/-- Live shrink preserves `ResizeState.wf` (duplicate-free, disjoint, conserved). -/
theorem resize_shrink_preserves_disjoint_nodup (st st' : ResizeState) (released : List Nat)
    (hwf : st.wf) (hok : resizeJobShrink st released = some st') :
    st'.wf := by
  obtain ⟨_, hrelNodup, hrelSub, _, heq⟩ := resizeJobShrink_inv st st' released hok
  have hcons := resize_shrink_capacity_conservation st st' released hwf hok
  subst heq
  refine ⟨nodup_filter_bool _ st.heldNodes hwf.heldNodup, ?_, ?_, ?_⟩
  · exact nodup_append_disjoint released st.freeNodes hrelNodup hwf.freeNodup
      (fun n hn => hwf.disjoint n (hrelSub n hn))
  · intro n hnHeld hnFree
    obtain ⟨hnWas, hnNotRel⟩ := (mem_removeAll_iff st.heldNodes released n).mp hnHeld
    cases List.mem_append.mp hnFree with
    | inl hrel => exact hnNotRel hrel
    | inr hfree => exact hwf.disjoint n hnWas hfree
  · dsimp only at hcons ⊢
    rw [hcons, hwf.conserved]

/-- Every released node moves from `heldNodes` into `freeNodes`. -/
theorem resize_shrink_releases_exact (st st' : ResizeState) (released : List Nat)
    (hok : resizeJobShrink st released = some st') (r : Nat) (hr : r ∈ released) :
    r ∈ st'.freeNodes ∧ r ∉ st'.heldNodes := by
  obtain ⟨_, _, _, _, heq⟩ := resizeJobShrink_inv st st' released hok
  subst heq
  refine ⟨List.mem_append.mpr (Or.inl hr), ?_⟩
  intro hheld
  exact ((mem_removeAll_iff st.heldNodes released r).mp hheld).2 hr

/-- Shrinking by an empty node list is rejected. -/
theorem resize_shrink_empty_rejected (st : ResizeState) :
    resizeJobShrink st [] = none := by
  unfold resizeJobShrink
  rfl

/-- Shrinking a job down to zero held nodes is rejected. -/
theorem resize_shrink_all_rejected (st : ResizeState) (released : List Nat)
    (hall : st.heldNodes.length ≤ released.length) :
    resizeJobShrink st released = none := by
  unfold resizeJobShrink
  have hbad :
      ¬ ((!released.isEmpty && nodupBool released && subsetBool released st.heldNodes &&
          decide (released.length < st.heldNodes.length)) = true) := by
    intro h
    simp only [Bool.and_eq_true, decide_eq_true_eq] at h
    omega
  rw [ite_eq_right hbad]

/-- Releasing a node not held by the job is rejected. -/
theorem resize_shrink_unheld_rejected (st : ResizeState) (released : List Nat)
    (r : Nat) (hr : r ∈ released) (hunheld : r ∉ st.heldNodes) :
    resizeJobShrink st released = none := by
  unfold resizeJobShrink
  have hbad :
      ¬ ((!released.isEmpty && nodupBool released && subsetBool released st.heldNodes &&
          decide (released.length < st.heldNodes.length)) = true) := by
    intro h
    simp only [Bool.and_eq_true] at h
    exact hunheld ((subsetBool_iff_subset released st.heldNodes).mp h.1.2 r hr)
  rw [ite_eq_right hbad]

/-- A waiting job becomes eligible immediately once shrink frees enough nodes. -/
theorem resize_shrink_enables_waiting_job (st st' : ResizeState) (released : List Nat)
    (waitDemand : Nat) (hok : resizeJobShrink st released = some st')
    (henough : waitDemand ≤ released.length + st.freeNodes.length) :
    waitDemand ≤ st'.freeNodes.length := by
  obtain ⟨_, _, _, _, heq⟩ := resizeJobShrink_inv st st' released hok
  subst heq
  dsimp only
  rw [List.length_append]
  exact henough

/-- Growing a running allocation without authorization is always refused. -/
theorem resize_grow_unauthorized_rejected (st : ResizeState) (extra : List Nat) :
    resizeJobGrow st extra false = none := by
  unfold resizeJobGrow
  rfl

/-! ## 3. `CoreCnt=` partial-node core reservation, `Accounts=` ACL, and fallback list -/

/-- Reservation `Accounts=` allow/deny ACL (`denyList` takes precedence over `allowList`). -/
structure AccountAcl where
  allowList : List Nat
  denyList : List Nat
  deriving DecidableEq, Repr

/-- Check whether `acct` is permitted under `acl`. -/
def aclPermits (acl : AccountAcl) (acct : Nat) : Bool :=
  if memNat acct acl.denyList then false
  else if acl.allowList.isEmpty then true
  else memNat acct acl.allowList

/-- Partial-node core reservation record (`CoreCnt=`). -/
structure Reservation where
  resvId : Nat
  active : Bool
  nodeCores : Nat
  reservedCores : Nat
  usedCores : Nat
  unreservedUsedCores : Nat
  acl : AccountAcl
  deriving DecidableEq, Repr

/-- Unallocated cores remaining inside reservation `r`. -/
def Reservation.freeCores (r : Reservation) : Nat :=
  r.reservedCores - r.usedCores

/-- Core-count conservation invariant for a partial-node reservation. -/
def Reservation.wf (r : Reservation) : Prop :=
  r.usedCores ≤ r.reservedCores ∧ r.reservedCores + r.unreservedUsedCores ≤ r.nodeCores

/-- Eligibility check for placing a job requesting `needCores` under `acct` on `r`. -/
def resvEligible (acct needCores : Nat) (r : Reservation) : Bool :=
  r.active &&
    aclPermits r.acl acct &&
    decide (needCores ≤ r.freeCores) &&
    decide (r.usedCores ≤ r.reservedCores) &&
    decide (r.reservedCores + r.unreservedUsedCores ≤ r.nodeCores)

/-- Deterministic `--reservation=r1,r2,...` selector picking the first eligible reservation. -/
def selectFirstEligibleResv (acct needCores : Nat) : List Reservation → Option Reservation
  | [] => none
  | r :: rest =>
    if resvEligible acct needCores r then some r
    else selectFirstEligibleResv acct needCores rest

/-- Admit a job onto `r` if eligible, charging `needCores` inside `reservedCores`. -/
def admitOnResv (r : Reservation) (acct needCores : Nat) : Option Reservation :=
  if resvEligible acct needCores r then
    some { r with usedCores := r.usedCores + needCores }
  else
    none

/-- Explicit deny (`-acct`) always overrides allow (`+acct`). -/
theorem acl_deny_overrides_allow (acl : AccountAcl) (acct : Nat)
    (hdeny : acct ∈ acl.denyList) :
    aclPermits acl acct = false := by
  unfold aclPermits
  rw [ite_eq_left ((memNat_iff_mem acct acl.denyList).mpr hdeny)]

/-- An empty `allowList` permits every account not in `denyList`. -/
theorem acl_allow_empty_permits_non_denied (acl : AccountAcl) (acct : Nat)
    (hempty : acl.allowList = []) (hnotDeny : acct ∉ acl.denyList) :
    aclPermits acl acct = true := by
  unfold aclPermits
  have hd : ¬ (memNat acct acl.denyList = true) :=
    fun h => hnotDeny ((memNat_iff_mem acct acl.denyList).mp h)
  rw [ite_eq_right hd, hempty]
  rfl

/-- A non-empty `allowList` requires explicit membership and absence from `denyList`. -/
theorem acl_allow_nonempty_requires_mem (acl : AccountAcl) (acct : Nat)
    (hne : acl.allowList ≠ []) (hok : aclPermits acl acct = true) :
    acct ∈ acl.allowList ∧ acct ∉ acl.denyList := by
  unfold aclPermits at hok
  by_cases hd : memNat acct acl.denyList = true
  · rw [ite_eq_left hd] at hok
    cases hok
  · rw [ite_eq_right hd] at hok
    have hnotEmpty : ¬ (acl.allowList.isEmpty = true) := by
      cases hl : acl.allowList with
      | nil => exact absurd hl hne
      | cons _ _ => intro hc; cases hc
    rw [ite_eq_right hnotEmpty] at hok
    refine ⟨(memNat_iff_mem acct acl.allowList).mp hok, ?_⟩
    intro hmem
    exact hd ((memNat_iff_mem acct acl.denyList).mpr hmem)

/-- Any reservation chosen by `selectFirstEligibleResv` is active, ACL-permitted, fits
`needCores`, and satisfies `Reservation.wf`. -/
theorem select_first_eligible_sound (acct needCores : Nat)
    (rs : List Reservation) (r : Reservation)
    (hsel : selectFirstEligibleResv acct needCores rs = some r) :
    r ∈ rs ∧
      r.active = true ∧
      aclPermits r.acl acct = true ∧
      needCores ≤ r.freeCores ∧
      r.wf := by
  induction rs with
  | nil => simp [selectFirstEligibleResv] at hsel
  | cons head rest ih =>
    unfold selectFirstEligibleResv at hsel
    by_cases hel : resvEligible acct needCores head = true
    · rw [ite_eq_left hel] at hsel
      have heq := Option.some.inj hsel
      subst heq
      simp only [resvEligible, Bool.and_eq_true, decide_eq_true_eq] at hel
      exact ⟨List.mem_cons_self, hel.1.1.1.1, hel.1.1.1.2, hel.1.1.2, ⟨hel.1.2, hel.2⟩⟩
    · rw [ite_eq_right hel] at hsel
      obtain ⟨hmem, hact, hacl, hfit, hwf⟩ := ih hsel
      exact ⟨List.mem_cons_of_mem head hmem, hact, hacl, hfit, hwf⟩

/-- When `r1` is ineligible (expired, unauthorized, or full), selection falls back deterministically. -/
theorem select_first_eligible_fallback (acct needCores : Nat)
    (r1 : Reservation) (rest : List Reservation)
    (hinelig : resvEligible acct needCores r1 = false) :
    selectFirstEligibleResv acct needCores (r1 :: rest) =
      selectFirstEligibleResv acct needCores rest := by
  change (if resvEligible acct needCores r1 = true then some r1
    else selectFirstEligibleResv acct needCores rest) =
    selectFirstEligibleResv acct needCores rest
  rw [hinelig]
  simp only [Bool.false_eq_true, ite_false]

/-- When `r1` is eligible, it is always preferred over later fallback entries. -/
theorem select_first_eligible_deterministic_first (acct needCores : Nat)
    (r1 : Reservation) (rest : List Reservation)
    (helig : resvEligible acct needCores r1 = true) :
    selectFirstEligibleResv acct needCores (r1 :: rest) = some r1 := by
  unfold selectFirstEligibleResv
  rw [ite_eq_left helig]

/-- `selectFirstEligibleResv` returns `none` iff no reservation in the list is eligible. -/
theorem select_first_eligible_none_iff (acct needCores : Nat) (rs : List Reservation) :
    selectFirstEligibleResv acct needCores rs = none ↔
      ∀ r ∈ rs, resvEligible acct needCores r = false := by
  induction rs with
  | nil =>
    simp only [selectFirstEligibleResv, List.not_mem_nil, false_implies, implies_true]
  | cons r rest ih =>
    unfold selectFirstEligibleResv
    by_cases hel : resvEligible acct needCores r = true
    · rw [ite_eq_left hel]
      constructor
      · intro h; cases h
      · intro hall
        have hf := hall r List.mem_cons_self
        rw [hel] at hf
        cases hf
    · have hrf : resvEligible acct needCores r = false := Bool.eq_false_iff.mpr hel
      rw [ite_eq_right hel, ih]
      constructor
      · intro hrest x hx
        cases List.mem_cons.mp hx with
        | inl heq => subst heq; exact hrf
        | inr htail => exact hrest x htail
      · intro hall x hx
        exact hall x (List.mem_cons_of_mem r hx)

/-- Admitting a job onto an eligible reservation preserves core bounds without oversubscription. -/
theorem admit_on_resv_preserves_wf (r r' : Reservation) (acct needCores : Nat)
    (hadm : admitOnResv r acct needCores = some r') :
    r'.wf ∧ r'.usedCores + r'.unreservedUsedCores ≤ r'.nodeCores := by
  unfold admitOnResv at hadm
  by_cases hel : resvEligible acct needCores r = true
  · rw [ite_eq_left hel] at hadm
    have heq := (Option.some.inj hadm).symm
    subst heq
    simp only [resvEligible, Bool.and_eq_true, decide_eq_true_eq] at hel
    have hneed : needCores ≤ r.reservedCores - r.usedCores := hel.1.1.2
    have husedLe : r.usedCores ≤ r.reservedCores := hel.1.2
    have htotal : r.reservedCores + r.unreservedUsedCores ≤ r.nodeCores := hel.2
    refine ⟨⟨?_, htotal⟩, ?_⟩
    · dsimp only; omega
    · dsimp only; omega
  · rw [ite_eq_right hel] at hadm
    cases hadm

/-! ## 4. Monotonic RAPL + NVML job energy counter deltas with wrap-around -/

/-- Elapsed counter delta modulo `wrapMod` assuming at most one counter wrap-around. -/
def counterDelta (wrapMod rawPrev rawNow : Nat) : Nat :=
  if rawPrev ≤ rawNow then rawNow - rawPrev else (wrapMod - rawPrev) + rawNow

/-- Sum of NVML per-GPU energy deltas across `(rawPrev, rawNow)` pairs. -/
def sumNvmlEnergy (nvmls : List (Nat × Nat)) (wrapMod : Nat) : Nat :=
  nvmls.foldr (fun p acc => counterDelta wrapMod p.1 p.2 + acc) 0

/-- Combined node energy across one RAPL socket counter and any number of NVML devices. -/
def multiDeviceEnergy (rapl : Nat × Nat) (nvmls : List (Nat × Nat)) (wrapMod : Nat) : Nat :=
  counterDelta wrapMod rapl.1 rapl.2 + sumNvmlEnergy nvmls wrapMod

/-- In-range counter deltas stay strictly below `wrapMod`. -/
theorem counterDelta_lt_mod (wrapMod rawPrev rawNow : Nat)
    (hprev : rawPrev < wrapMod) (hnow : rawNow < wrapMod) :
    counterDelta wrapMod rawPrev rawNow < wrapMod := by
  unfold counterDelta
  by_cases hle : rawPrev ≤ rawNow
  · rw [ite_eq_left hle]; omega
  · rw [ite_eq_right hle]; omega

/-- Zero elapsed energy when the counter reading is unchanged. -/
theorem counterDelta_zero_self (wrapMod x : Nat) :
    counterDelta wrapMod x x = 0 := by
  unfold counterDelta
  rw [ite_eq_left (Nat.le_refl x)]
  omega

/-- Without wrap-around (`rawPrev ≤ rawNow`), delta is exact subtraction. -/
theorem counterDelta_no_wrap (wrapMod rawPrev rawNow : Nat) (hle : rawPrev ≤ rawNow) :
    counterDelta wrapMod rawPrev rawNow = rawNow - rawPrev := by
  unfold counterDelta
  rw [ite_eq_left hle]

/-- With a single wrap-around (`rawNow < rawPrev`), delta adds the wrapped tail and head. -/
theorem counterDelta_single_wrap (wrapMod rawPrev rawNow : Nat) (hlt : rawNow < rawPrev) :
    counterDelta wrapMod rawPrev rawNow = wrapMod - rawPrev + rawNow := by
  unfold counterDelta
  rw [ite_eq_right (by omega)]

/-- Telescoping additivity across two intervals whose combined energy stays below one full wrap. -/
theorem counterDelta_telescoping_single_wrap (wrapMod s0 s1 s2 : Nat)
    (h0 : s0 < wrapMod) (h1 : s1 < wrapMod) (_h2 : s2 < wrapMod)
    (hunder : counterDelta wrapMod s0 s1 + counterDelta wrapMod s1 s2 < wrapMod) :
    counterDelta wrapMod s0 s1 + counterDelta wrapMod s1 s2 = counterDelta wrapMod s0 s2 := by
  unfold counterDelta at hunder ⊢
  by_cases h01 : s0 ≤ s1
  · by_cases h12 : s1 ≤ s2
    · rw [ite_eq_left h01, ite_eq_left h12] at hunder ⊢
      rw [ite_eq_left (by omega : s0 ≤ s2)]
      omega
    · rw [ite_eq_left h01, ite_eq_right h12] at hunder ⊢
      by_cases h02 : s0 ≤ s2
      · rw [ite_eq_left h02]
        omega
      · rw [ite_eq_right h02]
        omega
  · by_cases h12 : s1 ≤ s2
    · rw [ite_eq_right h01, ite_eq_left h12] at hunder ⊢
      by_cases h02 : s0 ≤ s2
      · rw [ite_eq_left h02]
        omega
      · rw [ite_eq_right h02]
        omega
    · rw [ite_eq_right h01, ite_eq_right h12] at hunder ⊢
      omega

private theorem sumNvmlEnergy_telescoping (wrapMod : Nat)
    (triples : List (Nat × Nat × Nat))
    (hvalid : ∀ t ∈ triples,
      t.1 < wrapMod ∧ t.2.1 < wrapMod ∧ t.2.2 < wrapMod ∧
        counterDelta wrapMod t.1 t.2.1 + counterDelta wrapMod t.2.1 t.2.2 < wrapMod) :
    sumNvmlEnergy (triples.map (fun t => (t.1, t.2.1))) wrapMod +
      sumNvmlEnergy (triples.map (fun t => (t.2.1, t.2.2))) wrapMod =
      sumNvmlEnergy (triples.map (fun t => (t.1, t.2.2))) wrapMod := by
  induction triples with
  | nil => rfl
  | cons t rest ih =>
    obtain ⟨h0, h1, h2, hu⟩ := hvalid t List.mem_cons_self
    have hrest := ih (fun x hx => hvalid x (List.mem_cons_of_mem t hx))
    have htel := counterDelta_telescoping_single_wrap wrapMod t.1 t.2.1 t.2.2 h0 h1 h2 hu
    unfold sumNvmlEnergy at hrest
    simp only [List.map_cons, sumNvmlEnergy, List.foldr_cons]
    omega

/-- Combined RAPL + NVML energy telescopes exactly across two consecutive measurement windows. -/
theorem multiDeviceEnergy_telescoping (wrapMod : Nat)
    (r0 r1 r2 : Nat) (nvmls : List (Nat × Nat × Nat))
    (hr0 : r0 < wrapMod) (hr1 : r1 < wrapMod) (hr2 : r2 < wrapMod)
    (hrunder : counterDelta wrapMod r0 r1 + counterDelta wrapMod r1 r2 < wrapMod)
    (hvalid : ∀ t ∈ nvmls,
      t.1 < wrapMod ∧ t.2.1 < wrapMod ∧ t.2.2 < wrapMod ∧
        counterDelta wrapMod t.1 t.2.1 + counterDelta wrapMod t.2.1 t.2.2 < wrapMod) :
    multiDeviceEnergy (r0, r1) (nvmls.map (fun t => (t.1, t.2.1))) wrapMod +
      multiDeviceEnergy (r1, r2) (nvmls.map (fun t => (t.2.1, t.2.2))) wrapMod =
      multiDeviceEnergy (r0, r2) (nvmls.map (fun t => (t.1, t.2.2))) wrapMod := by
  unfold multiDeviceEnergy
  have hr := counterDelta_telescoping_single_wrap wrapMod r0 r1 r2 hr0 hr1 hr2 hrunder
  have hn := sumNvmlEnergy_telescoping wrapMod nvmls hvalid
  dsimp only
  omega

/-- Idle devices with unchanged readings contribute zero combined energy. -/
theorem multiDeviceEnergy_zero_when_idle (wrapMod r : Nat) (devs : List Nat) :
    multiDeviceEnergy (r, r) (devs.map (fun x => (x, x))) wrapMod = 0 := by
  unfold multiDeviceEnergy
  rw [counterDelta_zero_self, Nat.zero_add]
  induction devs with
  | nil => rfl
  | cons _ rest ih =>
    simp only [List.map_cons, sumNvmlEnergy, List.foldr_cons]
    rw [counterDelta_zero_self, Nat.zero_add]
    exact ih

-- Concrete HetJob atomic rollback, shrink, reservation fallback, and wrap-around witnesses.
private example :
    let cap : List (Nat × Nat) := [(0, 4), (1, 2)]
    let badJob : List HetComponent := [{ compId := 1, allocs := [(0, 2)] }, { compId := 2, allocs := [(1, 3)] }]
    let r1 : Reservation := { resvId := 1, active := true, nodeCores := 16, reservedCores := 8, usedCores := 6,
                              unreservedUsedCores := 4, acl := { allowList := [10], denyList := [10] } }
    let r2 : Reservation := { resvId := 2, active := true, nodeCores := 16, reservedCores := 8, usedCores := 2,
                              unreservedUsedCores := 4, acl := { allowList := [10], denyList := [] } }
    placeHetJobAtomic cap badJob = (cap, false) ∧
      selectFirstEligibleResv 10 4 [r1, r2] = some r2 ∧
      counterDelta 100 90 15 = 25 ∧
      counterDelta 100 90 95 + counterDelta 100 95 15 = counterDelta 100 90 15 := by
  decide

end Purr.HetJobResizeAndResv
