import PurrProofs.Lz4AndTreeBcast

/-!
# Encode-once pipelined K-ary broadcast and atomic staging publication

Extends `Purr.Lz4AndTreeBcast` with three transport properties:

1. Encode-once pre-compressed broadcast (`ChunkInput`, `prepareChunksOnce`, `encodeOncePlan`,
   `naivePerNodePlan`, `decodeFrames`):
   - `encodeOnce_compress_le_naive`: compressing `M` chunks once performs `M ≤ N * M`
     compression calls for `1 ≤ N`.
   - `encodeOnce_compress_lt_naive`: strictly fewer calls (`M < N * M`) whenever `2 ≤ N`
     and `1 ≤ M`.
   - `encodeOnce_every_node_decodes_exact`: every receiving node decodes the exact original
     concatenated payload (`decodeFrames maxOut frames = some (concatChunkPayloads chunks)`).
   - `preparedChunks_never_expand`: total wire bytes never exceed raw payload length.

2. Recursive K-ary subtree partition & relay (`partitionSubtrees`, `collectRelayedNodes`):
   - `partitionSubtrees_fanout_le`: top-level fan-out is bounded by `K`.
   - `partitionSubtrees_pairwise_disjoint` and `partitionSubtrees_member_nodup`: sibling
     subtrees share zero nodes and preserve duplicate-freedom.
   - `collectRelayedNodes_eq_targets`: when `1 ≤ K` and `targets.length ≤ fuel`, recursive
     relay collects the exact target list once each (`collectRelayedNodes_nodup`,
     `collectRelayedNodes_single_delivery`).

3. Atomic staging & publication (`stageAndPublish`):
   - `no_partial_or_corrupt_publish`: any refusal leaves `destAfter = destBefore`.
   - `force_false_preserves_existing`: `force = false` never overwrites an existing destination.
   - `exact_size_verified_publishes`: valid exact-size streams publish atomically.
   - Concrete `decide` witnesses for truncated, missing, oversized, and unforced refusals.
-/

namespace Purr.PipelinedTreeBcastOpt

open Purr.Lz4AndTreeBcast

/-! ## 1. Encode-once pre-compressed K-ary broadcast -/

/-- Raw chunk together with its candidate LZ4 token stream and compressed byte length. -/
structure ChunkInput where
  payload : List Byte
  ops : List Lz4Op
  compressedLen : Nat
  deriving DecidableEq, Repr

/-- Compress each chunk once into a framed wire payload (falling back to raw if non-shrinking). -/
def prepareChunksOnce (maxOut : Nat) (chunks : List ChunkInput) : List WireFrame :=
  chunks.map (fun c => encodeFrame maxOut c.payload c.ops c.compressedLen)

/-- Concatenation of all original chunk payloads in order. -/
def concatChunkPayloads (chunks : List ChunkInput) : List Byte :=
  concatBytes (chunks.map (·.payload))

/-- Total wire byte length across a sequence of wire frames. -/
def sumWireLen : List WireFrame → Nat
  | [] => 0
  | f :: rest => frameWireLen f + sumWireLen rest

/-- Decode a sequence of wire frames under per-frame limit `maxOut` and concatenate outputs. -/
def decodeFrames (maxOut : Nat) : List WireFrame → Option (List Byte)
  | [] => some []
  | f :: rest =>
    match decodeFrame maxOut f, decodeFrames maxOut rest with
    | some head, some tail => some (head ++ tail)
    | _, _ => none

/-- Prepared broadcast plan tracking the frames delivered to each node and total encoder calls. -/
structure BroadcastPlan where
  nodeFrames : List (List WireFrame)
  compressionCalls : Nat
  deriving DecidableEq, Repr

/-- Encode `chunks` once and replicate the prepared wire frames across `nodeCount` nodes. -/
def encodeOncePlan (maxOut nodeCount : Nat) (chunks : List ChunkInput) : BroadcastPlan :=
  let prepared := prepareChunksOnce maxOut chunks
  { nodeFrames := List.replicate nodeCount prepared
    compressionCalls := chunks.length }

/-- Naive per-node broadcast compressing `chunks` independently for each of `nodeCount` nodes. -/
def naivePerNodePlan (maxOut nodeCount : Nat) (chunks : List ChunkInput) : BroadcastPlan :=
  { nodeFrames := List.replicate nodeCount (prepareChunksOnce maxOut chunks)
    compressionCalls := nodeCount * chunks.length }

