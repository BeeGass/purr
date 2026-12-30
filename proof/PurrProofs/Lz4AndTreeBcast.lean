/-!
# Bounded LZ4 token-stream decoding and K-ary broadcast tree topology

Models and verifies two transport primitives:

1. Bounded LZ4 token-stream codec (`decodeLz4Bounded`, `encodeLiteral`, `encodeFrame`):
   - `decode_encode_literal_roundtrip`: encoding a literal payload within `maxOut` decodes
     back to the exact original byte list.
   - `decode_maxOut_strict_bound`: any successful decode satisfies `out.length ≤ maxOut`
     (decompression-bomb immunity).
   - `decode_zero_offset_rejected` and `decode_oob_offset_rejected`: zero and out-of-bounds
     back-reference offsets are always rejected with `none`.
   - `copyMatchLoop_repeat_byte`: offset-1 back-references reproduce exact RLE expansion.
   - `decodeFrame_encodeFrame_exact` and `encodeFrame_never_expands`: framed encoding picks
     LZ4 only when strictly smaller (`compressedLen < payload.length`) and verified,
     otherwise falling back to raw bytes with exact round-trip preservation.

2. K-ary `--treewidth` (`K ≥ 1`) broadcast tree (`parentOf`, `childrenOf`, `reachesRoot`):
   - `parent_strict_descent`: `parentOf K i = some p → p < i` (acyclicity).
   - `children_parent_bijection`: `i ∈ childrenOf K N p ↔ 0 < i ∧ i < N ∧ parentOf K i = some p`.
   - `children_fanout_bound`: `(childrenOf K N p).length ≤ K`.
   - `children_nodup` and `children_disjoint_parents`: each non-root node has one parent.
   - `reachesRoot_of_lt_maxNodes` and `reachesRoot_all_below`: every node `i < N` reaches
     root `0` in at most `d` hops whenever `N ≤ maxNodesAtDepth K d`.
-/

namespace Purr.Lz4AndTreeBcast

/-! ## 1. Bounded LZ4 token-stream codec and wire-savings frame envelope -/

/-- Byte element carried in LZ4 literal and decoded streams. -/
abbrev Byte := UInt8

/-- Single token in an LZ4 instruction stream. -/
inductive Lz4Op where
  | lit (bytes : List Byte)
  | copyMatch (offset len : Nat)
  deriving DecidableEq, Repr

/-- Copy `len` bytes from `acc` at backward distance `offset` (supporting overlapping matches). -/
def copyMatchLoop (acc : List Byte) (offset : Nat) : Nat → List Byte
  | 0 => acc
  | n + 1 =>
    match acc[acc.length - offset]? with
    | some b => copyMatchLoop (acc ++ [b]) offset n
    | none => acc

/-- Execute one LZ4 token against accumulator `acc` while enforcing `maxOut`. -/
def decodeLz4Step (maxOut : Nat) (acc : List Byte) : Lz4Op → Option (List Byte)
  | .lit bytes =>
    if acc.length + bytes.length ≤ maxOut then
      some (acc ++ bytes)
    else
      none
  | .copyMatch offset len =>
    if offset == 0 || decide (offset > acc.length) || decide (acc.length + len > maxOut) then
      none
    else
      some (copyMatchLoop acc offset len)

/-- Execute a list of LZ4 tokens starting from accumulator `acc`. -/
def decodeLz4Aux (maxOut : Nat) (acc : List Byte) : List Lz4Op → Option (List Byte)
  | [] =>
    if acc.length ≤ maxOut then some acc else none
  | op :: rest =>
    match decodeLz4Step maxOut acc op with
    | some acc' => decodeLz4Aux maxOut acc' rest
    | none => none

/-- Decode an LZ4 token stream starting from an empty buffer under strict ceiling `maxOut`. -/
def decodeLz4Bounded (maxOut : Nat) (ops : List Lz4Op) : Option (List Byte) :=
  decodeLz4Aux maxOut [] ops

/-- Encode a raw payload as a single literal span token. -/
def encodeLiteral (payload : List Byte) : List Lz4Op :=
  [.lit payload]

/-- Encode a list of literal byte chunks as consecutive literal tokens. -/
def encodeLitSegments (segs : List (List Byte)) : List Lz4Op :=
  segs.map .lit

/-- Concatenate a list of byte segments. -/
def concatBytes : List (List Byte) → List Byte
  | [] => []
  | xs :: rest => xs ++ concatBytes rest

private theorem getElem?_some_of_lt {α : Type} (xs : List α) (i : Nat)
    (h : i < xs.length) :
    ∃ x, xs[i]? = some x := by
  induction xs generalizing i with
  | nil =>
    simp only [List.length_nil] at h
    omega
  | cons a rest ih =>
    cases i with
    | zero => exact ⟨a, rfl⟩
    | succ j =>
      exact ih j (by simp only [List.length_cons] at h; omega)

private theorem getElem?_append_right_zero {α : Type} (xs : List α) (b : α) :
    (xs ++ [b])[xs.length]? = some b := by
  induction xs with
  | nil => rfl
  | cons _ rest ih => exact ih

