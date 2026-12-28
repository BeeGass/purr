/-!
# Bounded, pinned replay

Comparison with an independently supplied digest is a separate gate from
decoding and verifying an embedded checksum. The replay property assumes
that a successful check designates the captured bytes. It concerns source
selection, independent of filesystem and digest implementation.
-/

namespace Purr.Provenance

def fits (paths bytes depth : Nat) : Bool :=
  decide (1 ≤ paths ∧ paths ≤ 512 ∧ bytes ≤ 4194304 ∧ 1 ≤ depth ∧ depth ≤ 16)

theorem within_limits {paths bytes depth : Nat} (ok : fits paths bytes depth = true) :
    0 < paths ∧ paths ≤ 512 ∧ bytes ≤ 4194304 ∧ 0 < depth ∧ depth ≤ 16 := by
  simp [fits] at ok
  omega

theorem subrecord {paths bytes depth p b d : Nat} (ok : fits paths bytes depth = true)
    (hp : 0 < p ∧ p ≤ paths) (hb : b ≤ bytes) (hd : 0 < d ∧ d ≤ depth) :
    fits p b d = true := by
  have h := within_limits ok
  simp [fits]
  omega

def mayDecode (verify checksum : Bool) (pin : Option Bool) : Bool :=
  pin.getD (!verify || checksum)

theorem pin_required (verify checksum : Bool) :
    mayDecode verify checksum (some false) = false := rfl

theorem legacy_verify_iff (pin : Option Bool) :
    mayDecode true false pin = true ↔ pin = some true := by
  cases pin <;> simp [mayDecode]

/-- Each accepted atom extends the selected root by one child. -/
def descend {α : Type} (allowed : α → Bool) (root : List α) : List α → Option (List α)
  | [] => some root
  | a :: rest => if allowed a then descend allowed (root ++ [a]) rest else none

theorem confined {α : Type} {allowed : α → Bool} {root path result : List α}
    (ok : descend allowed root path = some result) :
    result = root ++ path ∧ ∀ a ∈ path, allowed a = true := by
  induction path generalizing root with
  | nil => simpa [descend] using ok.symm
  | cons a path ih =>
    simp only [descend] at ok
    split at ok
    · rename_i accepted
      obtain ⟨same, safe⟩ := ih ok
      exact ⟨by simpa using same, by simpa [accepted] using safe⟩
    · contradiction

end Purr.Provenance