/-- Encode-once uses at most as many compression calls as naive per-node encoding for `1 ≤ N`. -/
theorem encodeOnce_compress_le_naive (maxOut nodeCount : Nat) (chunks : List ChunkInput)
    (hnodes : 1 ≤ nodeCount) :
    (encodeOncePlan maxOut nodeCount chunks).compressionCalls ≤
      (naivePerNodePlan maxOut nodeCount chunks).compressionCalls := by
  dsimp only [encodeOncePlan, naivePerNodePlan]
  have hmul : 1 * chunks.length ≤ nodeCount * chunks.length :=
    Nat.mul_le_mul_right chunks.length hnodes
  simpa only [Nat.one_mul] using hmul

/-- Encode-once performs strictly fewer compression calls whenever `2 ≤ N` and `1 ≤ M`. -/
theorem encodeOnce_compress_lt_naive (maxOut nodeCount : Nat) (chunks : List ChunkInput)
    (hnodes : 2 ≤ nodeCount) (hchunks : 1 ≤ chunks.length) :
    (encodeOncePlan maxOut nodeCount chunks).compressionCalls <
      (naivePerNodePlan maxOut nodeCount chunks).compressionCalls := by
  dsimp only [encodeOncePlan, naivePerNodePlan]
  have hmul : 2 * chunks.length ≤ nodeCount * chunks.length :=
    Nat.mul_le_mul_right chunks.length hnodes
  omega

/-- Encode-once produces the exact same frame sequence per node as naive per-node encoding. -/
theorem encodeOnce_frames_eq_naive (maxOut nodeCount : Nat) (chunks : List ChunkInput) :
    (encodeOncePlan maxOut nodeCount chunks).nodeFrames =
      (naivePerNodePlan maxOut nodeCount chunks).nodeFrames := rfl

/-- Decoding pre-compressed frames recovers the exact concatenated payload whenever every
chunk fits within `maxOut`. -/
theorem decodePrepared_exact (maxOut : Nat) (chunks : List ChunkInput)
    (hfit : ∀ c ∈ chunks, c.payload.length ≤ maxOut) :
    decodeFrames maxOut (prepareChunksOnce maxOut chunks) = some (concatChunkPayloads chunks) := by
  induction chunks with
  | nil => rfl
  | cons c rest ih =>
    have hc : c.payload.length ≤ maxOut := hfit c List.mem_cons_self
    have hrest : ∀ x ∈ rest, x.payload.length ≤ maxOut :=
      fun x hx => hfit x (List.mem_cons_of_mem c hx)
    change decodeFrames maxOut
        (encodeFrame maxOut c.payload c.ops c.compressedLen :: prepareChunksOnce maxOut rest) =
      some (c.payload ++ concatChunkPayloads rest)
    simp only [decodeFrames]
    rw [decodeFrame_encodeFrame_exact maxOut c.payload c.ops c.compressedLen hc, ih hrest]

/-- Every receiving node in an encode-once broadcast decodes the exact original payload. -/
theorem encodeOnce_every_node_decodes_exact (maxOut nodeCount : Nat) (chunks : List ChunkInput)
    (hfit : ∀ c ∈ chunks, c.payload.length ≤ maxOut)
    (frames : List WireFrame)
    (hmem : frames ∈ (encodeOncePlan maxOut nodeCount chunks).nodeFrames) :
    decodeFrames maxOut frames = some (concatChunkPayloads chunks) := by
  dsimp only [encodeOncePlan] at hmem
  have heq : frames = prepareChunksOnce maxOut chunks := List.eq_of_mem_replicate hmem
  subst heq
  exact decodePrepared_exact maxOut chunks hfit

