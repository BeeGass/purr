/-!
# Validation of a node in a unified configuration

The model operates on natural numbers. The three inputs to the product
are u16 in Rust. Every intermediate checked product fits if the final
product is positive and at most the u32 limit. Only a successful validation
can supply resources for the replacement configuration.
-/

namespace Purr.UnifiedConfig

def capacity (sockets cores threads : Nat) (declared : Option Nat)
    (memory reserve : Nat) : Option Nat :=
  let n := sockets * cores * threads
  if 0 < n ∧ n ≤ 4294967295 ∧ (declared = none ∨ declared = some n) ∧ reserve < memory then
    some (memory - reserve)
  else none

theorem admitted_iff {s c t m r free : Nat} {d : Option Nat} :
    capacity s c t d m r = some free ↔
      0 < s * c * t ∧ s * c * t ≤ 4294967295 ∧
      (d = none ∨ d = some (s * c * t)) ∧ 0 < free ∧ free + r = m := by
  unfold capacity
  dsimp only
  split
  · rename_i ok
    obtain ⟨pos, bound, agrees, mem⟩ := ok
    constructor
    · intro h
      have eq := Option.some.inj h
      exact ⟨pos, bound, agrees, by omega, by omega⟩
    · rintro ⟨_, _, _, _, total⟩
      congr 1
      omega
  · rename_i bad
    constructor
    · intro h
      contradiction
    · rintro ⟨pos, bound, agrees, freePos, total⟩
      exact False.elim (bad ⟨pos, bound, agrees, by omega⟩)

theorem checked_products {s c t m r free : Nat} {d : Option Nat}
    (h : capacity s c t d m r = some free) :
    s ≤ 4294967295 ∧ s * c ≤ 4294967295 ∧ s * c * t ≤ 4294967295 := by
  obtain ⟨pos, bound, _⟩ := admitted_iff.mp h
  have ht : 0 < t := Nat.pos_of_mul_pos_left pos
  have hc : 0 < c := Nat.pos_of_mul_pos_left (Nat.pos_of_mul_pos_right pos)
  have first := Nat.le_mul_of_pos_right s hc
  have second := Nat.le_mul_of_pos_right (s * c) ht
  omega

theorem conserve_memory {s c t m r free : Nat} {d : Option Nat}
    (h : capacity s c t d m r = some free) : 0 < free ∧ free + r = m :=
  (admitted_iff.mp h).2.2.2

theorem reject_mismatch {s c t m r n : Nat} (h : n ≠ s * c * t) :
    capacity s c t (some n) m r = none := by
  simp [capacity, h]

end Purr.UnifiedConfig