/-- `copyMatchLoop` never emits more than `len` bytes. -/
theorem copyMatchLoop_length_le (acc : List Byte) (offset len : Nat) :
    (copyMatchLoop acc offset len).length ≤ acc.length + len := by
  induction len generalizing acc with
  | zero =>
    simp only [copyMatchLoop, Nat.add_zero]
    exact Nat.le_refl _
  | succ n ih =>
    simp only [copyMatchLoop]
    cases acc[acc.length - offset]? with
    | none =>
      dsimp only
      exact Nat.le_add_right acc.length (n + 1)
    | some b =>
      dsimp only
      have h := ih (acc ++ [b])
      simp only [List.length_append, List.length_singleton] at h
      omega

/-- `copyMatchLoop` emits exactly `len` bytes whenever `0 < offset ≤ acc.length`. -/
theorem copyMatchLoop_length_eq (acc : List Byte) (offset len : Nat)
    (hpos : 0 < offset) (hfit : offset ≤ acc.length) :
    (copyMatchLoop acc offset len).length = acc.length + len := by
  induction len generalizing acc with
  | zero =>
    simp only [copyMatchLoop, Nat.add_zero]
  | succ n ih =>
    have hlt : acc.length - offset < acc.length := by omega
    obtain ⟨b, hb⟩ := getElem?_some_of_lt acc (acc.length - offset) hlt
    simp only [copyMatchLoop, hb]
    have hfit' : offset ≤ (acc ++ [b]).length := by
      simp only [List.length_append, List.length_singleton]
      omega
    have h := ih (acc ++ [b]) hfit'
    simp only [List.length_append, List.length_singleton] at h
    omega

/-- `copyMatchLoop` is strictly append-only. -/
theorem copyMatchLoop_append_only (acc : List Byte) (offset len : Nat) :
    ∃ suf : List Byte, acc ++ suf = copyMatchLoop acc offset len := by
  induction len generalizing acc with
  | zero => exact ⟨[], by simp only [copyMatchLoop, List.append_nil]⟩
  | succ n ih =>
    simp only [copyMatchLoop]
    cases acc[acc.length - offset]? with
    | none =>
      dsimp only
      exact ⟨[], List.append_nil acc⟩
    | some b =>
      dsimp only
      obtain ⟨suf, hsuf⟩ := ih (acc ++ [b])
      refine ⟨b :: suf, ?_⟩
      simpa only [List.append_assoc, List.cons_append, List.nil_append] using hsuf

/-- An offset-1 back-reference repeats the last byte `len` times (RLE semantics). -/
theorem copyMatchLoop_repeat_byte (pre : List Byte) (b : Byte) (len : Nat) :
    copyMatchLoop (pre ++ [b]) 1 len = pre ++ [b] ++ List.replicate len b := by
  induction len generalizing pre with
  | zero =>
    simp only [copyMatchLoop, List.replicate_zero, List.append_nil]
  | succ n ih =>
    have hidx : (pre ++ [b]).length - 1 = pre.length := by
      simp only [List.length_append, List.length_singleton]
      omega
    have hget : (pre ++ [b])[(pre ++ [b]).length - 1]? = some b := by
      rw [hidx]
      exact getElem?_append_right_zero pre b
    simp only [copyMatchLoop, hget]
    rw [ih (pre ++ [b])]
    have hrep : [b] ++ List.replicate n b = List.replicate (n + 1) b := by
      simp only [List.replicate_succ, List.cons_append, List.nil_append]
    rw [List.append_assoc (pre ++ [b]), hrep]

/-- Any successful single decode step stays within `maxOut`. -/
theorem decodeLz4Step_bound (maxOut : Nat) (acc out : List Byte) (op : Lz4Op)
    (h : decodeLz4Step maxOut acc op = some out) :
    out.length ≤ maxOut := by
  cases op with
  | lit bytes =>
    dsimp only [decodeLz4Step] at h
    by_cases hfit : acc.length + bytes.length ≤ maxOut
    · rw [ite_eq_left hfit] at h
      have hout := Option.some.inj h
      subst hout
      rw [List.length_append]
      exact hfit
    · rw [ite_eq_right hfit] at h
      cases h
  | copyMatch offset len =>
    dsimp only [decodeLz4Step] at h
    by_cases hbad :
        (offset == 0 || decide (offset > acc.length) || decide (acc.length + len > maxOut)) = true
    · rw [ite_eq_left hbad] at h
      cases h
    · rw [ite_eq_right hbad] at h
      have hout := Option.some.inj h
      subst hout
      have hbf :
          (offset == 0 || decide (offset > acc.length) || decide (acc.length + len > maxOut)) =
            false :=
        Bool.eq_false_iff.mpr hbad
      simp only [Bool.or_eq_false_iff, decide_eq_false_iff_not] at hbf
      have hlen := copyMatchLoop_length_le acc offset len
      omega

/-- Any successful single decode step preserves `acc` as a prefix. -/
theorem decodeLz4Step_append_only (maxOut : Nat) (acc out : List Byte) (op : Lz4Op)
    (h : decodeLz4Step maxOut acc op = some out) :
    ∃ suf : List Byte, acc ++ suf = out := by
  cases op with
  | lit bytes =>
    dsimp only [decodeLz4Step] at h
    by_cases hfit : acc.length + bytes.length ≤ maxOut
    · rw [ite_eq_left hfit] at h
      have hout := Option.some.inj h
      subst hout
      exact ⟨bytes, rfl⟩
    · rw [ite_eq_right hfit] at h
      cases h
  | copyMatch offset len =>
    dsimp only [decodeLz4Step] at h
    by_cases hbad :
        (offset == 0 || decide (offset > acc.length) || decide (acc.length + len > maxOut)) = true
    · rw [ite_eq_left hbad] at h
      cases h
    · rw [ite_eq_right hbad] at h
      have hout := Option.some.inj h
      subst hout
      exact copyMatchLoop_append_only acc offset len