/-- Pre-compressed wire frames never expand beyond the raw concatenated payload length. -/
theorem preparedChunks_never_expand (maxOut : Nat) (chunks : List ChunkInput) :
    sumWireLen (prepareChunksOnce maxOut chunks) ≤ (concatChunkPayloads chunks).length := by
  induction chunks with
  | nil =>
    simp only [prepareChunksOnce, List.map_nil, sumWireLen, concatChunkPayloads, concatBytes,
      List.length_nil]
    exact Nat.le_refl 0
  | cons c rest ih =>
    change frameWireLen (encodeFrame maxOut c.payload c.ops c.compressedLen) +
        sumWireLen (prepareChunksOnce maxOut rest) ≤
      (c.payload ++ concatChunkPayloads rest).length
    rw [List.length_append]
    have hhead := encodeFrame_never_expands maxOut c.payload c.ops c.compressedLen
    omega

/-- Any successful multi-frame decode obeys `out.length ≤ frames.length * maxOut`. -/
theorem decodeFrames_total_bound (maxOut : Nat) (frames : List WireFrame) (out : List Byte)
    (h : decodeFrames maxOut frames = some out) :
    out.length ≤ frames.length * maxOut := by
  induction frames generalizing out with
  | nil =>
    simp only [decodeFrames] at h
    have hout := Option.some.inj h
    subst hout
    simp only [List.length_nil, Nat.zero_mul]
    exact Nat.le_refl 0
  | cons f rest ih =>
    simp only [decodeFrames] at h
    cases hf : decodeFrame maxOut f with
    | none =>
      rw [hf] at h
      cases h
    | some head =>
      rw [hf] at h
      cases hr : decodeFrames maxOut rest with
      | none =>
        rw [hr] at h
        cases h
      | some tail =>
        rw [hr] at h
        dsimp only at h
        have hout := Option.some.inj h
        subst hout
        have hhead := decodeFrame_maxOut_bound maxOut f head hf
        have htail := ih tail hr
        simp only [List.length_append, List.length_cons, Nat.succ_mul]
        omega

/-! ## 2. Recursive K-ary subtree partition & relay completeness -/

/-- Partition `xs` into at most `fuel` contiguous slices of size at most `groupSize`. -/
def splitIntoGroups (groupSize : Nat) : Nat → List Nat → List (List Nat)
  | 0, _ => []
  | _, [] => []
  | fuel + 1, xs =>
    if groupSize = 0 then []
    else xs.take groupSize :: splitIntoGroups groupSize fuel (xs.drop groupSize)

/-- Turn a non-empty slice into a `(childRoot, descendants)` subtree descriptor. -/
def sliceToSubtree : List Nat → Option (Nat × List Nat)
  | [] => none
  | head :: tail => some (head, tail)

/-- All nodes belonging to a `(childRoot, descendants)` subtree descriptor. -/
def subtreeMembers (entry : Nat × List Nat) : List Nat :=
  entry.1 :: entry.2

/-- Flatten a list of subtree descriptors back into node order. -/
def flattenSubtrees (subs : List (Nat × List Nat)) : List Nat :=
  subs.flatMap subtreeMembers

/-- Split a target list into at most `K` `(childRoot, descendants)` subtrees. -/
def partitionSubtrees (K : Nat) (targets : List Nat) : List (Nat × List Nat) :=
  if K = 0 ∨ targets.isEmpty then []
  else
    let groupSize := (targets.length + K - 1) / K
    (splitIntoGroups groupSize K targets).filterMap sliceToSubtree

/-- Recursively collect relayed nodes across a K-ary subtree decomposition up to `fuel` hops. -/
def collectRelayedNodes : Nat → Nat → List Nat → List Nat
  | 0, _, _ => []
  | f + 1, K, targets =>
    (partitionSubtrees K targets).flatMap fun entry =>
      entry.1 :: collectRelayedNodes f K entry.2

private theorem mul_ceil_div_ge (len width : Nat) (hw : 1 ≤ width) :
    len ≤ width * ((len + width - 1) / width) := by
  have hdecomp :
      width * ((len + width - 1) / width) + (len + width - 1) % width = len + width - 1 :=
    Nat.div_add_mod (len + width - 1) width
  have hmod : (len + width - 1) % width < width := Nat.mod_lt (len + width - 1) (by omega)
  omega

private theorem ceil_div_pos (len width : Nat) (hlen : 1 ≤ len) (hw : 1 ≤ width) :
    1 ≤ (len + width - 1) / width := by
  have hge := mul_ceil_div_ge len width hw
  by_cases hzero : (len + width - 1) / width = 0
  · rw [hzero, Nat.mul_zero] at hge
    omega
  · exact Nat.pos_of_ne_zero hzero

