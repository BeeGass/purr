/-!
# Bounded wire serializer, store `Batch::absorb`, and `squeue` listing optimizations

Models and verifies three systems optimizations:
1. Single-flavor `Bounded` wire serialization (`crates/net/src/wire.rs`):
   - `encodeRawWithin_eq_unbounded`: exact byte equivalence with unbounded serialization
     whenever serialized payload length `≤ most`.
   - `encodeRawWithin_rollback_exact`: atomic rollback to the original prefix `out` on
     overflow even after earlier chunks wrote partial bytes into the buffer.
   - `encodeWithin_ok`, `encodeWithin_rollback_exact`, `encodeWithin_malformed_rollback`:
     4-byte little-endian frame header accounting and rollback (including header bytes).
2. Store `Batch::absorb` offset-shifting associativity (`crates/store/src/writer.rs`):
   - `absorb_wellFormed`, `absorb_assoc`, `absorb_preserves_left_range`,
     `absorb_preserves_right_range`, `absorb_preserves_right_blob`, `absorb_foldl_assoc`,
     and `absorb_foldl_append` for coalesced commit batches sharing a fixed header `prefixLen`.
3. `squeue` listing fast paths (`crates/cli/src/{text.rs,facts.rs}`,
   `crates/cli/src/squeue/print.rs`):
   - `ascii_printable_no_control`, `utf8EncodeChar_printable_non_control`, and
     `safeChars_eq_replacedControl` (plus negative witnesses `0x1b`, `0x7f`, `0x00`, `0x85`).
   - `partitionsCow_eq_intercalate`, `partitionsCow_lookup_eq_intercalate`, and
     `partitionsLoop_eq_intercalate` for non-empty names (plus empty-name counterexample).
   - `cmpTiebreak` and `cmpRow` strict-weak-order laws (`cmpRow_irrefl`, `cmpRow_asym`,
     `cmpRow_trans`, `cmpRow_trichot_distinct_jobId`) and `cmpRow_fast3_eq_general`.
-/

namespace Purr.WireAndQueueOpt

/-! ## 1. Single-flavor `Bounded` wire serializer (`crates/net/src/wire.rs`) -/

/-- Byte sequence matching `Vec<u8>` / `&[u8]`. -/
abbrev Bytes := List UInt8

/-- Wire framing errors matching `crates/net/src/wire.rs::WireError`. -/
inductive WireError where
  | tooLong (most : Nat)
  | malformed
  deriving DecidableEq, Repr

/-- Abstract chunk/failure trace emitted by a `postcard` serializer. -/
inductive SerStep where
  | chunk (bytes : Bytes)
  | fail
  deriving DecidableEq, Repr

/-- A serializer execution trace. -/
abbrev SerProgram := List SerStep

/-- Internal error from `Bounded::try_extend` or serializer failure. -/
inductive BoundedErr where
  | bufferFull
  | malformed
  deriving DecidableEq, Repr

/-- Pure payload emitted by a failing-free serializer trace, or `none` if it fails. -/
def payloadOf : SerProgram → Option Bytes
  | [] => some []
  | .chunk bs :: rest => (payloadOf rest).map (bs ++ ·)
  | .fail :: _ => none

/-- Unbounded `ExtendFlavor` / `toStdVec` execution. -/
def runUnbounded : SerProgram → Bytes → Option Bytes
  | [], out => some out
  | .chunk bs :: rest, out => runUnbounded rest (out ++ bs)
  | .fail :: _, _ => none

/-- Unbounded serialization equals appending `payloadOf` to `out`. -/
theorem runUnbounded_eq_append (prog : SerProgram) (out : Bytes) :
    runUnbounded prog out = (payloadOf prog).map (out ++ ·) := by
  induction prog generalizing out with
  | nil => simp [runUnbounded, payloadOf]
  | cons step rest ih =>
    cases step with
    | fail => simp [runUnbounded, payloadOf]
    | chunk bs =>
      simp only [runUnbounded, payloadOf, ih (out ++ bs)]
      cases h : payloadOf rest with
      | none => simp
      | some tail => simp [List.append_assoc]

/-- Bounded serializer returning the (possibly partially extended) buffer and status,
matching `Bounded::try_extend` in `crates/net/src/wire.rs`. -/
def runBounded (prog : SerProgram) (out : Bytes) (endPos : Nat) :
    Bytes × Except BoundedErr Unit :=
  match prog with
  | [] => (out, .ok ())
  | .chunk bs :: rest =>
    if bs.length > endPos - out.length then
      (out, .error .bufferFull)
    else
      runBounded rest (out ++ bs) endPos
  | .fail :: _ => (out, .error .malformed)

/-- `runBounded` only ever appends bytes to `out`; the original prefix is untouched. -/
theorem runBounded_preserves_prefix (prog : SerProgram) (out : Bytes) (endPos : Nat) :
    ∃ extra : Bytes, (runBounded prog out endPos).1 = out ++ extra := by
  induction prog generalizing out with
  | nil => exact ⟨[], by simp [runBounded]⟩
  | cons step rest ih =>
    cases step with
    | fail => exact ⟨[], by simp [runBounded]⟩
    | chunk bs =>
      simp only [runBounded]
      split
      · exact ⟨[], by simp⟩
      · obtain ⟨extra, hex⟩ := ih (out ++ bs)
        exact ⟨bs ++ extra, by rw [hex, List.append_assoc]⟩

/-- When total payload fits within `endPos`, `runBounded` matches unbounded append. -/
theorem runBounded_ok_of_le (prog : SerProgram) (out payload : Bytes) (endPos : Nat)
    (hp : payloadOf prog = some payload)
    (hle : out.length + payload.length ≤ endPos) :
    runBounded prog out endPos = (out ++ payload, .ok ()) := by
  induction prog generalizing out payload with
  | nil =>
    simp [payloadOf] at hp
    subst hp
    simp [runBounded]
  | cons step rest ih =>
    cases step with
    | fail => simp [payloadOf] at hp
    | chunk bs =>
      simp only [payloadOf] at hp
      cases hr : payloadOf rest with
      | none => simp [hr] at hp
      | some tail =>
        simp [hr] at hp
        subst hp
        simp only [List.length_append] at hle
        have hfit : ¬ (bs.length > endPos - out.length) := by omega
        simp only [runBounded, ite_eq_right hfit]
        have hnext : (out ++ bs).length + tail.length ≤ endPos := by
          simp only [List.length_append]
          omega
        simpa [List.append_assoc] using ih (out ++ bs) tail hr hnext

/-- When total payload exceeds `endPos` (starting at `out.length ≤ endPos`), `runBounded` fails
with `bufferFull`. -/
theorem runBounded_bufferFull_of_gt (prog : SerProgram) (out payload : Bytes) (endPos : Nat)
    (hp : payloadOf prog = some payload)
    (hstart : out.length ≤ endPos)
    (hgt : endPos < out.length + payload.length) :
    (runBounded prog out endPos).2 = .error .bufferFull := by
  induction prog generalizing out payload with
  | nil =>
    simp [payloadOf] at hp
    subst hp
    simp at hgt
    omega
  | cons step rest ih =>
    cases step with
    | fail => simp [payloadOf] at hp
    | chunk bs =>
      simp only [payloadOf] at hp
      cases hr : payloadOf rest with
      | none => simp [hr] at hp
      | some tail =>
        simp [hr] at hp
        subst hp
        simp only [List.length_append] at hgt
        simp only [runBounded]
        by_cases hfull : bs.length > endPos - out.length
        · simp [hfull]
        · rw [ite_eq_right hfull]
          have hnextStart : (out ++ bs).length ≤ endPos := by
            simp only [List.length_append]
            omega
          have hnext : endPos < (out ++ bs).length + tail.length := by
            simp only [List.length_append]
            omega
          exact ih (out ++ bs) tail hr hnextStart hnext

/-- Model of `crates/net/src/wire.rs::encode_raw_within`. -/
def encodeRawWithin (prog : SerProgram) (out : Bytes) (most : Nat) :
    Bytes × Except WireError Unit :=
  let start := out.length
  let res := runBounded prog out (start + most)
  match res.2 with
  | .ok () => (res.1, .ok ())
  | .error .bufferFull => (res.1.take start, .error (.tooLong most))
  | .error .malformed => (res.1.take start, .error .malformed)