/-- Any successful decode from accumulator `acc` respects `maxOut`. -/
theorem decodeLz4Aux_bound (maxOut : Nat) (acc out : List Byte) (ops : List Lz4Op)
    (h : decodeLz4Aux maxOut acc ops = some out) :
    out.length ≤ maxOut := by
  induction ops generalizing acc with
  | nil =>
    dsimp only [decodeLz4Aux] at h
    by_cases hfit : acc.length ≤ maxOut
    · rw [ite_eq_left hfit] at h
      have hout := Option.some.inj h
      subst hout
      exact hfit
    · rw [ite_eq_right hfit] at h
      cases h
  | cons op rest ih =>
    dsimp only [decodeLz4Aux] at h
    cases hs : decodeLz4Step maxOut acc op with
    | none =>
      rw [hs] at h
      cases h
    | some acc' =>
      rw [hs] at h
      exact ih acc' h

/-- Decompression-bomb immunity: any successful bounded LZ4 decode produces at most `maxOut` bytes. -/
theorem decode_maxOut_strict_bound (maxOut : Nat) (ops : List Lz4Op) (out : List Byte)
    (h : decodeLz4Bounded maxOut ops = some out) :
    out.length ≤ maxOut :=
  decodeLz4Aux_bound maxOut [] out ops h

/-- Multi-token decoding is strictly append-only. -/
theorem decode_append_only (maxOut : Nat) (acc out : List Byte) (ops : List Lz4Op)
    (h : decodeLz4Aux maxOut acc ops = some out) :
    ∃ suf : List Byte, acc ++ suf = out := by
  induction ops generalizing acc with
  | nil =>
    dsimp only [decodeLz4Aux] at h
    by_cases hfit : acc.length ≤ maxOut
    · rw [ite_eq_left hfit] at h
      have hout := Option.some.inj h
      subst hout
      exact ⟨[], List.append_nil acc⟩
    · rw [ite_eq_right hfit] at h
      cases h
  | cons op rest ih =>
    dsimp only [decodeLz4Aux] at h
    cases hs : decodeLz4Step maxOut acc op with
    | none =>
      rw [hs] at h
      cases h
    | some acc' =>
      rw [hs] at h
      obtain ⟨s1, hs1⟩ := decodeLz4Step_append_only maxOut acc acc' op hs
      obtain ⟨s2, hs2⟩ := ih acc' h
      refine ⟨s1 ++ s2, ?_⟩
      rw [← List.append_assoc, hs1, hs2]

/-- Single-literal round-trip: `decodeLz4Bounded maxOut (encodeLiteral payload) = some payload`. -/
theorem decode_encode_literal_roundtrip (maxOut : Nat) (payload : List Byte)
    (hfit : payload.length ≤ maxOut) :
    decodeLz4Bounded maxOut (encodeLiteral payload) = some payload := by
  dsimp only [decodeLz4Bounded, encodeLiteral, decodeLz4Aux, decodeLz4Step]
  have h0 : ([] : List Byte).length + payload.length ≤ maxOut := by
    simp only [List.length_nil, Nat.zero_add]
    exact hfit
  rw [ite_eq_left h0]
  simp only [List.nil_append, hfit, ↓reduceIte]

/-- Encoding a literal payload strictly larger than `maxOut` is rejected. -/
theorem decode_encode_literal_oversize_rejected (maxOut : Nat) (payload : List Byte)
    (hover : maxOut < payload.length) :
    decodeLz4Bounded maxOut (encodeLiteral payload) = none := by
  dsimp only [decodeLz4Bounded, encodeLiteral, decodeLz4Aux, decodeLz4Step]
  have hbad : ¬ (([] : List Byte).length + payload.length ≤ maxOut) := by
    simp only [List.length_nil, Nat.zero_add]
    omega
  rw [ite_eq_right hbad]

private theorem decode_lit_segments_aux (maxOut : Nat) (acc : List Byte)
    (segs : List (List Byte))
    (hfit : acc.length + (concatBytes segs).length ≤ maxOut) :
    decodeLz4Aux maxOut acc (encodeLitSegments segs) = some (acc ++ concatBytes segs) := by
  induction segs generalizing acc with
  | nil =>
    simp only [encodeLitSegments, List.map_nil, decodeLz4Aux, concatBytes, List.append_nil]
    simp only [concatBytes, List.length_nil, Nat.add_zero] at hfit
    rw [ite_eq_left hfit]
  | cons seg rest ih =>
    simp only [encodeLitSegments, List.map_cons, decodeLz4Aux, decodeLz4Step]
    simp only [concatBytes, List.length_append] at hfit
    have hstep : acc.length + seg.length ≤ maxOut := by omega
    rw [ite_eq_left hstep]
    dsimp only
    have hrem : (acc ++ seg).length + (concatBytes rest).length ≤ maxOut := by
      rw [List.length_append]
      omega
    have hres := ih (acc ++ seg) hrem
    rw [List.append_assoc] at hres
    exact hres