private theorem splitIntoGroups_length_le (groupSize fuel : Nat) (xs : List Nat) :
    (splitIntoGroups groupSize fuel xs).length ≤ fuel := by
  induction fuel generalizing xs with
  | zero =>
    simp only [splitIntoGroups, List.length_nil]
    exact Nat.le_refl 0
  | succ f ih =>
    cases xs with
    | nil =>
      simp only [splitIntoGroups, List.length_nil]
      omega
    | cons head tail =>
      simp only [splitIntoGroups]
      by_cases hg : groupSize = 0
      · rw [ite_eq_left hg, List.length_nil]
        omega
      · rw [ite_eq_right hg, List.length_cons]
        have h := ih ((head :: tail).drop groupSize)
        omega

private theorem splitIntoGroups_flatten_eq (groupSize fuel : Nat) (xs : List Nat)
    (hg : 1 ≤ groupSize) (hcov : xs.length ≤ fuel * groupSize) :
    (splitIntoGroups groupSize fuel xs).flatten = xs := by
  induction fuel generalizing xs with
  | zero =>
    simp only [Nat.zero_mul] at hcov
    cases xs with
    | nil => rfl
    | cons _ _ =>
      simp only [List.length_cons] at hcov
      omega
  | succ f ih =>
    cases xs with
    | nil => rfl
    | cons head tail =>
      simp only [splitIntoGroups]
      have hnz : groupSize ≠ 0 := by omega
      rw [ite_eq_right hnz, List.flatten_cons]
      have hdropLen : ((head :: tail).drop groupSize).length ≤ f * groupSize := by
        rw [List.length_drop]
        simp only [Nat.succ_mul] at hcov
        omega
      rw [ih ((head :: tail).drop groupSize) hdropLen]
      exact List.take_append_drop groupSize (head :: tail)

private theorem filterMap_sliceToSubtree_flatten (groups : List (List Nat)) :
    flattenSubtrees (groups.filterMap sliceToSubtree) = groups.flatten := by
  induction groups with
  | nil => rfl
  | cons g rest ih =>
    cases g with
    | nil =>
      simp only [List.filterMap_cons, sliceToSubtree, List.flatten_cons, List.nil_append]
      exact ih
    | cons head tail =>
      simp only [List.filterMap_cons, sliceToSubtree, flattenSubtrees, List.flatMap_cons,
        subtreeMembers, List.flatten_cons]
      exact congrArg ((head :: tail) ++ ·) ih

private theorem filterMap_length_le {α β : Type} (f : α → Option β) (xs : List α) :
    (xs.filterMap f).length ≤ xs.length := by
  induction xs with
  | nil => exact Nat.le_refl 0
  | cons a rest ih =>
    simp only [List.filterMap_cons, List.length_cons]
    cases f a with
    | none =>
      dsimp only
      omega
    | some b =>
      dsimp only
      rw [List.length_cons]
      omega

/-- Top-level subtree fan-out never exceeds `K`. -/
theorem partitionSubtrees_fanout_le (K : Nat) (targets : List Nat) :
    (partitionSubtrees K targets).length ≤ K := by
  unfold partitionSubtrees
  by_cases hcond : K = 0 ∨ targets.isEmpty = true
  · rw [ite_eq_left hcond, List.length_nil]
    exact Nat.zero_le K
  · rw [ite_eq_right hcond]
    dsimp only
    exact Nat.le_trans
      (filterMap_length_le sliceToSubtree _)
      (splitIntoGroups_length_le _ K targets)

/-- Flattening `partitionSubtrees K targets` recovers `targets` verbatim whenever `1 ≤ K`. -/
theorem flatten_partitionSubtrees_eq (K : Nat) (targets : List Nat) (hK : 1 ≤ K) :
    flattenSubtrees (partitionSubtrees K targets) = targets := by
  unfold partitionSubtrees
  cases targets with
  | nil =>
    have hcond : K = 0 ∨ ([] : List Nat).isEmpty = true := Or.inr rfl
    rw [ite_eq_left hcond]
    rfl
  | cons head tail =>
    have hne : ¬ (K = 0 ∨ (head :: tail).isEmpty = true) := by
      intro h
      cases h with
      | inl h0 => omega
      | inr hempty => cases hempty
    rw [ite_eq_right hne]
    dsimp only
    rw [filterMap_sliceToSubtree_flatten]
    have hlenPos : 1 ≤ (head :: tail).length := by simp only [List.length_cons]; omega
    have hg : 1 ≤ ((head :: tail).length + K - 1) / K := ceil_div_pos _ K hlenPos hK
    have hcov : (head :: tail).length ≤ K * (((head :: tail).length + K - 1) / K) :=
      mul_ceil_div_ge _ K hK
    exact splitIntoGroups_flatten_eq _ K (head :: tail) hg hcov

