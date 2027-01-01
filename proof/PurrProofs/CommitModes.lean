/-!
# What an answer waits for, and what that costs

These are conditional inequalities. A measured median does not establish `Physical`,
which requires a lower bound on every request under consideration. The flush counts
describe an idealized uncontended path. They exclude a full queue, a failed write to
runtime memory, an uncovered job number, quorum waits and different CPU costs.
`lost_within` compares two assumed windows for one response sequence. No maximum
window for the running controller follows from it.

`proof/tla/CommitModes.tla` is about what stays safe, [FrontFiles](FrontFiles.lean) about how.
-/

namespace Purr.CommitModes

/-! ## Whoever waits for the drive -/

/-- A request: when the controller had it, when a drive confirmed what was decided, and when it
was answered. -/
structure Request where
  asked : Nat
  confirmed : Nat
  answered : Nat

/-- A flush takes `flush` at least, and cannot confirm what nobody had asked for when it began. -/
def Physical (flush : Nat) (r : Request) : Prop := r.asked + flush ≤ r.confirmed

/-- The promise of `CommitMode=disk`. -/
def DiskFirst (r : Request) : Prop := r.confirmed ≤ r.answered

theorem disk_first_waits {flush : Nat} {r : Request} (drive : Physical flush r)
    (promise : DiskFirst r) : r.asked + flush ≤ r.answered :=
  Nat.le_trans drive promise

/-- If Slurm answers within the time of one flush, nobody who keeps the promise is faster. -/
theorem disk_first_cannot_win {flush slurm : Nat} {r : Request} (slow : slurm ≤ flush)
    (drive : Physical flush r) (promise : DiskFirst r) :
    ¬ r.answered < r.asked + slurm := by
  have := disk_first_waits drive promise
  omega

/-- The requests of one client, each of them made when the one before is answered. -/
def InTurn : Nat → List Request → Prop
  | _, [] => True
  | since, r :: rest => since ≤ r.asked ∧ InTurn r.answered rest

/-- When the last of them is answered. -/
def finished : Nat → List Request → Nat
  | since, [] => since
  | _, r :: rest => finished r.answered rest

theorem client_time {flush since : Nat} {requests : List Request} (turns : InTurn since requests)
    (all : ∀ r ∈ requests, Physical flush r ∧ DiskFirst r) :
    since + requests.length * flush ≤ finished since requests := by
  induction requests generalizing since with
  | nil => simp [finished]
  | cons r rest ih =>
    obtain ⟨after, turns⟩ := turns
    have waits := disk_first_waits (all r (by simp)).1 (all r (by simp)).2
    have := ih turns fun q member => all q (by simp [member])
    simp only [finished, List.length_cons, Nat.succ_mul]
    omega

/-- However many flushes a drive does side by side: clients that wait for theirs get no more
answers in a time than it has flushes, each. `counts` are the answers of each client. -/
theorem clients_rate {flush time : Nat} {counts : List Nat}
    (each : ∀ n ∈ counts, n * flush ≤ time) : counts.sum * flush ≤ counts.length * time := by
  induction counts with
  | nil => simp
  | cons n rest ih =>
    have head := each n (by simp)
    have tail := ih fun m member => each m (by simp [member])
    simp only [List.sum_cons, List.length_cons, Nat.add_mul, Nat.one_mul]
    omega

/-- Numerical example only. A 2.3 ms p50 from a probe does not imply the premise. -/
theorem eight_clients_on_a_slow_drive {counts : List Nat} (eight : counts.length = 8)
    (each : ∀ n ∈ counts, n * 2300 ≤ 1000000) : counts.sum < 3575 := by
  have := clients_rate each
  rw [eight] at this
  omega

/-! ## Each mode -/

inductive Mode where
  | disk
  | crash
  | fast
  deriving DecidableEq, Repr

/-- How often an answer to a submission waits for a flush. -/
def submitFlushes : Mode → Nat
  | .disk => 1
  | .crash | .fast => 0

/-- How often `srun` does, from the request until it knows how the job ended. The job is decided on
and placed in one commit, and its end is another. In `crash` the order to start it waits. -/
def srunFlushes : Mode → Nat
  | .disk => 2
  | .crash => 1
  | .fast => 0

/-- Version 0.2.2: the node waited five times more, for records that a restart can do without
(`Reboot` in `proof/tla/Purr.tla` loses any of them). -/
def srunFlushesBefore : Nat := 7

/-- The time of something that takes `work` besides its flushes. -/
def time (work flush flushes : Nat) : Nat := work + flushes * flush

theorem time_mono {work flush few many : Nat} (fewer : few ≤ many) :
    time work flush few ≤ time work flush many :=
  Nat.add_le_add_left (Nat.mul_le_mul_right flush fewer) work

/-- With identical work and cost per flush, ordering follows from the assumed counts. -/
theorem modes_are_ordered (work flush : Nat) :
    time work flush (srunFlushes .fast) ≤ time work flush (srunFlushes .crash) ∧
    time work flush (srunFlushes .crash) ≤ time work flush (srunFlushes .disk) ∧
    time work flush (srunFlushes .disk) ≤ time work flush srunFlushesBefore ∧
    time work flush (submitFlushes .crash) ≤ time work flush (submitFlushes .disk) :=
  ⟨time_mono (by decide), time_mono (by decide), time_mono (by decide), time_mono (by decide)⟩