/-- Whenever payload length `≤ most`, `encodeRawWithin` succeeds and produces the exact
same buffer `out ++ payload` as unbounded serialization. -/
theorem encodeRawWithin_eq_unbounded (prog : SerProgram) (out payload : Bytes) (most : Nat)
    (hp : payloadOf prog = some payload)
    (hle : payload.length ≤ most) :
    encodeRawWithin prog out most = (out ++ payload, .ok ()) ∧
      runUnbounded prog out = some (out ++ payload) := by
  constructor
  · have hrun := runBounded_ok_of_le prog out payload (out.length + most) hp (by omega)
    simp [encodeRawWithin, hrun]
  · rw [runUnbounded_eq_append, hp]
    rfl

/-- Whenever payload length `> most`, `encodeRawWithin` returns `tooLong most` and
truncates back to the exact original prefix `out` (zero partial bytes leaked). -/
theorem encodeRawWithin_rollback_exact (prog : SerProgram) (out payload : Bytes) (most : Nat)
    (hp : payloadOf prog = some payload)
    (hgt : most < payload.length) :
    encodeRawWithin prog out most = (out, .error (.tooLong most)) := by
  have herr := runBounded_bufferFull_of_gt prog out payload (out.length + most) hp
    (Nat.le_add_right _ _) (by omega)
  obtain ⟨extra, hex⟩ := runBounded_preserves_prefix prog out (out.length + most)
  simp only [encodeRawWithin, herr, hex, List.take_left]

/-- Any serializer `malformed` error also rolls `out` back exactly. -/
theorem encodeRawWithin_malformed_rollback (prog : SerProgram) (out : Bytes) (most : Nat)
    (hmal : (runBounded prog out (out.length + most)).2 = .error .malformed) :
    encodeRawWithin prog out most = (out, .error .malformed) := by
  obtain ⟨extra, hex⟩ := runBounded_preserves_prefix prog out (out.length + most)
  simp only [encodeRawWithin, hmal, hex, List.take_left]

/-- Frame header width matching `crates/net/src/wire.rs::HEADER`. -/
def headerLen : Nat := 4

/-- 4-byte little-endian encoding saturating at `u32::MAX`, matching `encode_within`. -/
def leHeader32 (n : Nat) : Bytes :=
  let u := min n 0xffffffff
  [ (u % 256).toUInt8
  , ((u / 256) % 256).toUInt8
  , ((u / 65536) % 256).toUInt8
  , ((u / 16777216) % 256).toUInt8 ]

/-- 4-byte little-endian decoder. -/
def decodeLe32 : Bytes → Option Nat
  | [b0, b1, b2, b3] =>
    some (b0.toNat + 256 * b1.toNat + 65536 * b2.toNat + 16777216 * b3.toNat)
  | _ => none

theorem leHeader32_length (n : Nat) : (leHeader32 n).length = headerLen := by
  rfl