private theorem flatMap_nodup_mem {α β : Type} (f : α → List β) (xs : List α)
    (hn : (xs.flatMap f).Nodup) :
    ∀ a ∈ xs, (f a).Nodup := by
  induction xs with
  | nil => intro _ ha; cases ha
  | cons x rest ih =>
    simp only [List.flatMap_cons] at hn
    rw [List.nodup_append] at hn
    intro a ha
    cases List.mem_cons.mp ha with
    | inl heq => subst heq; exact hn.1
    | inr htail => exact ih hn.2.1 a htail

private theorem flatMap_nodup_pairwise {α β : Type} (f : α → List β) (xs : List α)
    (hn : (xs.flatMap f).Nodup) :
    xs.Pairwise (fun a b => ∀ v ∈ f a, v ∉ f b) := by
  induction xs with
  | nil => exact List.Pairwise.nil
  | cons x rest ih =>
    simp only [List.flatMap_cons] at hn
    rw [List.nodup_append] at hn
    refine List.Pairwise.cons ?_ (ih hn.2.1)
    intro b hb v hv hvb
    have hmemRest : v ∈ rest.flatMap f := List.mem_flatMap.mpr ⟨b, hb, hvb⟩
    exact hn.2.2 v hv v hmemRest rfl

/-- Each subtree produced from a duplicate-free target list has no duplicate members
(and in particular `childRoot ∉ descendants`). -/
theorem partitionSubtrees_member_nodup (K : Nat) (targets : List Nat)
    (hK : 1 ≤ K) (hnd : targets.Nodup) :
    ∀ entry ∈ partitionSubtrees K targets, (subtreeMembers entry).Nodup := by
  have hflat : (flattenSubtrees (partitionSubtrees K targets)).Nodup := by
    rw [flatten_partitionSubtrees_eq K targets hK]
    exact hnd
  exact flatMap_nodup_mem subtreeMembers (partitionSubtrees K targets) hflat

/-- Distinct sibling subtrees produced from a duplicate-free target list are disjoint. -/
theorem partitionSubtrees_pairwise_disjoint (K : Nat) (targets : List Nat)
    (hK : 1 ≤ K) (hnd : targets.Nodup) :
    (partitionSubtrees K targets).Pairwise (fun a b =>
      ∀ x ∈ subtreeMembers a, x ∉ subtreeMembers b) := by
  have hflat : (flattenSubtrees (partitionSubtrees K targets)).Nodup := by
    rw [flatten_partitionSubtrees_eq K targets hK]
    exact hnd
  exact flatMap_nodup_pairwise subtreeMembers (partitionSubtrees K targets) hflat

private theorem flatMap_length_eq_sum {α β : Type} (f : α → List β) (xs : List α)
    (a : α) (ha : a ∈ xs) :
    (f a).length ≤ (xs.flatMap f).length := by
  induction xs with
  | nil => cases ha
  | cons x rest ih =>
    simp only [List.flatMap_cons, List.length_append]
    cases List.mem_cons.mp ha with
    | inl heq =>
      subst heq
      omega
    | inr htail =>
      have h := ih htail
      omega

private theorem descendants_length_lt (K : Nat) (targets : List Nat)
    (hK : 1 ≤ K) (entry : Nat × List Nat) (hmem : entry ∈ partitionSubtrees K targets) :
    entry.2.length < targets.length := by
  have hle : (subtreeMembers entry).length ≤ (flattenSubtrees (partitionSubtrees K targets)).length :=
    flatMap_length_eq_sum subtreeMembers (partitionSubtrees K targets) entry hmem
  rw [flatten_partitionSubtrees_eq K targets hK] at hle
  simp only [subtreeMembers, List.length_cons] at hle
  omega

