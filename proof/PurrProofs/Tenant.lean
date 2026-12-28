/-!
# Workload credential leases

The gate connects a presented generation, its current registration,
revocation and an absolute expiry. It does not prove that an external
fabric gateway enforces the policy. The kernel namespace and the gateway
are checked independently.
-/
namespace Purr.Tenant

def live (expected presented now deadline : Nat) (revoked : Bool) : Bool :=
  decide (expected = presented ∧ revoked = false ∧ now < deadline)

theorem live_iff (expected presented now deadline : Nat) (revoked : Bool) :
    live expected presented now deadline revoked = true ↔
    expected = presented ∧ revoked = false ∧ now < deadline := by simp [live]

theorem stale_rejected {current old : Nat} (different : current ≠ old)
    (now endTime : Nat) (revoked : Bool) :
    live current old now endTime revoked = false := by simp [live, different]

theorem withdrawal_precedes_reuse (current presented now endTime : Nat) :
    live current presented now endTime true = false := by simp [live]

theorem expired_stays_expired {now later endTime : Nat}
    (expired : endTime ≤ now) (advances : now ≤ later)
    (current presented : Nat) (revoked : Bool) :
    live current presented later endTime revoked = false := by
  have past := Nat.le_trans expired advances
  simp [live, Nat.not_lt.mpr past]

theorem surviving_process_cannot_use_replacement {old current now deadline : Nat}
    (newOwner : old ≠ current) :
    live old old now deadline true = false ∧ live current old now deadline false = false :=
  ⟨withdrawal_precedes_reuse _ _ _ _, stale_rejected (Ne.symm newOwner) _ _ _⟩

def visible (restricted tagged : Bool) (owner user : Nat) : Bool :=
  !restricted || tagged && owner == user

theorem protected_view {tagged : Bool} {owner user : Nat} :
    visible true tagged owner user = true ↔ tagged = true ∧ owner = user := by
  simp [visible]

theorem owner_only {owner user : Nat} (different : owner ≠ user) (tagged : Bool) :
    visible true tagged owner user = false := by simp [visible, different]

def networkSlot (first count uid : Nat) : Option Nat :=
  if 65536 ≤ first ∧ 1 ≤ count ∧ count ≤ 4096 ∧ first + count < 2^32 ∧
      first ≤ uid ∧ uid < first + count then some (4 * (uid - first)) else none

theorem no_alias {base count i j a b : Nat} (before : i < j)
    (left : networkSlot base count i = some a)
    (right : networkSlot base count j = some b) : a + 3 < b ∧ b + 3 < 65536 := by
  unfold networkSlot at left right
  split at left
  case isFalse => contradiction
  split at right
  case isFalse => contradiction
  simp only [Option.some.injEq] at left right
  omega

def ttl (now endSeconds : Nat) : Option Nat :=
  let remaining := endSeconds * 1000 - now
  if 5000 < remaining ∧ remaining ≤ 86400000 then some (remaining - 5000) else none

theorem no_extension {now finish elapsed allowed : Nat}
    (bounded : elapsed ≤ 5000) (accepted : ttl now finish = some allowed) :
    0 < allowed ∧ now + elapsed + allowed ≤ finish * 1000 := by
  simp only [ttl] at accepted
  split at accepted
  · simp only [Option.some.injEq] at accepted
    omega
  · contradiction

theorem ttl_tight {now finish allowed : Nat} (accepted : ttl now finish = some allowed) :
    now + 5000 + allowed = finish * 1000 := by
  simp only [ttl] at accepted
  split at accepted
  · simp only [Option.some.injEq] at accepted
    omega
  · contradiction

/- A connection filter can only narrow the namespace policy. Model host
   values here. Rust comparisons execute the actual network-order bytecode. -/
def connects (gateway : Nat) (ports : List Nat) (family dest kind proto port : Nat) : Bool :=
  decide (family = 2 ∧ dest = gateway ∧ kind = 1 ∧ proto = 6 ∧ port ∈ ports)

theorem destination_confined {gateway family dest kind proto port : Nat} {ports : List Nat}
    (h : connects gateway ports family dest kind proto port = true) :
    family = 2 ∧ dest = gateway ∧ kind = 1 ∧ proto = 6 ∧ port ∈ ports := by
  simpa [connects] using h

theorem narrowing {gateway family dest kind proto port : Nat} {small large : List Nat}
    (sub : ∀ p ∈ small, p ∈ large)
    (h : connects gateway small family dest kind proto port = true) :
    connects gateway large family dest kind proto port = true := by
  obtain ⟨f, d, k, t, member⟩ := destination_confined h
  simp [connects, f, d, k, t, sub port member]

end Purr.Tenant