/-- Multi-segment literal round-trip for any chunking fitting within `maxOut`. -/
theorem decode_encode_lit_segments_roundtrip (maxOut : Nat) (segs : List (List Byte))
    (hfit : (concatBytes segs).length ≤ maxOut) :
    decodeLz4Bounded maxOut (encodeLitSegments segs) = some (concatBytes segs) := by
  unfold decodeLz4Bounded
  have h := decode_lit_segments_aux maxOut [] segs (by
    simp only [List.length_nil, Nat.zero_add]
    exact hfit)
  simpa only [List.nil_append] using h

/-- A zero-offset back-reference token is always rejected at the step level. -/
theorem decode_zero_offset_step_rejected (maxOut : Nat) (acc : List Byte) (len : Nat) :
    decodeLz4Step maxOut acc (.copyMatch 0 len) = none := by
  dsimp only [decodeLz4Step]
  have hbad : ((0 == 0) || decide (0 > acc.length) || decide (acc.length + len > maxOut)) = true := by
    simp only [beq_self_eq_true, Bool.true_or]
  rw [ite_eq_left hbad]

/-- A zero-offset back-reference anywhere in a stream causes decoding to return `none`. -/
theorem decode_zero_offset_rejected (maxOut : Nat) (acc : List Byte) (len : Nat)
    (rest : List Lz4Op) :
    decodeLz4Aux maxOut acc (.copyMatch 0 len :: rest) = none := by
  dsimp only [decodeLz4Aux]
  rw [decode_zero_offset_step_rejected]

/-- An out-of-bounds back-reference (`offset > acc.length`) is always rejected at the step level. -/
theorem decode_oob_offset_step_rejected (maxOut : Nat) (acc : List Byte) (offset len : Nat)
    (hoob : acc.length < offset) :
    decodeLz4Step maxOut acc (.copyMatch offset len) = none := by
  dsimp only [decodeLz4Step]
  have hgt : decide (offset > acc.length) = true := decide_eq_true hoob
  have hbad :
      ((offset == 0) || decide (offset > acc.length) || decide (acc.length + len > maxOut)) =
        true := by
    rw [hgt]
    simp only [Bool.or_true, Bool.true_or]
  rw [ite_eq_left hbad]

/-- An out-of-bounds back-reference anywhere in a stream causes decoding to return `none`. -/
theorem decode_oob_offset_rejected (maxOut : Nat) (acc : List Byte) (offset len : Nat)
    (rest : List Lz4Op) (hoob : acc.length < offset) :
    decodeLz4Aux maxOut acc (.copyMatch offset len :: rest) = none := by
  dsimp only [decodeLz4Aux]
  rw [decode_oob_offset_step_rejected maxOut acc offset len hoob]

/-- A back-reference whose declared length would exceed `maxOut` is rejected immediately. -/
theorem decode_match_bomb_rejected (maxOut : Nat) (acc : List Byte) (offset len : Nat)
    (rest : List Lz4Op) (hbomb : maxOut < acc.length + len) :
    decodeLz4Aux maxOut acc (.copyMatch offset len :: rest) = none := by
  dsimp only [decodeLz4Aux, decodeLz4Step]
  have hgt : decide (acc.length + len > maxOut) = true := decide_eq_true hbomb
  have hbad :
      ((offset == 0) || decide (offset > acc.length) || decide (acc.length + len > maxOut)) =
        true := by
    rw [hgt]
    simp only [Bool.or_true]
  rw [ite_eq_left hbad]

/-- Framed wire payload selecting either raw bytes or LZ4-compressed tokens. -/
inductive WireFrame where
  | raw (payload : List Byte)
  | lz4 (rawLen compressedLen : Nat) (ops : List Lz4Op)
  deriving DecidableEq, Repr

/-- Wire byte length charged to a frame. -/
def frameWireLen : WireFrame → Nat
  | .raw payload => payload.length
  | .lz4 _ compressedLen _ => compressedLen

/-- Choose LZ4 only when `compressedLen < payload.length` and bounded decode reproduces `payload`;
otherwise fall back to raw bytes. -/
def encodeFrame (maxOut : Nat) (payload : List Byte) (ops : List Lz4Op)
    (compressedLen : Nat) : WireFrame :=
  if compressedLen < payload.length then
    match decodeLz4Bounded maxOut ops with
    | some out =>
      if out == payload then .lz4 payload.length compressedLen ops
      else .raw payload
    | none => .raw payload
  else
    .raw payload

/-- Decode a framed wire payload under strict ceiling `maxOut`. -/
def decodeFrame (maxOut : Nat) : WireFrame → Option (List Byte)
  | .raw payload =>
    if payload.length ≤ maxOut then some payload else none
  | .lz4 rawLen _ ops =>
    match decodeLz4Bounded maxOut ops with
    | some out => if out.length == rawLen then some out else none
    | none => none

/-- Framed encode followed by decode recovers the exact payload whenever `payload.length ≤ maxOut`. -/
theorem decodeFrame_encodeFrame_exact (maxOut : Nat) (payload : List Byte)
    (ops : List Lz4Op) (compressedLen : Nat) (hfit : payload.length ≤ maxOut) :
    decodeFrame maxOut (encodeFrame maxOut payload ops compressedLen) = some payload := by
  unfold encodeFrame
  by_cases hlt : compressedLen < payload.length
  · rw [ite_eq_left hlt]
    cases hd : decodeLz4Bounded maxOut ops with
    | none =>
      simp only [decodeFrame]
      rw [ite_eq_left hfit]
    | some out =>
      dsimp only
      by_cases heq : (out == payload) = true
      · rw [ite_eq_left heq]
        have hout : out = payload := eq_of_beq heq
        subst hout
        simp only [decodeFrame, hd, beq_self_eq_true, ↓reduceIte]
      · rw [ite_eq_right heq]
        simp only [decodeFrame]
        rw [ite_eq_left hfit]
  · rw [ite_eq_right hlt]
    simp only [decodeFrame]
    rw [ite_eq_left hfit]