private theorem flatMap_congr_mem {α β : Type} (f g : α → List β) (xs : List α)
    (h : ∀ a ∈ xs, f a = g a) :
    xs.flatMap f = xs.flatMap g := by
  induction xs with
  | nil => rfl
  | cons x rest ih =>
    simp only [List.flatMap_cons]
    rw [h x List.mem_cons_self]
    rw [ih (fun a ha => h a (List.mem_cons_of_mem x ha))]

/-- Single-delivery completeness: recursive K-ary relay collects the exact target list
whenever `1 ≤ K` and `targets.length ≤ fuel`. -/
theorem collectRelayedNodes_eq_targets (fuel K : Nat) (targets : List Nat)
    (hK : 1 ≤ K) (hfuel : targets.length ≤ fuel) :
    collectRelayedNodes fuel K targets = targets := by
  induction fuel generalizing targets with
  | zero =>
    cases targets with
    | nil => rfl
    | cons _ _ =>
      simp only [List.length_cons] at hfuel
      omega
  | succ f ih =>
    simp only [collectRelayedNodes]
    have hcongr :
        (partitionSubtrees K targets).flatMap (fun entry =>
          entry.1 :: collectRelayedNodes f K entry.2) =
        (partitionSubtrees K targets).flatMap subtreeMembers := by
      refine flatMap_congr_mem _ _ _ ?_
      intro entry hmem
      have hlt : entry.2.length < targets.length := descendants_length_lt K targets hK entry hmem
      rw [ih entry.2 (by omega)]
      rfl
    rw [hcongr]
    exact flatten_partitionSubtrees_eq K targets hK

/-- Recursive K-ary relay preserves duplicate-freedom. -/
theorem collectRelayedNodes_nodup (fuel K : Nat) (targets : List Nat)
    (hK : 1 ≤ K) (hfuel : targets.length ≤ fuel) (hnd : targets.Nodup) :
    (collectRelayedNodes fuel K targets).Nodup := by
  rw [collectRelayedNodes_eq_targets fuel K targets hK hfuel]
  exact hnd

private theorem count_eq_one_of_nodup_mem {α : Type} [BEq α] [LawfulBEq α]
    (xs : List α) (hnd : xs.Nodup) (x : α) (hmem : x ∈ xs) :
    xs.count x = 1 := by
  induction xs with
  | nil => cases hmem
  | cons a rest ih =>
    obtain ⟨hnotmem, hrestNd⟩ := List.nodup_cons.mp hnd
    cases List.mem_cons.mp hmem with
    | inl heq =>
      subst heq
      have hzero : rest.count x = 0 := List.count_eq_zero.mpr hnotmem
      simp only [List.count_cons_self, hzero]
    | inr htail =>
      have hne : a ≠ x := fun h => hnotmem (h ▸ htail)
      have hneBeq : (a == x) = false := beq_false_of_ne hne
      simp only [List.count_cons, hneBeq, Bool.false_eq_true, ite_false, Nat.add_zero]
      exact ih hrestNd htail

/-- Every target node receives the broadcast exactly once when `targets.Nodup`. -/
theorem collectRelayedNodes_single_delivery (fuel K : Nat) (targets : List Nat)
    (hK : 1 ≤ K) (hfuel : targets.length ≤ fuel) (hnd : targets.Nodup)
    (target : Nat) (hmem : target ∈ targets) :
    (collectRelayedNodes fuel K targets).count target = 1 := by
  rw [collectRelayedNodes_eq_targets fuel K targets hK hfuel]
  exact count_eq_one_of_nodup_mem targets hnd target hmem

/-! ## 3. Atomic staging-file verification and publication -/

/-- Atomically publish `incoming` to `destBefore` iff overwrite is allowed (`force` or absent
destination), `incoming = some bytes`, and `bytes.length = expectedSize`. Otherwise leaves
`destBefore` untouched and signals refusal (`false`) so the staging file is removed. -/
def stageAndPublish (destBefore : Option (List Byte)) (force : Bool)
    (expectedSize : Nat) (incoming : Option (List Byte)) : Option (List Byte) × Bool :=
  if !force && destBefore.isSome then
    (destBefore, false)
  else
    match incoming with
    | none => (destBefore, false)
    | some bytes =>
      if bytes.length == expectedSize then
        (some bytes, true)
      else
        (destBefore, false)