/-- Round-trip identity for 32-bit little-endian frame headers. -/
theorem decodeLe32_leHeader32 (n : Nat) (hn : n ≤ 0xffffffff) :
    decodeLe32 (leHeader32 n) = some n := by
  have hmin : min n 0xffffffff = n := Nat.min_eq_left hn
  simp only [leHeader32, hmin, decodeLe32]
  have h0 : (n % 256).toUInt8.toNat = n % 256 := by
    rw [UInt8.toNat_ofNat', Nat.mod_eq_of_lt (by omega)]
  have h1 : ((n / 256) % 256).toUInt8.toNat = (n / 256) % 256 := by
    rw [UInt8.toNat_ofNat', Nat.mod_eq_of_lt (by omega)]
  have h2 : ((n / 65536) % 256).toUInt8.toNat = (n / 65536) % 256 := by
    rw [UInt8.toNat_ofNat', Nat.mod_eq_of_lt (by omega)]
  have h3 : ((n / 16777216) % 256).toUInt8.toNat = n / 16777216 := by
    have hlt : n / 16777216 < 256 := by omega
    rw [UInt8.toNat_ofNat', Nat.mod_eq_of_lt hlt, Nat.mod_eq_of_lt hlt]
  rw [h0, h1, h2, h3]
  congr 1
  have d1 : 256 * (n / 256) + n % 256 = n := Nat.div_add_mod n 256
  have d2 : 256 * ((n / 256) / 256) + (n / 256) % 256 = n / 256 := Nat.div_add_mod (n / 256) 256
  have d3 : 256 * ((n / 65536) / 256) + (n / 65536) % 256 = n / 65536 :=
    Nat.div_add_mod (n / 65536) 256
  have e1 : (n / 256) / 256 = n / 65536 := by
    rw [Nat.div_div_eq_div_mul]
  have e2 : (n / 65536) / 256 = n / 16777216 := by
    rw [Nat.div_div_eq_div_mul]
  omega

/-- Model of `crates/net/src/wire.rs::encode_within`. -/
def encodeWithin (prog : SerProgram) (out : Bytes) (most : Nat) : Bytes × Bool :=
  let start := out.length
  let withHdr := out ++ List.replicate headerLen (0 : UInt8)
  let raw := encodeRawWithin prog withHdr most
  match raw.2 with
  | .error _ => (raw.1.take start, false)
  | .ok () =>
    let payloadLen := raw.1.length - (start + headerLen)
    let prefixBytes := raw.1.take start
    let payload := raw.1.drop (start + headerLen)
    (prefixBytes ++ leHeader32 payloadLen ++ payload, true)

/-- Frame-header accounting theorem for `encodeWithin`: emits `out ++ leHeader32 |payload| ++ payload`
with total length `out.length + 4 + payload.length`. -/
theorem encodeWithin_frame_header (prog : SerProgram) (out payload : Bytes) (most : Nat)
    (hp : payloadOf prog = some payload)
    (hle : payload.length ≤ most) :
    encodeWithin prog out most = (out ++ leHeader32 payload.length ++ payload, true) ∧
      (encodeWithin prog out most).1.length = out.length + headerLen + payload.length := by
  have hraw := (encodeRawWithin_eq_unbounded prog (out ++ List.replicate headerLen 0)
    payload most hp hle).1
  have hlen : (out ++ List.replicate headerLen 0 ++ payload).length - (out.length + headerLen) =
      payload.length := by
    simp [List.length_append, List.length_replicate]
    omega
  have htake : (out ++ List.replicate headerLen 0 ++ payload).take out.length = out := by
    rw [List.append_assoc, List.take_left]
  have hdrop : (out ++ List.replicate headerLen 0 ++ payload).drop (out.length + headerLen) =
      payload := by
    have hpre : (out ++ List.replicate headerLen (0 : UInt8)).length = out.length + headerLen := by
      simp [List.length_append, List.length_replicate]
    rw [← hpre, List.drop_left]
  have heq : encodeWithin prog out most = (out ++ leHeader32 payload.length ++ payload, true) := by
    simp only [encodeWithin, hraw, hlen, htake, hdrop]
  refine ⟨heq, ?_⟩
  rw [heq]
  simp [List.length_append, leHeader32_length]
  omega

/-- On overflow, `encodeWithin` returns `false` and rolls back both the 4-byte header
placeholder and any partial chunks written before the overflow. -/
theorem encodeWithin_rollback_exact (prog : SerProgram) (out payload : Bytes) (most : Nat)
    (hp : payloadOf prog = some payload)
    (hgt : most < payload.length) :
    encodeWithin prog out most = (out, false) := by
  have hraw := encodeRawWithin_rollback_exact prog (out ++ List.replicate headerLen 0)
    payload most hp hgt
  simp only [encodeWithin, hraw, List.take_left]

/-- On any serialization failure (`payloadOf prog = none`), `encodeWithin` returns `false`
and leaves `out` unchanged (whether it hit `malformed` or an earlier `bufferFull`). -/
theorem encodeWithin_fail_rollback (prog : SerProgram) (out : Bytes) (most : Nat)
    (hnone : payloadOf prog = none) :
    encodeWithin prog out most = (out, false) := by
  have hnotOk : (runBounded prog (out ++ List.replicate headerLen 0)
      ((out ++ List.replicate headerLen 0).length + most)).2 ≠ .ok () := by
    intro hok
    have hsome : ∀ (p : SerProgram) (buf : Bytes) (e : Nat),
        (runBounded p buf e).2 = .ok () → ∃ bs, payloadOf p = some bs := by
      intro p
      induction p with
      | nil =>
        intro _ _ _
        exact ⟨[], rfl⟩
      | cons st rest ih =>
        intro buf e hs
        cases st with
        | fail => simp [runBounded] at hs
        | chunk bs =>
          simp only [runBounded] at hs
          split at hs
          · simp at hs
          · obtain ⟨tail, ht⟩ := ih (buf ++ bs) e hs
            exact ⟨bs ++ tail, by simp [payloadOf, ht]⟩
    obtain ⟨bs, hbs⟩ := hsome _ _ _ hok
    simp [hnone] at hbs
  obtain ⟨extra, hex⟩ := runBounded_preserves_prefix prog (out ++ List.replicate headerLen 0)
    ((out ++ List.replicate headerLen 0).length + most)
  cases hr : (runBounded prog (out ++ List.replicate headerLen 0)
      ((out ++ List.replicate headerLen 0).length + most)).2 with
  | ok _ => exact absurd hr hnotOk
  | error e =>
    cases e with
    | bufferFull =>
      simp only [encodeWithin, encodeRawWithin, hr, hex, List.take_left]
    | malformed =>
      simp only [encodeWithin, encodeRawWithin, hr, hex, List.take_left]

/-- Concrete witness: chunk 1 appends `[1, 2]` into the buffer, chunk 2 `[3, 4]` overflows
`most = 3`, and both `encodeRawWithin` and `encodeWithin` roll back to the exact prefix `[0xaa]`. -/
example :
    let prog : SerProgram := [.chunk [1, 2], .chunk [3, 4]]
    (runBounded prog [0xaa] ([0xaa].length + 3)).1 = [0xaa, 1, 2] ∧
      encodeRawWithin prog [0xaa] 3 = ([0xaa], .error (.tooLong 3)) ∧
      encodeWithin prog [0xaa] 3 = ([0xaa], false) :=
  ⟨rfl, rfl, rfl⟩

/-! ## 2. Store `Batch::absorb` offset-shifting associativity (`crates/store/src/writer.rs`) -/

/-- Pure model of `crates/store/src/writer.rs::Batch`. -/
structure StoreBatch where
  prefixLen : Nat
  buf : Bytes
  blobs : List (Nat × Nat)
  ranges : List (Nat × Nat)
  hPrefix : prefixLen ≤ buf.length
  deriving DecidableEq, Repr

/-- Shift a blob entry's byte offset by `delta`. -/
def shiftBlob (delta : Nat) (entry : Nat × Nat) : Nat × Nat :=
  (entry.1, entry.2 + delta)

/-- Shift a half-open record range `[start, end)` by `delta`. -/
def shiftRange (delta : Nat) (r : Nat × Nat) : Nat × Nat :=
  (r.1 + delta, r.2 + delta)

/-- Coalesce `b2` into `b1`, matching `crates/store/src/writer.rs::Batch::absorb`. -/
def absorb (b1 b2 : StoreBatch) : StoreBatch :=
  let shift := b1.buf.length - b1.prefixLen
  { prefixLen := b1.prefixLen
    buf := b1.buf ++ b2.buf.drop b2.prefixLen
    blobs := b1.blobs ++ b2.blobs.map (shiftBlob shift)
    ranges := b1.ranges ++ b2.ranges.map (shiftRange shift)
    hPrefix := by
      simp only [List.length_append]
      exact Nat.le_trans b1.hPrefix (Nat.le_add_right _ _) }

/-- `absorb` preserves the header-prefix invariant `prefixLen ≤ buf.length`. -/
theorem absorb_wellFormed (b1 b2 : StoreBatch) :
    (absorb b1 b2).prefixLen ≤ (absorb b1 b2).buf.length :=
  (absorb b1 b2).hPrefix

/-- Extract byte slice `[r.1, r.2)` from `buf`. -/
def extractRange (buf : Bytes) (r : Nat × Nat) : Bytes :=
  (buf.drop r.1).take (r.2 - r.1)

/-- Extensionality for `StoreBatch` (ignoring proof field `hPrefix`). -/
theorem StoreBatch.ext {a b : StoreBatch}
    (hp : a.prefixLen = b.prefixLen)
    (hbuf : a.buf = b.buf)
    (hblobs : a.blobs = b.blobs)
    (hranges : a.ranges = b.ranges) : a = b := by
  cases a
  cases b
  simp_all

/-- `Batch::absorb` is strictly associative for batches sharing the fixed `PREFIX` width. -/
theorem absorb_assoc (b1 b2 b3 : StoreBatch)
    (h12 : b1.prefixLen = b2.prefixLen)
    (h23 : b2.prefixLen = b3.prefixLen) :
    absorb (absorb b1 b2) b3 = absorb b1 (absorb b2 b3) := by
  have hp1 := b1.hPrefix
  have hp2 := b2.hPrefix
  apply StoreBatch.ext
  · rfl
  · simp only [absorb]
    have hdrop : (b2.buf ++ b3.buf.drop b3.prefixLen).drop b2.prefixLen =
        b2.buf.drop b2.prefixLen ++ b3.buf.drop b3.prefixLen := by
      rw [List.drop_append_of_le_length hp2]
    rw [hdrop, List.append_assoc]
  · simp only [absorb, List.map_append, List.map_map, List.append_assoc]
    congr 2
    apply List.map_congr_left
    rintro ⟨id, atPos⟩ _
    simp only [Function.comp_apply, shiftBlob, List.length_append, List.length_drop, h12, h23]
    rw [h12, h23] at hp1
    rw [h23] at hp2
    exact Prod.ext rfl (by omega)
  · simp only [absorb, List.map_append, List.map_map, List.append_assoc]
    congr 2
    apply List.map_congr_left
    rintro ⟨s, e⟩ _
    simp only [Function.comp_apply, shiftRange, List.length_append, List.length_drop, h12, h23]
    rw [h12, h23] at hp1
    rw [h23] at hp2
    exact Prod.ext (by omega) (by omega)

/-- Any range in the left batch extracts identically after `absorb`. -/
theorem absorb_preserves_left_range (b1 b2 : StoreBatch) (r : Nat × Nat)
    (hend : r.2 ≤ b1.buf.length) :
    extractRange (absorb b1 b2).buf r = extractRange b1.buf r := by
  by_cases hord : r.1 ≤ r.2
  · simp only [absorb, extractRange]
    rw [List.drop_append_of_le_length (by omega : r.1 ≤ b1.buf.length)]
    rw [List.take_append_of_le_length (by simp only [List.length_drop]; omega)]
  · have hzero : r.2 - r.1 = 0 := by omega
    simp [extractRange, hzero]

/-- Any payload range (`prefixLen ≤ r.1`) in the right batch extracts the exact same byte
slice after shifting by `b1.buf.length - b1.prefixLen`. -/
theorem absorb_preserves_right_range (b1 b2 : StoreBatch) (r : Nat × Nat)
    (h12 : b1.prefixLen = b2.prefixLen)
    (hstart : b2.prefixLen ≤ r.1) :
    extractRange (absorb b1 b2).buf (shiftRange (b1.buf.length - b1.prefixLen) r) =
      extractRange b2.buf r := by
  have hp1 := b1.hPrefix
  simp only [absorb, extractRange, shiftRange]
  have hdrop : (b1.buf ++ b2.buf.drop b2.prefixLen).drop (r.1 + (b1.buf.length - b1.prefixLen)) =
      b2.buf.drop r.1 := by
    have hge : b1.buf.length ≤ r.1 + (b1.buf.length - b1.prefixLen) := by omega
    rw [List.drop_append, List.drop_eq_nil_of_le hge, List.nil_append, List.drop_drop]
    congr 1
    omega
  rw [hdrop]
  congr 1
  omega

/-- Any payload blob offset (`prefixLen ≤ atPos`) in the right batch resolves to the exact
same byte after shifting by `b1.buf.length - b1.prefixLen`. -/
theorem absorb_preserves_right_blob (b1 b2 : StoreBatch) (atPos : Nat)
    (h12 : b1.prefixLen = b2.prefixLen)
    (hstart : b2.prefixLen ≤ atPos) :
    (absorb b1 b2).buf[atPos + (b1.buf.length - b1.prefixLen)]? = b2.buf[atPos]? := by
  have hp1 := b1.hPrefix
  simp only [absorb]
  have hge : b1.buf.length ≤ atPos + (b1.buf.length - b1.prefixLen) := by omega
  rw [List.getElem?_append_right hge, List.getElem?_drop]
  congr 1
  omega

/-- `absorb` commutes with left-folding over any batch queue sharing `prefixLen`. -/
theorem absorb_foldl_assoc (ys : List StoreBatch) (p q : StoreBatch)
    (hpq : p.prefixLen = q.prefixLen)
    (hys : ∀ b ∈ ys, b.prefixLen = p.prefixLen) :
    ys.foldl absorb (absorb p q) = absorb p (ys.foldl absorb q) := by
  induction ys generalizing q with
  | nil => rfl
  | cons y rest ih =>
    have hy : y.prefixLen = p.prefixLen := hys y List.mem_cons_self
    have hrest : ∀ b ∈ rest, b.prefixLen = p.prefixLen := fun b hb =>
      hys b (List.mem_cons_of_mem y hb)
    simp only [List.foldl_cons]
    rw [absorb_assoc p q y hpq (by rw [← hpq, hy])]
    exact ih (absorb q y) hpq hrest

/-- Coalescing two sub-queues independently and absorbing them equals absorbing sequentially. -/
theorem absorb_foldl_append (xs ys : List StoreBatch) (b0 b1 : StoreBatch)
    (h01 : b0.prefixLen = b1.prefixLen)
    (hys : ∀ b ∈ ys, b.prefixLen = b0.prefixLen) :
    absorb (xs.foldl absorb b0) (ys.foldl absorb b1) =
      (b1 :: ys).foldl absorb (xs.foldl absorb b0) := by
  have hprefix_foldl : ∀ (zs : List StoreBatch) (acc : StoreBatch),
      (zs.foldl absorb acc).prefixLen = acc.prefixLen := by
    intro zs
    induction zs with
    | nil => intro acc; rfl
    | cons z zs ih => intro acc; exact ih (absorb acc z)
  simp only [List.foldl_cons]
  symm
  exact absorb_foldl_assoc ys (xs.foldl absorb b0) b1
    (by rw [hprefix_foldl, h01])
    (fun b hb => by rw [hprefix_foldl]; exact hys b hb)

/-- Negative witness: a range starting inside the header (`r = (0, 1)`, below `prefixLen = 2`)
does NOT preserve its slice after shifting into the combined batch. -/
example :
    let b1 : StoreBatch := ⟨2, [0x01, 0x02, 0xaa, 0xbb], [], [], by decide⟩
    let b2 : StoreBatch := ⟨2, [0x99, 0x88, 0xcc, 0xdd], [], [(0, 1)], by decide⟩
    extractRange (absorb b1 b2).buf (shiftRange (b1.buf.length - b1.prefixLen) (0, 1)) ≠
      extractRange b2.buf (0, 1) := by
  decide

/-! ## 3. `squeue` 10k-job optimizations (`crates/cli/src/{text.rs,facts.rs}`, `squeue/print.rs`) -/

/-- Unicode control code points matching Rust `char::is_control`. -/
def isControlCode (cp : Nat) : Bool :=
  decide (cp ≤ 0x1f ∨ (0x7f ≤ cp ∧ cp ≤ 0x9f))

/-- Printable ASCII byte predicate matching `crates/cli/src/text.rs::safe`. -/
def isPrintableAsciiByte (b : UInt8) : Bool :=
  decide (0x20 ≤ b.toNat ∧ b.toNat < 0x7f)

/-- Every printable ASCII byte (`0x20 ≤ b < 0x7f`) is non-control. -/
theorem ascii_printable_no_control (b : UInt8)
    (hlo : 0x20 ≤ b.toNat) (hhi : b.toNat < 0x7f) :
    isControlCode b.toNat = false := by
  simp only [isControlCode]
  exact decide_eq_false (by omega)

/-- Negative witnesses: ESC (`0x1b`), NUL (`0x00`), DEL (`0x7f`), and C1 NEL (`0x85`) are
control codes, and the single-byte ASCII fast path rejects them. -/
example :
    isPrintableAsciiByte 0x1b = false ∧ isControlCode 0x1b = true ∧
      isPrintableAsciiByte 0x00 = false ∧ isControlCode 0x00 = true ∧
      isPrintableAsciiByte 0x7f = false ∧ isControlCode 0x7f = true ∧
      isControlCode 0x85 = true := by
  decide

/-- RFC 3629 UTF-8 encoding of a single `Char`. -/
def utf8EncodeChar (c : Char) : Bytes :=
  let n := c.toNat
  if n < 0x80 then
    [n.toUInt8]
  else if n < 0x800 then
    [(0xc0 + n / 0x40).toUInt8, (0x80 + n % 0x40).toUInt8]
  else if n < 0x10000 then
    [(0xe0 + n / 0x1000).toUInt8, (0x80 + (n / 0x40) % 0x40).toUInt8, (0x80 + n % 0x40).toUInt8]
  else
    [ (0xf0 + n / 0x40000).toUInt8
    , (0x80 + (n / 0x1000) % 0x40).toUInt8
    , (0x80 + (n / 0x40) % 0x40).toUInt8
    , (0x80 + n % 0x40).toUInt8 ]

/-- RFC 3629 UTF-8 byte stream of a character list. -/
def utf8Encode (cs : List Char) : Bytes :=
  cs.flatMap utf8EncodeChar

/-- If every byte of `utf8EncodeChar c` is printable ASCII, `c` is non-control ASCII. -/
theorem utf8EncodeChar_printable_non_control (c : Char)
    (hall : (utf8EncodeChar c).all isPrintableAsciiByte = true) :
    isControlCode c.toNat = false := by
  have hbound : c.toNat < 0x110000 := by
    have hv := c.valid
    change c.val.toNat < 0x110000
    cases hv with
    | inl h => omega
    | inr h => exact h.2
  unfold utf8EncodeChar at hall
  by_cases h1 : c.toNat < 0x80
  · rw [ite_eq_left h1] at hall
    simp only [List.all_cons, List.all_nil, Bool.and_true, isPrintableAsciiByte,
      decide_eq_true_eq] at hall
    have hto : c.toNat.toUInt8.toNat = c.toNat := by
      rw [UInt8.toNat_ofNat', Nat.mod_eq_of_lt (by omega)]
    rw [hto] at hall
    simp only [isControlCode]
    exact decide_eq_false (by omega)
  · rw [ite_eq_right h1] at hall
    by_cases h2 : c.toNat < 0x800
    · rw [ite_eq_left h2] at hall
      simp only [List.all_cons, Bool.and_eq_true, isPrintableAsciiByte, decide_eq_true_eq] at hall
      have hhead := hall.1.2
      have hto : (0xc0 + c.toNat / 0x40).toUInt8.toNat = 0xc0 + c.toNat / 0x40 := by
        rw [UInt8.toNat_ofNat', Nat.mod_eq_of_lt (by omega)]
      omega
    · rw [ite_eq_right h2] at hall
      by_cases h3 : c.toNat < 0x10000
      · rw [ite_eq_left h3] at hall
        simp only [List.all_cons, Bool.and_eq_true, isPrintableAsciiByte,
          decide_eq_true_eq] at hall
        have hhead := hall.1.2
        have hto : (0xe0 + c.toNat / 0x1000).toUInt8.toNat = 0xe0 + c.toNat / 0x1000 := by
          rw [UInt8.toNat_ofNat', Nat.mod_eq_of_lt (by omega)]
        omega
      · rw [ite_eq_right h3] at hall
        simp only [List.all_cons, Bool.and_eq_true, isPrintableAsciiByte,
          decide_eq_true_eq] at hall
        have hhead := hall.1.2
        have hto : (0xf0 + c.toNat / 0x40000).toUInt8.toNat = 0xf0 + c.toNat / 0x40000 := by
          rw [UInt8.toNat_ofNat', Nat.mod_eq_of_lt (by omega)]
        omega

/-- Model of `text.rs::replaced(text, char::is_control)`. -/
def replacedControlChars (cs : List Char) : List Char :=
  cs.map fun c => if isControlCode c.toNat then '?' else c

/-- Model of `text.rs::safe` with the ASCII byte fast path. -/
def safeChars (cs : List Char) : List Char :=
  if (utf8Encode cs).all isPrintableAsciiByte then cs else replacedControlChars cs

/-- The ASCII fast path in `text::safe` returns the exact same output as full control scanning. -/
theorem safeChars_eq_replacedControl (cs : List Char) :
    safeChars cs = replacedControlChars cs := by
  unfold safeChars
  split
  · rename_i hall
    induction cs with
    | nil => rfl
    | cons c rest ih =>
      simp only [utf8Encode, List.flatMap_cons, List.all_append, Bool.and_eq_true] at hall
      have hc := utf8EncodeChar_printable_non_control c hall.1
      simp only [replacedControlChars, List.map_cons, hc, Bool.false_eq_true, ↓reduceIte]
      congr 1
      exact ih hall.2
  · rfl

/-- Concrete witness: an ANSI ESC sequence fails the ASCII fast path and is sanitized to `?`. -/
example :
    let s : List Char := ['j', 'o', 'b', Char.ofNat 0x1b, '[', '3', '1', 'm']
    (utf8Encode s).all isPrintableAsciiByte = false ∧
      safeChars s = ['j', 'o', 'b', '?', '[', '3', '1', 'm'] := by
  decide

/-- Model of `crates/cli/src/facts.rs::Facts::partitions_cow`. -/
def partitionsCow (ps : List String) : String :=
  match ps with
  | [] => ""
  | [one] => one
  | many => String.intercalate "," many

/-- `partitionsCow` matches `String.intercalate ","` unconditionally for every list. -/
theorem partitionsCow_eq_intercalate (ps : List String) :
    partitionsCow ps = String.intercalate "," ps := by
  cases ps with
  | nil => rfl
  | cons a rest =>
    cases rest with
    | nil => rfl
    | cons b bs => rfl

/-- Model of `partitions_cow` including index lookup (`filterMap lookup`). -/
def partitionsCowLookup (lookup : Nat → Option String) (parts : List Nat) : String :=
  match parts with
  | [] => ""
  | [one] => (lookup one).getD ""
  | many => String.intercalate "," (many.filterMap lookup)

theorem partitionsCowLookup_eq_intercalate (lookup : Nat → Option String) (parts : List Nat) :
    partitionsCowLookup lookup parts = String.intercalate "," (parts.filterMap lookup) := by
  cases parts with
  | nil => rfl
  | cons a rest =>
    cases rest with
    | nil =>
      cases h : lookup a with
      | none => simp [partitionsCowLookup, h, String.intercalate]
      | some name =>
        simp only [partitionsCowLookup, h, Option.getD_some, List.filterMap_cons, List.filterMap_nil]
        rfl
    | cons b bs => rfl

/-- Model of the imperative loop in `partitions_cow` (`if !out.is_empty() { out.push(','); }`). -/
def partitionsLoop (out : String) : List String → String
  | [] => out
  | p :: rest =>
    let out' := if out == "" then p else out ++ "," ++ p
    partitionsLoop out' rest

theorem partitionsLoop_nonempty_acc (acc : String) (ps : List String) (hacc : acc ≠ "") :
    partitionsLoop acc ps = ps.foldl (fun s p => s ++ "," ++ p) acc := by
  induction ps generalizing acc with
  | nil => rfl
  | cons p rest ih =>
    have hbeq : (acc == "") = false := beq_false_of_ne hacc
    simp only [partitionsLoop, hbeq, Bool.false_eq_true, ↓reduceIte, List.foldl_cons]
    have hne : acc ++ "," ++ p ≠ "" := by
      intro heq
      have hlen := congrArg String.length heq
      simp only [String.length_append, String.length_empty] at hlen
      have hcomma : ("," : String).length = 1 := rfl
      omega
    exact ih (acc ++ "," ++ p) hne

/-- For non-empty partition names, the imperative `!out.is_empty()` loop matches `intercalate`. -/
theorem partitionsLoop_eq_intercalate (ps : List String) (hne : ∀ p ∈ ps, p ≠ "") :
    partitionsLoop "" ps = String.intercalate "," ps := by
  cases ps with
  | nil => rfl
  | cons p rest =>
    have hp : p ≠ "" := hne p List.mem_cons_self
    simp only [partitionsLoop, beq_self_eq_true, ↓reduceIte]
    rw [partitionsLoop_nonempty_acc p rest hp]
    clear hne hp
    induction rest generalizing p with
    | nil => rfl
    | cons q qs ih =>
      simp only [List.foldl_cons]
      exact ih (p ++ "," ++ q)

/-- Negative witness: an empty partition name causes `partitionsLoop` to drop the leading comma. -/
example : partitionsLoop "" ["", "gpu"] ≠ String.intercalate "," ["", "gpu"] := by
  decide

/-- Model of `crates/cli/src/squeue/print.rs::cmp_tiebreak`:
`Some` precedes `None`; among `Some`, latest time comes first and ties break by ascending `jobId`;
among `None`, ties break by descending `jobId`. -/
def cmpTiebreak (a b : Option Int × Nat) : Ordering :=
  match a.1, b.1 with
  | some x, some y =>
    match compare y x with
    | .eq => compare a.2 b.2
    | o => o
  | none, none => compare b.2 a.2
  | some _, none => .lt
  | none, some _ => .gt

def ltTiebreak (a b : Option Int × Nat) : Bool :=
  cmpTiebreak a b == .lt

theorem cmpTiebreak_refl (a : Option Int × Nat) : cmpTiebreak a a = .eq := by
  cases a with
  | mk t id =>
    cases t with
    | none => simp [cmpTiebreak]
    | some x => simp [cmpTiebreak]

theorem cmpTiebreak_irrefl (a : Option Int × Nat) : ltTiebreak a a = false := by
  simp [ltTiebreak, cmpTiebreak_refl]

theorem cmpTiebreak_swap (a b : Option Int × Nat) :
    cmpTiebreak b a = (cmpTiebreak a b).swap := by
  cases a with
  | mk ta ia =>
    cases b with
    | mk tb ib =>
      cases ta <;> cases tb <;> simp only [cmpTiebreak]
      · exact Std.OrientedCmp.eq_swap
      · rfl
      · rfl
      · rename_i x y
        have hsw : compare x y = (compare y x).swap := Std.OrientedCmp.eq_swap
        rw [hsw]
        cases compare y x <;> simp only [Ordering.swap]
        exact Std.OrientedCmp.eq_swap

theorem cmpTiebreak_asym (a b : Option Int × Nat) (h : ltTiebreak a b = true) :
    ltTiebreak b a = false := by
  simp only [ltTiebreak, beq_iff_eq] at h ⊢
  rw [cmpTiebreak_swap, h]
  rfl

theorem cmpTiebreak_eq_iff (a b : Option Int × Nat) :
    cmpTiebreak a b = .eq ↔ a = b := by
  cases a with
  | mk ta ia =>
    cases b with
    | mk tb ib =>
      cases ta with
      | none =>
        cases tb with
        | none =>
          simp only [cmpTiebreak, Prod.mk.injEq, true_and]
          rw [Std.LawfulEqCmp.compare_eq_iff_eq]
          exact eq_comm
        | some _ => simp [cmpTiebreak]
      | some x =>
        cases tb with
        | none => simp [cmpTiebreak]
        | some y =>
          simp only [cmpTiebreak, Prod.mk.injEq, Option.some.injEq]
          cases hx : compare y x with
          | lt =>
            constructor
            · intro h; contradiction
            · rintro ⟨hxy, _⟩; subst hxy; simp at hx
          | gt =>
            constructor
            · intro h; contradiction
            · rintro ⟨hxy, _⟩; subst hxy; simp at hx
          | eq =>
            have hxy : y = x := Std.LawfulEqCmp.compare_eq_iff_eq.mp hx
            subst hxy
            simp [Std.LawfulEqCmp.compare_eq_iff_eq]

theorem cmpTiebreak_trans (a b c : Option Int × Nat)
    (h1 : cmpTiebreak a b = .lt) (h2 : cmpTiebreak b c = .lt) :
    cmpTiebreak a c = .lt := by
  cases a with
  | mk ta ia =>
    cases b with
    | mk tb ib =>
      cases c with
      | mk tc ic =>
        cases ta with
        | none =>
          cases tb with
          | none =>
            cases tc with
            | none =>
              simp only [cmpTiebreak, Nat.compare_eq_lt] at h1 h2 ⊢
              omega
            | some _ => simp [cmpTiebreak] at h2
          | some _ => simp [cmpTiebreak] at h1
        | some x =>
          cases tb with
          | none =>
            cases tc with
            | none => rfl
            | some _ => simp [cmpTiebreak] at h2
          | some y =>
            cases tc with
            | none => rfl
            | some z =>
              simp only [cmpTiebreak] at h1 h2 ⊢
              cases hxy : compare y x <;> simp only [hxy] at h1
              · cases hyz : compare z y <;> simp only [hyz] at h2
                · have hxz : compare z x = .lt := Std.TransCmp.lt_trans hyz hxy
                  simp [hxz]
                · have hzy : z = y := Std.LawfulEqCmp.compare_eq_iff_eq.mp hyz
                  subst hzy
                  simp [hxy]
                · contradiction
              · have hyx : y = x := Std.LawfulEqCmp.compare_eq_iff_eq.mp hxy
                subst hyx
                cases hyz : compare z y with
                | lt => rfl
                | eq =>
                  simp only [hyz] at h2
                  have hzy : z = y := Std.LawfulEqCmp.compare_eq_iff_eq.mp hyz
                  subst hzy
                  simp only [Nat.compare_eq_lt] at h1 h2 ⊢
                  omega
                | gt => simp [hyz] at h2
              · contradiction

/-- Generic key wrapper mirroring `squeue/print.rs::SortKey` (`Number < Text`). -/
inductive SortKey where
  | number (n : Int)
  | text (s : String)
  deriving DecidableEq, Repr

/-- Lexicographic comparison on `List Char` by Unicode scalar value. -/
def cmpChars : List Char → List Char → Ordering
  | [], [] => .eq
  | [], _ :: _ => .lt
  | _ :: _, [] => .gt
  | a :: as, b :: bs =>
    match compare a.toNat b.toNat with
    | .eq => cmpChars as bs
    | o => o

theorem cmpChars_refl (xs : List Char) : cmpChars xs xs = .eq := by
  induction xs with
  | nil => rfl
  | cons x rest ih => simp [cmpChars, ih]

theorem cmpChars_swap (xs ys : List Char) : cmpChars ys xs = (cmpChars xs ys).swap := by
  induction xs generalizing ys with
  | nil =>
    cases ys <;> rfl
  | cons x xs ih =>
    cases ys with
    | nil => rfl
    | cons y ys =>
      simp only [cmpChars]
      have hsw : compare y.toNat x.toNat = (compare x.toNat y.toNat).swap :=
        Std.OrientedCmp.eq_swap
      rw [hsw]
      cases compare x.toNat y.toNat <;> simp only [Ordering.swap]
      exact ih ys

theorem cmpChars_eq_iff (xs ys : List Char) : cmpChars xs ys = .eq ↔ xs = ys := by
  induction xs generalizing ys with
  | nil =>
    cases ys <;> simp [cmpChars]
  | cons x xs ih =>
    cases ys with
    | nil => simp [cmpChars]
    | cons y ys =>
      simp only [cmpChars]
      cases hxy : compare x.toNat y.toNat with
      | lt =>
        constructor
        · intro h; contradiction
        · intro heq; cases heq; simp at hxy
      | gt =>
        constructor
        · intro h; contradiction
        · intro heq; cases heq; simp at hxy
      | eq =>
        have hnat : x.toNat = y.toNat := Std.LawfulEqCmp.compare_eq_iff_eq.mp hxy
        have hch : x = y := by
          cases x with
          | mk vx hvx =>
            cases y with
            | mk vy hvy =>
              have hval : vx = vy := by
                cases vx with
                | ofBitVec bx =>
                  cases vy with
                  | ofBitVec by_ =>
                    have := BitVec.eq_of_toNat_eq hnat
                    subst this
                    rfl
              subst hval
              rfl
        subst hch
        simp [ih]

theorem cmpChars_trans (xs ys zs : List Char)
    (h1 : cmpChars xs ys = .lt) (h2 : cmpChars ys zs = .lt) :
    cmpChars xs zs = .lt := by
  induction xs generalizing ys zs with
  | nil =>
    cases zs with
    | nil =>
      cases ys with
      | nil => simp [cmpChars] at h1
      | cons _ _ => simp [cmpChars] at h2
    | cons _ _ => rfl
  | cons x xs ih =>
    cases ys with
    | nil => simp [cmpChars] at h1
    | cons y ys =>
      cases zs with
      | nil => simp [cmpChars] at h2
      | cons z zs =>
        simp only [cmpChars] at h1 h2 ⊢
        cases hxy : compare x.toNat y.toNat <;> simp only [hxy] at h1
        · cases hyz : compare y.toNat z.toNat <;> simp only [hyz] at h2
          · have hxz : compare x.toNat z.toNat = .lt := Std.TransCmp.lt_trans hxy hyz
            simp [hxz]
          · have heq : y.toNat = z.toNat := Std.LawfulEqCmp.compare_eq_iff_eq.mp hyz
            rw [← heq, hxy]
          · contradiction
        · have heq : x.toNat = y.toNat := Std.LawfulEqCmp.compare_eq_iff_eq.mp hxy
          rw [heq]
          cases hyz : compare y.toNat z.toNat <;> simp only [hyz] at h2
          · rfl
          · exact ih ys zs h1 h2
          · contradiction
        · contradiction

/-- Total comparison matching Rust derived `Ord` on `SortKey`. -/
def cmpSortKey (a b : SortKey) : Ordering :=
  match a, b with
  | .number x, .number y => compare x y
  | .text x, .text y => cmpChars x.toList y.toList
  | .number _, .text _ => .lt
  | .text _, .number _ => .gt

theorem cmpSortKey_refl (a : SortKey) : cmpSortKey a a = .eq := by
  cases a with
  | number _ => simp [cmpSortKey]
  | text s => simp [cmpSortKey, cmpChars_refl]

theorem cmpSortKey_swap (a b : SortKey) : cmpSortKey b a = (cmpSortKey a b).swap := by
  cases a <;> cases b <;> simp only [cmpSortKey]
  · exact Std.OrientedCmp.eq_swap
  · rfl
  · rfl
  · exact cmpChars_swap _ _

theorem cmpSortKey_eq_iff (a b : SortKey) : cmpSortKey a b = .eq ↔ a = b := by
  cases a <;> cases b <;> simp [cmpSortKey]
  · rw [cmpChars_eq_iff]
    exact String.toList_inj

theorem cmpSortKey_trans (a b c : SortKey)
    (h1 : cmpSortKey a b = .lt) (h2 : cmpSortKey b c = .lt) :
    cmpSortKey a c = .lt := by
  cases a with
  | number x =>
    cases b with
    | number y =>
      cases c with
      | number z =>
        simp only [cmpSortKey] at h1 h2 ⊢
        exact Std.TransCmp.lt_trans h1 h2
      | text _ => rfl
    | text _ =>
      cases c with
      | number _ => simp [cmpSortKey] at h2
      | text _ => rfl
  | text x =>
    cases b with
    | number _ => simp [cmpSortKey] at h1
    | text y =>
      cases c with
      | number _ => simp [cmpSortKey] at h2
      | text z => exact cmpChars_trans x.toList y.toList z.toList h1 h2

/-- Per-column comparison honoring the `descending` flag. -/
def cmpDirected (desc : Bool) (a b : SortKey) : Ordering :=
  if desc then cmpSortKey b a else cmpSortKey a b

theorem cmpDirected_refl (d : Bool) (a : SortKey) : cmpDirected d a a = .eq := by
  cases d <;> simp [cmpDirected, cmpSortKey_refl]

theorem cmpDirected_swap (d : Bool) (a b : SortKey) :
    cmpDirected d b a = (cmpDirected d a b).swap := by
  cases d with
  | false =>
    simp only [cmpDirected, Bool.false_eq_true, ↓reduceIte]
    exact cmpSortKey_swap a b
  | true =>
    simp only [cmpDirected, ↓reduceIte]
    exact cmpSortKey_swap b a

theorem cmpDirected_trans (d : Bool) (a b c : SortKey)
    (h1 : cmpDirected d a b = .lt) (h2 : cmpDirected d b c = .lt) :
    cmpDirected d a c = .lt := by
  cases d <;> simp only [cmpDirected, Bool.false_eq_true, ↓reduceIte] at h1 h2 ⊢
  · exact cmpSortKey_trans a b c h1 h2
  · exact cmpSortKey_trans c b a h2 h1

theorem cmpDirected_eq_iff (d : Bool) (a b : SortKey) :
    cmpDirected d a b = .eq ↔ a = b := by
  cases d <;> simp only [cmpDirected, Bool.false_eq_true, ↓reduceIte, cmpSortKey_eq_iff]
  exact eq_comm

/-- Lexicographic primary-key comparison matching `sort_rows` in `crates/cli/src/squeue/print.rs`. -/
def cmpKeys : List Bool → List SortKey → List SortKey → Ordering
  | [], _, _ => .eq
  | _ :: _, [], [] => .eq
  | _ :: _, [], _ :: _ => .lt
  | _ :: _, _ :: _, [] => .gt
  | d :: ds, x :: xs, y :: ys =>
    match cmpDirected d x y with
    | .eq => cmpKeys ds xs ys
    | o => o

theorem cmpKeys_refl (ds : List Bool) (xs : List SortKey) : cmpKeys ds xs xs = .eq := by
  induction ds generalizing xs with
  | nil => rfl
  | cons d ds ih =>
    cases xs with
    | nil => rfl
    | cons x rest => simp [cmpKeys, cmpDirected_refl, ih]

theorem cmpKeys_swap (ds : List Bool) (xs ys : List SortKey) :
    cmpKeys ds ys xs = (cmpKeys ds xs ys).swap := by
  induction ds generalizing xs ys with
  | nil => rfl
  | cons d ds ih =>
    cases xs <;> cases ys <;> simp only [cmpKeys]
    · rfl
    · rfl
    · rfl
    · rename_i x xs y ys
      rw [cmpDirected_swap d x y]
      cases cmpDirected d x y <;> simp only [Ordering.swap]
      exact ih xs ys

theorem cmpKeys_trans (ds : List Bool) (xs ys zs : List SortKey)
    (h1 : cmpKeys ds xs ys = .lt) (h2 : cmpKeys ds ys zs = .lt) :
    cmpKeys ds xs zs = .lt := by
  induction ds generalizing xs ys zs with
  | nil => simp [cmpKeys] at h1
  | cons d ds ih =>
    cases xs with
    | nil =>
      cases zs with
      | nil =>
        cases ys with
        | nil => simp [cmpKeys] at h1
        | cons _ _ => simp [cmpKeys] at h2
      | cons _ _ => rfl
    | cons x xs =>
      cases ys with
      | nil => simp [cmpKeys] at h1
      | cons y ys =>
        cases zs with
        | nil => simp [cmpKeys] at h2
        | cons z zs =>
          simp only [cmpKeys] at h1 h2 ⊢
          cases hxy : cmpDirected d x y <;> simp only [hxy] at h1
          · cases hyz : cmpDirected d y z <;> simp only [hyz] at h2
            · simp [cmpDirected_trans d x y z hxy hyz]
            · have hyz' := (cmpDirected_eq_iff d y z).mp hyz
              subst hyz'
              simp [hxy]
            · contradiction
          · have hxy' := (cmpDirected_eq_iff d x y).mp hxy
            subst hxy'
            cases hyz : cmpDirected d x z <;> simp only [hyz] at h2
            · rfl
            · exact ih xs ys zs h1 h2
            · contradiction
          · contradiction

/-- Key bundle for a single `squeue` row in the single-pass sort. -/
structure RowKey where
  keys : List SortKey
  tieTime : Option Int
  jobId : Nat
  deriving DecidableEq, Repr

/-- Single-pass `(primaryKeys, tiebreak)` comparator matching `squeue/print.rs::sort_rows`. -/
def cmpRow (desc : List Bool) (a b : RowKey) : Ordering :=
  match cmpKeys desc a.keys b.keys with
  | .eq => cmpTiebreak (a.tieTime, a.jobId) (b.tieTime, b.jobId)
  | o => o

def ltRow (desc : List Bool) (a b : RowKey) : Bool :=
  cmpRow desc a b == .lt

theorem cmpRow_refl (desc : List Bool) (a : RowKey) : cmpRow desc a a = .eq := by
  simp [cmpRow, cmpKeys_refl, cmpTiebreak_refl]

theorem cmpRow_irrefl (desc : List Bool) (a : RowKey) : ltRow desc a a = false := by
  simp [ltRow, cmpRow_refl]

theorem cmpRow_swap (desc : List Bool) (a b : RowKey) :
    cmpRow desc b a = (cmpRow desc a b).swap := by
  simp only [cmpRow, cmpKeys_swap desc a.keys b.keys]
  cases cmpKeys desc a.keys b.keys <;> simp only [Ordering.swap]
  exact cmpTiebreak_swap (a.tieTime, a.jobId) (b.tieTime, b.jobId)

theorem cmpRow_asym (desc : List Bool) (a b : RowKey) (h : ltRow desc a b = true) :
    ltRow desc b a = false := by
  simp only [ltRow, beq_iff_eq] at h ⊢
  rw [cmpRow_swap, h]
  rfl

private theorem cmpKeys_trans_lt_eq (ds : List Bool) (xs ys zs : List SortKey)
    (hl : cmpKeys ds xs ys = .lt) (he : cmpKeys ds ys zs = .eq) :
    cmpKeys ds xs zs = .lt := by
  induction ds generalizing xs ys zs with
  | nil => simp [cmpKeys] at hl
  | cons d ds ih =>
    cases xs with
    | nil =>
      cases ys with
      | nil => simp [cmpKeys] at hl
      | cons _ _ =>
        cases zs with
        | nil => simp [cmpKeys] at he
        | cons _ _ => rfl
    | cons x xs =>
      cases ys with
      | nil => simp [cmpKeys] at hl
      | cons y ys =>
        cases zs with
        | nil => simp [cmpKeys] at he
        | cons z zs =>
          simp only [cmpKeys] at hl he ⊢
          cases hxy : cmpDirected d x y with
          | gt => simp [hxy] at hl
          | lt =>
            simp only [hxy] at hl
            cases hyz : cmpDirected d y z with
            | lt => simp [hyz] at he
            | gt => simp [hyz] at he
            | eq =>
              have hyz' := (cmpDirected_eq_iff d y z).mp hyz
              subst hyz'
              simp [hxy]
          | eq =>
            simp only [hxy] at hl
            have hxy' := (cmpDirected_eq_iff d x y).mp hxy
            subst hxy'
            cases hyz : cmpDirected d x z with
            | lt => simp [hyz] at he
            | gt => simp [hyz] at he
            | eq =>
              simp only [hyz] at he ⊢
              exact ih xs ys zs hl he

private theorem cmpKeys_trans_eq_lt (ds : List Bool) (xs ys zs : List SortKey)
    (he : cmpKeys ds xs ys = .eq) (hl : cmpKeys ds ys zs = .lt) :
    cmpKeys ds xs zs = .lt := by
  induction ds generalizing xs ys zs with
  | nil => simp [cmpKeys] at hl
  | cons d ds ih =>
    cases xs with
    | nil =>
      cases ys with
      | nil => exact hl
      | cons _ _ => simp [cmpKeys] at he
    | cons x xs =>
      cases ys with
      | nil => simp [cmpKeys] at he
      | cons y ys =>
        cases zs with
        | nil => simp [cmpKeys] at hl
        | cons z zs =>
          simp only [cmpKeys] at he hl ⊢
          cases hxy : cmpDirected d x y with
          | lt => simp [hxy] at he
          | gt => simp [hxy] at he
          | eq =>
            simp only [hxy] at he
            have hxy' := (cmpDirected_eq_iff d x y).mp hxy
            subst hxy'
            cases hyz : cmpDirected d x z with
            | lt => rfl
            | gt => simp [hyz] at hl
            | eq =>
              simp only [hyz] at hl ⊢
              exact ih xs ys zs he hl

private theorem cmpKeys_trans_eq_eq (ds : List Bool) (xs ys zs : List SortKey)
    (hxy : cmpKeys ds xs ys = .eq) (hyz : cmpKeys ds ys zs = .eq) :
    cmpKeys ds xs zs = .eq := by
  induction ds generalizing xs ys zs with
  | nil => rfl
  | cons d ds ih =>
    cases xs with
    | nil =>
      cases ys with
      | nil => exact hyz
      | cons _ _ => simp [cmpKeys] at hxy
    | cons x xs =>
      cases ys with
      | nil => simp [cmpKeys] at hxy
      | cons y ys =>
        cases zs with
        | nil => simp [cmpKeys] at hyz
        | cons z zs =>
          simp only [cmpKeys] at hxy hyz ⊢
          cases hd1 : cmpDirected d x y with
          | lt => simp [hd1] at hxy
          | gt => simp [hd1] at hxy
          | eq =>
            simp only [hd1] at hxy
            have hx := (cmpDirected_eq_iff d x y).mp hd1
            subst hx
            cases hd2 : cmpDirected d x z with
            | lt => simp [hd2] at hyz
            | gt => simp [hd2] at hyz
            | eq =>
              simp only [hd2] at hyz ⊢
              exact ih xs ys zs hxy hyz

theorem cmpRow_trans (desc : List Bool) (a b c : RowKey)
    (h1 : ltRow desc a b = true) (h2 : ltRow desc b c = true) :
    ltRow desc a c = true := by
  simp only [ltRow, beq_iff_eq, cmpRow] at h1 h2 ⊢
  cases h1k : cmpKeys desc a.keys b.keys with
  | gt => simp [h1k] at h1
  | lt =>
    cases h2k : cmpKeys desc b.keys c.keys with
    | gt => simp [h2k] at h2
    | lt => simp [cmpKeys_trans desc a.keys b.keys c.keys h1k h2k]
    | eq => simp [cmpKeys_trans_lt_eq desc a.keys b.keys c.keys h1k h2k]
  | eq =>
    simp only [h1k] at h1
    cases h2k : cmpKeys desc b.keys c.keys with
    | gt => simp [h2k] at h2
    | lt => simp [cmpKeys_trans_eq_lt desc a.keys b.keys c.keys h1k h2k]
    | eq =>
      simp only [h2k] at h2
      rw [cmpKeys_trans_eq_eq desc a.keys b.keys c.keys h1k h2k]
      exact cmpTiebreak_trans _ _ _ h1 h2

/-- Trichotomy on distinct job IDs: the single-pass comparator defines a unique canonical
total ordering without needing a second sort pass. -/
theorem cmpRow_trichot_distinct_jobId (desc : List Bool) (a b : RowKey)
    (hdiff : a.jobId ≠ b.jobId) :
    ltRow desc a b = true ∨ ltRow desc b a = true := by
  cases h : cmpRow desc a b with
  | lt => exact Or.inl (by simp [ltRow, h])
  | gt =>
    refine Or.inr ?_
    unfold ltRow
    rw [cmpRow_swap, h]
    rfl
  | eq =>
    exfalso
    simp only [cmpRow] at h
    cases hk : cmpKeys desc a.keys b.keys with
    | lt => simp [hk] at h
    | gt => simp [hk] at h
    | eq =>
      simp only [hk] at h
      have htie := (cmpTiebreak_eq_iff (a.tieTime, a.jobId) (b.tieTime, b.jobId)).mp h
      exact hdiff (congrArg Prod.snd htie)

/-- The `sort.len() ≤ 3` stack-array fast path in `squeue/print.rs::sort_rows` agrees
identically with the general `cmpKeys` comparator. -/
def cmpKeysFast3 (desc : List Bool) (k0 k1 k2 l0 l1 l2 : SortKey) : Ordering :=
  match desc with
  | [] => .eq
  | [d0] => cmpDirected d0 k0 l0
  | [d0, d1] =>
    match cmpDirected d0 k0 l0 with
    | .eq => cmpDirected d1 k1 l1
    | o => o
  | [d0, d1, d2] =>
    match cmpDirected d0 k0 l0 with
    | .eq =>
      match cmpDirected d1 k1 l1 with
      | .eq => cmpDirected d2 k2 l2
      | o => o
    | o => o
  | _ => .eq

theorem cmpKeysFast3_eq_general (desc : List Bool) (a b : List SortKey)
    (hlen : desc.length ≤ 3) (ha : a.length = desc.length) (hb : b.length = desc.length) :
    let d := SortKey.number 0
    cmpKeysFast3 desc (a.getD 0 d) (a.getD 1 d) (a.getD 2 d)
      (b.getD 0 d) (b.getD 1 d) (b.getD 2 d) = cmpKeys desc a b := by
  intro d
  cases desc with
  | nil => simp [cmpKeysFast3, cmpKeys]
  | cons d0 ds =>
    cases a with
    | nil => simp at ha
    | cons a0 as =>
      cases b with
      | nil => simp at hb
      | cons b0 bs =>
        cases ds with
        | nil =>
          simp only [List.length_cons, List.length_nil] at ha hb
          cases as <;> cases bs <;> simp at ha hb
          simp [cmpKeysFast3, cmpKeys]
          cases cmpDirected d0 a0 b0 <;> rfl
        | cons d1 ds' =>
          cases as with
          | nil => simp at ha
          | cons a1 as' =>
            cases bs with
            | nil => simp at hb
            | cons b1 bs' =>
              cases ds' with
              | nil =>
                simp only [List.length_cons, List.length_nil] at ha hb
                cases as' <;> cases bs' <;> simp at ha hb
                simp [cmpKeysFast3, cmpKeys]
                cases cmpDirected d0 a0 b0 <;> cases cmpDirected d1 a1 b1 <;> rfl
              | cons d2 ds'' =>
                cases ds'' with
                | cons _ _ => simp at hlen
                | nil =>
                  cases as' with
                  | nil => simp at ha
                  | cons a2 as'' =>
                    cases bs' with
                    | nil => simp at hb
                    | cons b2 bs'' =>
                      simp only [List.length_cons, List.length_nil] at ha hb
                      cases as'' <;> cases bs'' <;> simp at ha hb
                      simp [cmpKeysFast3, cmpKeys]
                      cases cmpDirected d0 a0 b0 <;> cases cmpDirected d1 a1 b1 <;>
                        cases cmpDirected d2 a2 b2 <;> rfl

/-- Concrete witness verifying `cmpTiebreak` ordering:
`Some` precedes `None`; `Some` ties break ascending by `jobId`; `None` ties break descending. -/
example :
    cmpTiebreak (some 10, 5) (none, 99) = .lt ∧
      cmpTiebreak (some 10, 1) (some 10, 2) = .lt ∧
      cmpTiebreak (none, 2) (none, 1) = .lt := by
  decide

end Purr.WireAndQueueOpt