/-- Framed encoding never increases payload wire length over raw transmission. -/
theorem encodeFrame_never_expands (maxOut : Nat) (payload : List Byte)
    (ops : List Lz4Op) (compressedLen : Nat) :
    frameWireLen (encodeFrame maxOut payload ops compressedLen) ≤ payload.length := by
  unfold encodeFrame
  by_cases hlt : compressedLen < payload.length
  · rw [ite_eq_left hlt]
    cases decodeLz4Bounded maxOut ops with
    | none => exact Nat.le_refl _
    | some out =>
      dsimp only
      by_cases heq : (out == payload) = true
      · rw [ite_eq_left heq]
        exact Nat.le_of_lt hlt
      · rw [ite_eq_right heq]
        exact Nat.le_refl _
  · rw [ite_eq_right hlt]
    exact Nat.le_refl _

/-- When compressed size is not strictly smaller than raw, `encodeFrame` falls back to `.raw`. -/
theorem encodeFrame_falls_back_to_raw (maxOut : Nat) (payload : List Byte)
    (ops : List Lz4Op) (compressedLen : Nat) (hge : payload.length ≤ compressedLen) :
    encodeFrame maxOut payload ops compressedLen = .raw payload := by
  unfold encodeFrame
  rw [ite_eq_right (by omega)]

/-- Strict wire savings select the `.lz4` frame whenever bounded decode reproduces `payload`. -/
theorem encodeFrame_uses_lz4_strict_saving (maxOut : Nat) (payload : List Byte)
    (ops : List Lz4Op) (compressedLen : Nat)
    (hlt : compressedLen < payload.length)
    (hdec : decodeLz4Bounded maxOut ops = some payload) :
    encodeFrame maxOut payload ops compressedLen = .lz4 payload.length compressedLen ops ∧
      frameWireLen (encodeFrame maxOut payload ops compressedLen) < payload.length := by
  have henc :
      encodeFrame maxOut payload ops compressedLen = .lz4 payload.length compressedLen ops := by
    unfold encodeFrame
    rw [ite_eq_left hlt, hdec]
    dsimp only
    rw [ite_eq_left (beq_self_eq_true payload)]
  exact ⟨henc, by rw [henc]; exact hlt⟩

/-- Any successful `decodeFrame` obeys `out.length ≤ maxOut`. -/
theorem decodeFrame_maxOut_bound (maxOut : Nat) (f : WireFrame) (out : List Byte)
    (h : decodeFrame maxOut f = some out) :
    out.length ≤ maxOut := by
  cases f with
  | raw payload =>
    dsimp only [decodeFrame] at h
    by_cases hfit : payload.length ≤ maxOut
    · rw [ite_eq_left hfit] at h
      have hout := Option.some.inj h
      subst hout
      exact hfit
    · rw [ite_eq_right hfit] at h
      cases h
  | lz4 rawLen _ ops =>
    dsimp only [decodeFrame] at h
    cases hd : decodeLz4Bounded maxOut ops with
    | none =>
      rw [hd] at h
      cases h
    | some decoded =>
      rw [hd] at h
      dsimp only at h
      by_cases hlen : (decoded.length == rawLen) = true
      · rw [ite_eq_left hlen] at h
        have hout := Option.some.inj h
        subst hout
        exact decode_maxOut_strict_bound maxOut ops decoded hd
      · rw [ite_eq_right hlen] at h
        cases h

/-- Any successful `.lz4` frame decode matches the declared `rawLen` exactly. -/
theorem decodeFrame_lz4_length_exact (maxOut rawLen compressedLen : Nat)
    (ops : List Lz4Op) (out : List Byte)
    (h : decodeFrame maxOut (.lz4 rawLen compressedLen ops) = some out) :
    out.length = rawLen := by
  dsimp only [decodeFrame] at h
  cases hd : decodeLz4Bounded maxOut ops with
  | none =>
    rw [hd] at h
    cases h
  | some decoded =>
    rw [hd] at h
    dsimp only at h
    by_cases hlen : (decoded.length == rawLen) = true
    · rw [ite_eq_left hlen] at h
      have hout := Option.some.inj h
      subst hout
      exact eq_of_beq hlen
    · rw [ite_eq_right hlen] at h
      cases h

-- Concrete overlapping RLE match and zero-offset rejection witnesses.
private example :
    let rleOps : List Lz4Op := [.lit [65], .copyMatch 1 4]
    decodeLz4Bounded 10 rleOps = some [65, 65, 65, 65, 65] ∧
      decodeLz4Bounded 4 rleOps = none ∧
      decodeLz4Bounded 10 [.lit [65], .copyMatch 0 2] = none ∧
      decodeLz4Bounded 10 [.lit [65], .copyMatch 2 1] = none := by
  decide

/-! ## 2. K-ary `--treewidth` (`K ≥ 1`) broadcast tree topology -/