/-- Refusal never mutates or corrupts the destination (`destAfter = destBefore`). -/
theorem no_partial_or_corrupt_publish (destBefore : Option (List Byte)) (force : Bool)
    (expectedSize : Nat) (incoming : Option (List Byte))
    (hrefused : (stageAndPublish destBefore force expectedSize incoming).2 = false) :
    (stageAndPublish destBefore force expectedSize incoming).1 = destBefore := by
  unfold stageAndPublish at hrefused ⊢
  by_cases hblock : (!force && destBefore.isSome) = true
  · rw [ite_eq_left hblock]
  · rw [ite_eq_right hblock] at hrefused ⊢
    cases incoming with
    | none => rfl
    | some bytes =>
      dsimp only at hrefused ⊢
      by_cases hlen : (bytes.length == expectedSize) = true
      · rw [ite_eq_left hlen] at hrefused
        cases hrefused
      · rw [ite_eq_right hlen]

/-- Setting `force = false` always preserves an already-existing destination file. -/
theorem force_false_preserves_existing (existing : List Byte)
    (expectedSize : Nat) (incoming : Option (List Byte)) :
    stageAndPublish (some existing) false expectedSize incoming = (some existing, false) := by
  unfold stageAndPublish
  have hblock : (!false && (some existing : Option (List Byte)).isSome) = true := rfl
  rw [ite_eq_left hblock]

/-- A valid exact-size stream publishes atomically when overwriting is permitted. -/
theorem exact_size_verified_publishes (destBefore : Option (List Byte)) (force : Bool)
    (expectedSize : Nat) (bytes : List Byte)
    (hperm : force = true ∨ destBefore = none)
    (hlen : bytes.length = expectedSize) :
    stageAndPublish destBefore force expectedSize (some bytes) = (some bytes, true) := by
  unfold stageAndPublish
  have hnotBlock : ¬ (!force && destBefore.isSome) = true := by
    cases hperm with
    | inl hf =>
      subst hf
      simp only [Bool.not_true, Bool.false_and, Bool.false_eq_true, not_false_eq_true]
    | inr hn =>
      subst hn
      simp only [Option.isSome_none, Bool.and_false, Bool.false_eq_true, not_false_eq_true]
  rw [ite_eq_right hnotBlock]
  dsimp only
  have hbeq : (bytes.length == expectedSize) = true := beq_iff_eq.mpr hlen
  rw [ite_eq_left hbeq]

/-- Publication succeeds iff overwriting is permitted and the stream has exact `expectedSize`. -/
theorem published_iff_valid (destBefore : Option (List Byte)) (force : Bool)
    (expectedSize : Nat) (incoming : Option (List Byte)) :
    (stageAndPublish destBefore force expectedSize incoming).2 = true ↔
      (force = true ∨ destBefore = none) ∧
        ∃ bytes, incoming = some bytes ∧ bytes.length = expectedSize := by
  constructor
  · intro hpub
    unfold stageAndPublish at hpub
    by_cases hblock : (!force && destBefore.isSome) = true
    · rw [ite_eq_left hblock] at hpub
      cases hpub
    · rw [ite_eq_right hblock] at hpub
      have hperm : force = true ∨ destBefore = none := by
        cases force with
        | true => exact Or.inl rfl
        | false =>
          cases destBefore with
          | none => exact Or.inr rfl
          | some _ =>
            simp only [Bool.not_false, Option.isSome_some, Bool.and_self, not_true_eq_false]
              at hblock
      cases incoming with
      | none => cases hpub
      | some bytes =>
        dsimp only at hpub
        by_cases hlen : (bytes.length == expectedSize) = true
        · exact ⟨hperm, bytes, rfl, eq_of_beq hlen⟩
        · rw [ite_eq_right hlen] at hpub
          cases hpub
  · rintro ⟨hperm, bytes, hinc, hlen⟩
    subst hinc
    have hres := exact_size_verified_publishes destBefore force expectedSize bytes hperm hlen
    rw [hres]

