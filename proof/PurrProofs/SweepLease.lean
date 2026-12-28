/-!
# Fenced task receipts

One array element in one allocation attempt. The enclosing controller checks
the attempt and caller before entering this machine. A grant is live on a
half-open interval. The model concerns accepted results, not any external
side effects performed by a disconnected process.
-/

namespace Purr.SweepLease

structure Ticket where
  task : Nat
  generation : Nat
  worker : Nat
  sequence : Nat
  deriving DecidableEq

def fresh (held sent : Ticket) (now due : Nat) : Bool :=
  decide (held = sent ∧ now < due)

theorem fresh_iff (held sent : Ticket) (now due : Nat) :
    fresh held sent now due = true ↔ held = sent ∧ now < due := by
  simp [fresh]

theorem past_due {now due : Nat} (late : due ≤ now) (held sent : Ticket) :
    fresh held sent now due = false := by
  simp [fresh, Nat.not_lt_of_ge late]

theorem old_generation {held sent : Ticket} (stale : sent.generation < held.generation)
    (now due : Nat) : fresh held sent now due = false := by
  have h : held ≠ sent := by
    rintro rfl
    exact Nat.lt_irrefl _ stale
  simp [fresh, h]

inductive Cell where
  | ready (generation : Nat)
  | leased (ticket : Ticket) (due : Nat)
  | settled (ticket : Ticket) (code : Nat)
  | exhausted
  deriving DecidableEq

inductive Input where
  | pull (task worker sequence now duration : Nat)
  | report (sent : Ticket) (now code : Nat)
  | expire (now limit : Nat)

def step (s : Cell) (a : Input) : Cell :=
  match s, a with
  | .ready g, .pull t w seq n d => .leased ⟨t, g, w, seq⟩ (n + d)
  | .leased h due, .report t now code =>
    if fresh h t now due then .settled t code else s
  | .leased h due, .expire now limit =>
    if now < due then s
    else if h.generation < limit then .ready (h.generation + 1)
    else .exhausted
  | _, _ => s

theorem settle_iff (h t : Ticket) (due now code : Nat) :
    step (.leased h due) (.report t now code) = .settled t code ↔
      h = t ∧ now < due := by
  simp [step, fresh]

theorem idempotent (s : Cell) (t : Ticket) (now code : Nat) :
    step (step s (.report t now code)) (.report t now code) =
      step s (.report t now code) := by
  cases s with
  | leased h d =>
    by_cases ok : fresh h t now d = true <;> simp [step, ok]
  | _ => rfl

theorem settled_stays (t : Ticket) (code : Nat) (trace : List Input) :
    trace.foldl step (.settled t code) = .settled t code := by
  induction trace with
  | nil => rfl
  | cons a rest ih => cases a <;> exact ih

theorem no_early_retry {now due : Nat} (live : now < due) (h : Ticket) (limit : Nat) :
    step (.leased h due) (.expire now limit) = .leased h due := by
  simp [step, live]

theorem redistribution_fences_old_holder (h : Ticket) {now due limit : Nat}
    (late : due ≤ now) (room : h.generation < limit) (w seq d stamp code : Nat) :
    let ready := step (.leased h due) (.expire now limit)
    let current := step ready (.pull h.task w seq now d)
    step current (.report h stamp code) = current := by
  have stale : fresh ⟨h.task, h.generation + 1, w, seq⟩ h stamp (now + d) = false :=
    old_generation (Nat.lt_succ_self _) _ _
  simp [step, Nat.not_lt_of_ge late, room, stale]

theorem fewer_grants_left (g limit : Nat) (room : g < limit) :
    limit - (g + 1) < limit - g := by omega

theorem exhausted_stays (trace : List Input) :
    trace.foldl step .exhausted = .exhausted := by
  induction trace with
  | nil => rfl
  | cons a rest ih => cases a <;> exact ih

end Purr.SweepLease