/-- Parent rank of `i > 0` in a K-ary broadcast tree (`none` for root `0` or `K = 0`). -/
def parentOf (K i : Nat) : Option Nat :=
  if 1 ≤ K ∧ 0 < i then some ((i - 1) / K) else none

/-- Auxiliary builder collecting children `p * K + j + 1 < N` for `start ≤ j < start + count`. -/
def childrenAux (K N p start : Nat) : Nat → List Nat
  | 0 => []
  | count + 1 =>
    let c := p * K + start + 1
    if c < N then c :: childrenAux K N p (start + 1) count
    else childrenAux K N p (start + 1) count

/-- Direct children of node `p` inside an `N`-node K-ary broadcast tree. -/
def childrenOf (K N p : Nat) : List Nat :=
  childrenAux K N p 0 K

/-- Maximum number of nodes reachable from root `0` in at most `d` hops with treewidth `K`. -/
def maxNodesAtDepth (K : Nat) : Nat → Nat
  | 0 => 1
  | d + 1 => 1 + K * maxNodesAtDepth K d

/-- Bounded-hop walk toward root `0` following `parentOf K`. -/
def reachesRoot (K : Nat) : Nat → Nat → Bool
  | 0, i => i == 0
  | fuel + 1, i =>
    if i == 0 then true
    else
      match parentOf K i with
      | none => false
      | some p => reachesRoot K fuel p

private theorem mul_add_div_eq (p K j : Nat) (hj : j < K) :
    (p * K + j) / K = p := by
  have hK : 0 < K := Nat.lt_of_le_of_lt (Nat.zero_le j) hj
  have hdecomp : K * ((p * K + j) / K) + (p * K + j) % K = p * K + j :=
    Nat.div_add_mod (p * K + j) K
  have hmod : (p * K + j) % K < K := Nat.mod_lt (p * K + j) hK
  have hcomm : p * K = K * p := Nat.mul_comm p K
  by_cases hlt : (p * K + j) / K < p
  · have hle : (p * K + j) / K + 1 ≤ p := hlt
    have hmul : K * ((p * K + j) / K + 1) ≤ K * p := Nat.mul_le_mul_left K hle
    rw [Nat.mul_add, Nat.mul_one] at hmul
    omega
  · by_cases hgt : p < (p * K + j) / K
    · have hle : p + 1 ≤ (p * K + j) / K := hgt
      have hmul : K * (p + 1) ≤ K * ((p * K + j) / K) := Nat.mul_le_mul_left K hle
      rw [Nat.mul_add, Nat.mul_one] at hmul
      omega
    · omega

private theorem div_lt_of_lt_mul_left {a b c : Nat} (h : a < b * c) : a / b < c := by
  by_cases hc : c ≤ a / b
  · have h1 : b * c ≤ b * (a / b) := Nat.mul_le_mul_left b hc
    have h2 : b * (a / b) ≤ a := Nat.mul_div_le a b
    omega
  · omega

private theorem childrenAux_length_le (K N p start count : Nat) :
    (childrenAux K N p start count).length ≤ count := by
  induction count generalizing start with
  | zero => simp only [childrenAux, List.length_nil]; exact Nat.le_refl _
  | succ n ih =>
    unfold childrenAux
    dsimp only
    by_cases hlt : p * K + start + 1 < N
    · rw [ite_eq_left hlt, List.length_cons]
      have h := ih (start + 1)
      omega
    · rw [ite_eq_right hlt]
      have h := ih (start + 1)
      omega

private theorem mem_childrenAux_iff (K N p start count i : Nat) :
    i ∈ childrenAux K N p start count ↔
      ∃ j, start ≤ j ∧ j < start + count ∧ i = p * K + j + 1 ∧ i < N := by
  induction count generalizing start with
  | zero =>
    simp only [childrenAux, List.not_mem_nil, false_iff]
    rintro ⟨j, hlo, hhi, _, _⟩
    omega
  | succ n ih =>
    unfold childrenAux
    dsimp only
    by_cases hlt : p * K + start + 1 < N
    · rw [ite_eq_left hlt, List.mem_cons, ih (start + 1)]
      constructor
      · intro h
        cases h with
        | inl heq =>
          exact ⟨start, Nat.le_refl _, by omega, heq, by rw [heq]; exact hlt⟩
        | inr htail =>
          obtain ⟨j, hlo, hhi, heq, hlti⟩ := htail
          exact ⟨j, by omega, by omega, heq, hlti⟩
      · rintro ⟨j, hlo, hhi, heq, hlti⟩
        by_cases hj : j = start
        · subst hj
          exact Or.inl heq
        · exact Or.inr ⟨j, by omega, by omega, heq, hlti⟩
    · rw [ite_eq_right hlt, ih (start + 1)]
      constructor
      · rintro ⟨j, hlo, hhi, heq, hlti⟩
        exact ⟨j, by omega, by omega, heq, hlti⟩
      · rintro ⟨j, hlo, hhi, heq, hlti⟩
        by_cases hj : j = start
        · subst hj
          rw [heq] at hlti
          exact absurd hlti hlt
        · exact ⟨j, by omega, by omega, heq, hlti⟩

private theorem childrenAux_nodup (K N p start count : Nat) :
    (childrenAux K N p start count).Nodup := by
  induction count generalizing start with
  | zero => exact List.nodup_nil
  | succ n ih =>
    unfold childrenAux
    dsimp only
    by_cases hlt : p * K + start + 1 < N
    · rw [ite_eq_left hlt]
      refine List.nodup_cons.mpr ⟨?_, ih (start + 1)⟩
      intro hmem
      obtain ⟨j, hlo, _, heq, _⟩ := (mem_childrenAux_iff K N p (start + 1) n _).mp hmem
      omega
    · rw [ite_eq_right hlt]
      exact ih (start + 1)