theorem early_answer_ignores_the_drive (work flush other : Nat) :
    time work flush (submitFlushes .crash) = time work other (submitFlushes .crash) := by
  simp [time, submitFlushes]

/-- At zero assumed waits, the comparison reduces to the rest of the work. -/
theorem early_answer_wins (work flush slurm : Nat) :
    time work flush (submitFlushes .crash) < slurm ↔ work < slurm := by
  simp [time, submitFlushes]

/-- `disk` is ahead exactly where a flush is shorter than what Slurm takes longer for the rest. -/
theorem disk_wins (work flush slurm : Nat) :
    time work flush (submitFlushes .disk) < slurm ↔ flush < slurm - work := by
  simp only [time, submitFlushes]
  omega

/-- Saved waits must cover any increased work and stalls on the response path. -/
theorem early_break_even (ordinary extra stalls flush : Nat) :
    time (ordinary + extra + stalls) flush (submitFlushes .crash) <
      time ordinary flush (submitFlushes .disk) ↔ extra + stalls < flush := by
  simp only [time, submitFlushes]
  omega

/-- Fewer modeled waits do not impose an ordering when non-I/O work differs. -/
theorem fewer_waits_can_be_slower :
    time 4 2 (submitFlushes .crash) > time 1 2 (submitFlushes .disk) := by decide

/-! ## Answering before placing

A submission is `submit` work, then `place` work: each task of an array is looked at and the
first ones are started. Done as a whole it is one commit, and everything waits for it. Split, the
submission is committed before the placing begins, and the drive works while the controller does.
The controller has one thread, so it says nothing until the placing is over, unless the answer
does not wait for the drive. The jobs can be in the log without a start in either case: that is
what every waiting job is, and `CommitModes.tla` has `Submit`, `Answer` and `Decide` as steps of
their own. -/

structure Turn where
  submit : Nat
  place : Nat
  flush : Nat

/-- When the answer is given in `disk`. -/
def Turn.answerWhole (t : Turn) : Nat := t.submit + t.place + t.flush
def Turn.answerSplit (t : Turn) : Nat := t.submit + max t.place t.flush

/-- When the first tasks are started in `disk` and `crash`, where that waits for the drive. The
second commit is flushed after the first. -/
def Turn.startWhole (t : Turn) : Nat := t.submit + t.place + t.flush
def Turn.startSplit (t : Turn) : Nat := t.submit + max t.place t.flush + t.flush

theorem split_answers_no_later (t : Turn) : t.answerSplit ≤ t.answerWhole := by
  unfold Turn.answerSplit Turn.answerWhole
  omega

/-- It costs the start nothing if the placing takes as long as a flush, which is why only large
arrays are split, -/
theorem split_starts_as_early (t : Turn) (large : t.flush ≤ t.place) :
    t.startSplit = t.startWhole := by
  unfold Turn.startSplit Turn.startWhole
  omega

/-- and never more than one flush. -/
theorem split_start_bound (t : Turn) : t.startSplit ≤ t.startWhole + t.flush := by
  unfold Turn.startSplit Turn.startWhole
  omega

/-- For a single job it would be a loss: nothing is gained for the answer that the start does not
pay for. -/
theorem split_is_no_gain_for_small_ones (t : Turn) (small : t.place ≤ t.flush) :
    t.answerWhole - t.answerSplit = t.place ∧ t.startSplit - t.startWhole = t.flush - t.place := by
  unfold Turn.answerWhole Turn.answerSplit Turn.startSplit Turn.startWhole
  omega

/-- Crossover for an assumed linear admission cost and a constant reference latency.
The coefficients and the first-task latency require separate measurements. -/
theorem array_wins (base each n slurm : Nat) (positive : 0 < each) :
    base + each * n < slurm ↔ base < slurm ∧ n < (slurm - base + each - 1) / each := by
  constructor
  · intro wins
    refine ⟨by omega, ?_⟩
    rw [Nat.lt_div_iff_mul_lt positive, Nat.mul_comm]
    omega
  · rintro ⟨_, few⟩
    rw [Nat.lt_div_iff_mul_lt positive, Nat.mul_comm] at few
    omega

/-! ## What a power cut takes -/

/-- How many of these answers were given in the last `window` before `cut`. -/
def lost (answers : List Nat) (cut window : Nat) : Nat :=
  answers.countP fun told => decide (told ≤ cut ∧ cut < told + window)

/-- For a fixed response trace, enlarging the assumed window cannot reduce losses. -/
theorem lost_within {short long : Nat} (answers : List Nat) (cut : Nat) (shorter : short ≤ long) :
    lost answers cut short ≤ lost answers cut long := by
  apply List.countP_mono_left
  intro told _ late
  simp only [decide_eq_true_eq] at *
  omega

/-- In `disk` nothing is told before the disk has it, so there is no such time. -/
theorem nothing_lost_without_a_window (answers : List Nat) (cut : Nat) :
    lost answers cut 0 = 0 := by
  unfold lost
  rw [List.countP_eq_zero]
  intro told _
  simp only [decide_eq_true_eq]
  omega

end Purr.CommitModes