/-- Any published file has byte length equal to `expectedSize`. -/
theorem published_size_exact (destBefore : Option (List Byte)) (force : Bool)
    (expectedSize : Nat) (incoming : Option (List Byte)) (out : List Byte)
    (hres : stageAndPublish destBefore force expectedSize incoming = (some out, true)) :
    out.length = expectedSize := by
  have hpub : (stageAndPublish destBefore force expectedSize incoming).2 = true := by
    rw [hres]
  obtain ⟨hperm, bytes, hinc, hlen⟩ := (published_iff_valid destBefore force expectedSize incoming).mp hpub
  subst hinc
  rw [exact_size_verified_publishes destBefore force expectedSize bytes hperm hlen] at hres
  have heq : bytes = out := Option.some.inj (congrArg Prod.fst hres)
  subst heq
  exact hlen

/-- End-to-end encode-once, K-ary relay, decode, and atomic staging theorem: every target node
receives the prepared frames once and atomically publishes the exact concatenated payload. -/
theorem broadcast_end_to_end_stage_exact (maxOut fuel K : Nat)
    (targets : List Nat) (chunks : List ChunkInput)
    (destBefore : Option (List Byte)) (force : Bool)
    (hK : 1 ≤ K) (hfuel : targets.length ≤ fuel)
    (hfit : ∀ c ∈ chunks, c.payload.length ≤ maxOut)
    (hperm : force = true ∨ destBefore = none) :
    let payload := concatChunkPayloads chunks
    let prepared := prepareChunksOnce maxOut chunks
    let delivered := collectRelayedNodes fuel K targets
    delivered = targets ∧
      stageAndPublish destBefore force payload.length (decodeFrames maxOut prepared) =
        (some payload, true) := by
  dsimp only
  refine ⟨collectRelayedNodes_eq_targets fuel K targets hK hfuel, ?_⟩
  rw [decodePrepared_exact maxOut chunks hfit]
  exact exact_size_verified_publishes destBefore force (concatChunkPayloads chunks).length
    (concatChunkPayloads chunks) hperm rfl

/-- Refutation witness: a short stream never overwrites an existing destination even with `force`. -/
theorem refuted_short_stream_never_overwrites :
    stageAndPublish (some [10, 20, 30]) true 4 (some [1, 2]) = (some [10, 20, 30], false) := by
  decide

/-- Refutation witness: an aborted (`none`) stream never overwrites an existing destination. -/
theorem refuted_missing_stream_never_overwrites :
    stageAndPublish (some [10, 20, 30]) true 3 none = (some [10, 20, 30], false) := by
  decide

/-- Refutation witness: an oversized stream never overwrites an existing destination. -/
theorem refuted_oversize_stream_never_overwrites :
    stageAndPublish (some [10, 20]) true 2 (some [1, 2, 3]) = (some [10, 20], false) := by
  decide

/-- Refutation witness: `force = false` refuses overwriting even an exact-size valid stream. -/
theorem refuted_unforced_exact_size_preserves_existing :
    stageAndPublish (some [10, 20]) false 2 (some [99, 98]) = (some [10, 20], false) := by
  decide

/-- Positive witness: `force = true` publishes an exact-size stream atomically. -/
theorem accepted_forced_exact_size_publishes :
    stageAndPublish (some [10, 20]) true 2 (some [99, 98]) = (some [99, 98], true) := by
  decide

-- Concrete K=2 partition, relay, and encode-once savings witness.
private example :
    let chunks : List ChunkInput :=
      [ { payload := [65, 65, 65, 65, 65]
          ops := [.lit [65], .copyMatch 1 4]
          compressedLen := 3 }
      , { payload := [1, 2, 3]
          ops := [.lit [1, 2, 3]]
          compressedLen := 5 } ]
    (encodeOncePlan 16 4 chunks).compressionCalls = 2 ∧
      (naivePerNodePlan 16 4 chunks).compressionCalls = 8 ∧
      partitionSubtrees 2 [1, 2, 3, 4, 5] = [(1, [2, 3]), (4, [5])] ∧
      collectRelayedNodes 3 2 [1, 2, 3, 4, 5] = [1, 2, 3, 4, 5] ∧
      decodeFrames 16 (prepareChunksOnce 16 chunks) = some [65, 65, 65, 65, 65, 1, 2, 3] := by
  decide

end Purr.PipelinedTreeBcastOpt