/-- Strict parent descent: every non-root node has parent strictly smaller than itself (no loops). -/
theorem parent_strict_descent (K i p : Nat) (h : parentOf K i = some p) : p < i := by
  unfold parentOf at h
  by_cases hcond : 1 ≤ K ∧ 0 < i
  · rw [ite_eq_left hcond] at h
    have hp := Option.some.inj h
    subst hp
    have hdiv := Nat.div_le_self (i - 1) K
    omega
  · rw [ite_eq_right hcond] at h
    cases h

/-- Every non-root node has at most one parent. -/
theorem parent_unique (K i p q : Nat)
    (hp : parentOf K i = some p) (hq : parentOf K i = some q) :
    p = q := by
  rw [hp] at hq
  exact Option.some.inj hq

/-- Root rank `0` has no parent. -/
theorem parent_zero_none (K : Nat) : parentOf K 0 = none := by
  unfold parentOf
  rw [ite_eq_right (by omega)]

/-- Treewidth `0` yields no parent edge. -/
theorem parent_zero_width_none (i : Nat) : parentOf 0 i = none := by
  unfold parentOf
  rw [ite_eq_right (by omega)]

/-- Fan-out degree bound: every node has at most `K` direct children. -/
theorem children_fanout_bound (K N p : Nat) :
    (childrenOf K N p).length ≤ K :=
  childrenAux_length_le K N p 0 K

/-- Each node's direct child list contains no duplicates. -/
theorem children_nodup (K N p : Nat) :
    (childrenOf K N p).Nodup :=
  childrenAux_nodup K N p 0 K

/-- Unique parent-child bijection: `i ∈ childrenOf K N p ↔ 0 < i ∧ i < N ∧ parentOf K i = some p`. -/
theorem children_parent_bijection (K N p i : Nat) (hK : 1 ≤ K) :
    i ∈ childrenOf K N p ↔ 0 < i ∧ i < N ∧ parentOf K i = some p := by
  unfold childrenOf
  rw [mem_childrenAux_iff]
  constructor
  · rintro ⟨j, _, hjLt, heq, hltN⟩
    have hjK : j < K := by omega
    have hiPos : 0 < i := by omega
    refine ⟨hiPos, hltN, ?_⟩
    unfold parentOf
    rw [ite_eq_left ⟨hK, hiPos⟩]
    have hsub : i - 1 = p * K + j := by omega
    rw [hsub, mul_add_div_eq p K j hjK]
  · rintro ⟨hiPos, hltN, hpar⟩
    unfold parentOf at hpar
    rw [ite_eq_left ⟨hK, hiPos⟩] at hpar
    have hp : (i - 1) / K = p := Option.some.inj hpar
    have hKPos : 0 < K := by omega
    have hmodLt : (i - 1) % K < K := Nat.mod_lt (i - 1) hKPos
    have hdecomp : K * ((i - 1) / K) + (i - 1) % K = i - 1 := Nat.div_add_mod (i - 1) K
    have hiEq : i = p * K + (i - 1) % K + 1 := by
      rw [hp] at hdecomp
      rw [Nat.mul_comm p K]
      omega
    exact ⟨(i - 1) % K, Nat.zero_le _, by omega, hiEq, hltN⟩

/-- Distinct parent ranks own disjoint child lists. -/
theorem children_disjoint_parents (K N p q i : Nat) (hK : 1 ≤ K) (hne : p ≠ q)
    (hp : i ∈ childrenOf K N p) :
    i ∉ childrenOf K N q := by
  intro hq
  have hpPar := ((children_parent_bijection K N p i hK).mp hp).2.2
  have hqPar := ((children_parent_bijection K N q i hK).mp hq).2.2
  exact hne (parent_unique K i p q hpPar hqPar)

/-- Every child rank is strictly larger than its parent rank. -/
theorem children_gt_parent (K N p i : Nat) (hK : 1 ≤ K)
    (hmem : i ∈ childrenOf K N p) :
    p < i :=
  parent_strict_descent K i p ((children_parent_bijection K N p i hK).mp hmem).2.2

/-- Every non-root rank `0 < i < N` is covered by a strictly smaller in-range parent. -/
theorem broadcast_parent_covered (K N i : Nat) (hK : 1 ≤ K)
    (hiPos : 0 < i) (hiLt : i < N) :
    ∃ p, p < i ∧ p < N ∧ i ∈ childrenOf K N p ∧ parentOf K i = some p := by
  have hpar : parentOf K i = some ((i - 1) / K) := by
    unfold parentOf
    rw [ite_eq_left ⟨hK, hiPos⟩]
  have hdesc : (i - 1) / K < i := parent_strict_descent K i ((i - 1) / K) hpar
  refine ⟨(i - 1) / K, hdesc, Nat.lt_trans hdesc hiLt, ?_, hpar⟩
  exact (children_parent_bijection K N ((i - 1) / K) i hK).mpr ⟨hiPos, hiLt, hpar⟩

/-- Exact depth reachability: every rank `i < maxNodesAtDepth K d` reaches root `0` in `≤ d` hops. -/
theorem reachesRoot_of_lt_maxNodes (K d i : Nat) (hK : 1 ≤ K)
    (hbound : i < maxNodesAtDepth K d) :
    reachesRoot K d i = true := by
  induction d generalizing i with
  | zero =>
    simp only [maxNodesAtDepth] at hbound
    have hi0 : i = 0 := by omega
    subst hi0
    simp only [reachesRoot, beq_self_eq_true]
  | succ d ih =>
    unfold reachesRoot
    by_cases hi0 : (i == 0) = true
    · rw [ite_eq_left hi0]
    · rw [ite_eq_right hi0]
      have hiPos : 0 < i := by
        have hne : i ≠ 0 := fun h => hi0 (by rw [h]; exact beq_self_eq_true 0)
        omega
      have hpar : parentOf K i = some ((i - 1) / K) := by
        unfold parentOf
        rw [ite_eq_left ⟨hK, hiPos⟩]
      rw [hpar]
      simp only [maxNodesAtDepth] at hbound
      have hsub : i - 1 < K * maxNodesAtDepth K d := by omega
      exact ih ((i - 1) / K) (div_lt_of_lt_mul_left hsub)

/-- Full broadcast-tree reachability: when `N ≤ maxNodesAtDepth K d`, every rank `i < N`
reaches root `0` within `d` hops. -/
theorem reachesRoot_all_below (K N d i : Nat) (hK : 1 ≤ K)
    (hcap : N ≤ maxNodesAtDepth K d) (hi : i < N) :
    reachesRoot K d i = true :=
  reachesRoot_of_lt_maxNodes K d i hK (Nat.lt_of_lt_of_le hi hcap)

/-- Linear hop fallback: every rank `i ≤ fuel` reaches root `0` in at most `fuel` hops. -/
theorem reachesRoot_linear_bound (K fuel i : Nat) (hK : 1 ≤ K) (hle : i ≤ fuel) :
    reachesRoot K fuel i = true := by
  induction fuel generalizing i with
  | zero =>
    have hi0 : i = 0 := by omega
    subst hi0
    simp only [reachesRoot, beq_self_eq_true]
  | succ f ih =>
    unfold reachesRoot
    by_cases hi0 : (i == 0) = true
    · rw [ite_eq_left hi0]
    · rw [ite_eq_right hi0]
      have hiPos : 0 < i := by
        have hne : i ≠ 0 := fun h => hi0 (by rw [h]; exact beq_self_eq_true 0)
        omega
      have hpar : parentOf K i = some ((i - 1) / K) := by
        unfold parentOf
        rw [ite_eq_left ⟨hK, hiPos⟩]
      rw [hpar]
      have hdiv : (i - 1) / K ≤ i - 1 := Nat.div_le_self (i - 1) K
      exact ih ((i - 1) / K) (by omega)

/-- `maxNodesAtDepth K` is strictly positive for all `K` and `d`. -/
theorem maxNodesAtDepth_pos (K d : Nat) : 0 < maxNodesAtDepth K d := by
  cases d with
  | zero => simp only [maxNodesAtDepth]; omega
  | succ _ => simp only [maxNodesAtDepth]; omega

/-- `maxNodesAtDepth K` is monotone in depth when `1 ≤ K`. -/
theorem maxNodesAtDepth_mono (K d1 d2 : Nat) (hK : 1 ≤ K) (hle : d1 ≤ d2) :
    maxNodesAtDepth K d1 ≤ maxNodesAtDepth K d2 := by
  induction hle with
  | refl => exact Nat.le_refl _
  | @step m _ ih =>
    simp only [maxNodesAtDepth]
    have hmul : 1 * maxNodesAtDepth K m ≤ K * maxNodesAtDepth K m :=
      Nat.mul_le_mul_right (maxNodesAtDepth K m) hK
    rw [Nat.one_mul] at hmul
    omega

/-- Extra hop fuel preserves root reachability. -/
theorem reachesRoot_mono (K d1 d2 i : Nat) (hreach : reachesRoot K d1 i = true) (hle : d1 ≤ d2) :
    reachesRoot K d2 i = true := by
  induction d1 generalizing d2 i with
  | zero =>
    simp only [reachesRoot, beq_iff_eq] at hreach
    subst hreach
    cases d2 with
    | zero => simp only [reachesRoot, beq_self_eq_true]
    | succ _ =>
      simp only [reachesRoot, beq_self_eq_true, ↓reduceIte]
  | succ m ih =>
    cases d2 with
    | zero => omega
    | succ n =>
      unfold reachesRoot at hreach ⊢
      by_cases hi0 : (i == 0) = true
      · rw [ite_eq_left hi0]
      · rw [ite_eq_right hi0] at hreach ⊢
        cases hpar : parentOf K i with
        | none =>
          rw [hpar] at hreach
          cases hreach
        | some p =>
          rw [hpar] at hreach
          dsimp only at hreach ⊢
          exact ih n p hreach (by omega)

-- Concrete width-2, 7-node broadcast tree witness (exact depth 2).
private example :
    childrenOf 2 7 0 = [1, 2] ∧
      childrenOf 2 7 1 = [3, 4] ∧
      childrenOf 2 7 2 = [5, 6] ∧
      maxNodesAtDepth 2 2 = 7 ∧
      reachesRoot 2 2 6 = true ∧
      reachesRoot 2 1 6 = false := by
  decide

end Purr.Lz4AndTreeBcast
