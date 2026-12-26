# Proofs about the scheduler

A Lean 4 model of the scheduler in `crates/core/src/sched`, proofs about the model, and a
test that the model and the Rust code decide the same. The proofs are about the model. That
they hold of the code rests on the test and on the assumptions listed below.

`tla/` holds the model of the protocol between controller and nodes; it has its own README.

## Running it

```
just prove          # or proof/check.sh
```

builds the model and the proofs (warnings are errors), audits them (`AuditRunner.lean`: no
`sorry`, no axiom beyond `propext`, `Classical.choice` and `Quot.sound`, no unsafe or
replaced code, no file left out) and runs the comparison and the recorded counterexamples.
It needs `elan`; `lean-toolchain` pins the version, and there are no packages, not even
Mathlib. A build from nothing takes under half a minute on four CPUs.
`PURR_CONFORM_CASES=100000` compares more random problems. Without Lean the comparison
test says that it was skipped.

## Files

| Lean | Models | Holds |
|---|---|---|
| `Vec`, `Skyline` | `skyline.rs` | step functions of free resources |
| `Node` | `node.rs`, `shape.rs` | what fits a node, what a job takes of it |
| `Place`, `PlaceLaws` | `place.rs` | on which nodes, now or at the earliest |
| `Shape` | `request.rs` (`work_out`), `shape.rs` | from a request to a shape, the comparison of shapes |
| `Sched` | `sched.rs`, `pass.rs`, `queue.rs` | the queue, the pass, the operations between passes |
| `Ledger`, `Invariant`, `Pass` | | no oversubscription |
| `Order` | | jobs behind decide nothing for jobs ahead |
| `Shortcuts` | | what the pass skips changes nothing |
| `Starvation` | | the first waiting job keeps its promise |
| `Conform/Main.lean` | | the model as a program, one command a line |

## What the model covers

The queue and its ranks, passes begun anew and continued, reserve depth and the bound on
starts per call (the bound on what is looked at per call ends a call in the same way and is
tested: `a_pass_in_pieces_equals_one_pass`), reasons for waiting, array limits, one job in
several partitions, partition
policy (state, time, node and memory limits, default memory, tiers, exclusive), required and
excluded nodes, jobs on one node and on several, CPUs and cores, memory per node, CPU, GPU
or whole, counted resources with and without models, devices whole and shared, exclusive
jobs, the grace time, jobs past their limit, `free_node`, `set_end`, `set_usable`,
`set_throttle`, `dequeue`, rebuilding with `hold`, `estimate` and `check`.

## What it does not cover

- **Which** cores, and which of several equally good devices. The model counts cores. It
  assumes that `set_spots` and `set_slowed` were never called; with them only the choice
  among places that fit changes.
- **Guests**: partitions with `Spare`, lending (`Lend`), eviction and owners that wait for
  guests (`guests.rs`, `node/beside.rs`). No theorem here says anything about a cluster with
  a `Spare` partition. See *Open* below.
- The cache of shapes by request, the sharing of candidate lists, and the table of what nodes
  have free at most (`tops.rs`): the model works each shape out anew and looks at every node.
  The code with these shortcuts is compared with the model, and with itself without them.
- **How** the earliest start on several nodes is found. The model tries every instant at which
  something changes on some node. The code looks at a node only when that one can take more
  (`sweep.rs`). It is compared with the model, and with trying every instant. Nor does the model
  know that the code searches only once in a pass for each kind of job that has no time at all.
- `explain.rs` and the statistics.
- **Reservations** (`reserve.rs`), which are tested with random histories
  (`machine/tests/reserve_histories.rs`), and with them the table of how long nodes are there
  (`openings.rs`), by which `beyond_room` also tells that no node is there for long enough.
- Node features and `--constraint`, which narrow the list of nodes a job can go to.
- Nodes that are expected back in a moment (`set_expected`), which only changes the reason that
  waiting jobs are given.
- The controller (`machine/`): priorities, dependencies, arrays beyond their running limit,
  accounting, and persistence.

## What is proven

Names are theorem names in `PurrProofs/`. "Instant" means every instant, not only the
ends of segments.

### Skylines

- Taking an amount out of `[a, b)` changes what is free by exactly that amount at every
  instant inside and not at all outside; giving back likewise: `Sky.value_take`,
  `Sky.value_give`. Merging equal segments changes nothing: `Sky.value_merge`. Moving a
  skyline up to now changes nothing from now on: `Sky.value_advance`.
- `window_min` is the minimum over the window: `Sky.windowMin_le`, `Sky.le_windowMin`.
- `earliest`, with its shortcuts, returns the first instant from `from` on at which the
  window fits, and nothing only if there is no such instant: `Sky.earliest_some`,
  `Sky.earliest_none`. For a well-formed skyline within its capacity and a test that more
  free resources never turn down.

### Placement

`place` and `earliest` over nodes return only valid assignments and find one whenever there
is one, `earliest` at the earliest instant: `place_valid`, `place_complete`,
`earliest_valid`, `earliest_first`. No node of a valid assignment takes fewer tasks than the
others would leave for it, so nodes with room for less are passed over: `Valid.floor_le`. Nor
does any take more than some empty node has room for: `valid_most`. A node's `fits` is monotone,
so that choosing between devices is covered, what a job takes was free and is enough, and the
record of an allocation gives back what was reserved: `Node.fits_mono`, `Node.demand_le`,
`Node.fits_demand`, `Node.amountOf_demand`, `Node.maxTasks_spec`.

### No oversubscription

For every state a controller can reach (`Reachable`, with `Step` listing the operations),
whatever rule compares shapes:

- On every node and in every dimension the running jobs hold no more than there is:
  `Reachable.fits`.
- After a pass, on every node, in every dimension, at every instant from now on, what is
  free, what running jobs hold until their ends and what planned jobs will hold add up to
  the node: `Reachable.run_books`.

### Backfilling never delays anyone ahead

- What a pass has done after looking at the first `k` queue positions does not depend on
  the jobs from position `k` on: `walk_cut`.
- Queueing a job behind everyone and then walking the rest is the same as walking and then
  queueing, so a continued pass is one pass over the longer queue: `walk_enqueue`,
  `walk_continued`. **At one instant**: a pass continued later tries the new job from the
  later instant.

### The shortcuts change no decision

- A shape that could not start cannot start after more was taken: `Fails.shrunk`.
- A shape that `at_least_as_hard_as` a failed one cannot start either: `Fails.harder` with
  `hardSound_atLeastAsHard`.
- While no job is past its end, time passing starts nothing: `Fails.later`.
- A shape that asks more of every node than any had free when the pass began
  (`beyond_room`) has no place: `beyondRoom_fails`.
- Together: in every reachable state a pass gives the same starts, reasons and state (but
  for its memory) as a pass that remembers nothing, compares nothing and tries to place
  everything it looks at: `Reachable.run_plain`, `Reachable.run_forget`.

### No starvation

The **promise** to a job is an instant `B`: the running jobs leave room for it from `B` on,
and a pass that may be continued has planned it at `B` or earlier and keeps that room from
the jobs behind it (`Waits`). The job is the **head**: every entry ahead of it is removed or
may not start under its partition's policy.

- **A promise arises** when a pass begins anew and has, on reaching the job, planned and
  remembered nothing and has starts left, as when every job ahead was started, blocked or
  removed: it starts the job or plans it: `first_plan`. If the job fits the machine with
  nothing on it, it is promised no later than any instant after now by which all running
  jobs are expected to have ended. So the wait is at most the longest time any running job
  still has (limit and grace).
- **A pass** starts the job or keeps the promise. The promise moves only if some job is past
  its expected end when the pass begins, and then to the next instant at most: `Waits.run`.
- **Any history** of the events below keeps it: `Waits.events`. However many such events
  there are, the promise is never later than the larger of `B` and one instant after the
  last (`Events.promise_le`), and stays `B` if no pass finds a job past its end
  (`Events.punctual`).
- **It is kept**: the first pass at `B` or later that finds no job past its end starts the
  job: `Waits.starts`, `no_starvation`.

The events are: time passes; a running job ends on a node, or is given an earlier end; a job
is queued that ranks behind this one, or another is dequeued; a node enters service; an
array limit changes; a pass runs. **Not** among them, so assumed not to happen: a job is
queued ahead of it, a node leaves service, a running job is given a later end (that includes
an owner that waits for guests), or the controller restarts. The job must not be held back
by the limit of its own array, and no job ahead of it may be: a job ahead that is held by
its array limit can become eligible later and then goes first.

*Not* true, and not claimed: that the planned start of a job further back never moves later.

## What is only tested

- **That the model is the code.** `crates/core/tests/lean_conformance.rs` runs random
  histories through both and requires the same starts, places, planned instants, reasons,
  free resources and estimates after every operation: 10,000 problems on one to four or nine
  to fourteen nodes (weights, GPUs whole and in shares under two names, counted resources of
  several models, partitions with tiers, states and memory limits, grace, reserve depth,
  equal instants, continued passes, overdue jobs, rebuilding), and 5,000 problems on
  skylines alone. It also checks that no core is given to two jobs.
- **That the comparison has teeth.** Bugs were planted one at a time in a private copy of
  the scheduler. On the scheduler as it was before the work on guests all 21 were caught
  (skylines, placement, ties, the comparison of shapes, the memory of failures, shared and
  counted resources, reasons, passes given up). On the current one: seven in what has changed
  since and five of the earlier ones again; eleven are caught. The one that survives, dropping
  the check that an exclusive job finds every device free, makes no difference without spare
  partitions, since a job holds devices only along with cores.
- Guests: `crates/core/src/sched/tests/hospitality/`, not part of this model.

## What ties the model to the code

The theorems hold of the code if the code computes what the model computes (tested above)
and if:

1. The controller calls the scheduler as `Step` says. Numbers in a request are `u32` and a
   partition lists each node once; a job is queued only while it is neither running nor
   queued; ends are no later than `FAR`; only a node with cores enters service; `hold` is
   called only before anything is planned, for a job that is neither running nor queued, on
   nodes that still have everything their jobs hold (`Core::is_settled`), and every job
   holds a core on each of its nodes.
2. Instants are not negative and below `FAR` (`i64::MAX / 4` milliseconds).
3. No partition has `Spare` or `Lend`, and `set_spots` and `set_slowed` are not called.

Arithmetic that saturates in the code saturates in the model. One known difference:
`gpus_on_node` adds `u32` without saturating, while the model's sum cannot overflow. It takes
requests for more than 2^32 GPUs a node, which are rejected (a debug build panics first).

## Where the code was wrong

Each was found by modelling or comparing, confirmed by a test and fixed. The tests are in
`crates/core/tests/scheduler_counterexamples.rs` unless named otherwise.

| Case | Effect | Fix |
|---|---|---|
| `a_whole_node_job_starts_although_a_per_cpu_job_cannot` | `--mem=0` counted as harder than `--mem-per-cpu`; the job was planned for now and never started | one-node shapes have as candidates only nodes that hold all their tasks |
| `an_exclusive_job_waits_for_a_node_that_is_large_enough` | the same for exclusive jobs, whatever their CPU count | an exclusive job needs all cores and at least those of its tasks; the comparison was narrowed |
| `comparing_huge_shapes_does_not_overflow` | `u32` overflow in the comparison | computed in `u64` |
| `a_whole_gpu_is_not_shared_with_another_job` | under a sharing name other than `shard`, 150 of 100 units of a GPU were given out | a request for a device and a share of it is refused |
| `a_rebuilt_scheduler_remembers_which_counted_resource_is_held`, `counted_resources_of_several_models_add_up` | after a restart a counted resource was booked under another model, and given twice | the allocation records from which entry of the node each amount came |
| `a_job_without_duration_still_holds_its_resources`, `an_owner_cannot_oversubscribe_memory_with_a_zero_limit` | a limit of zero held nothing; two jobs of 30 GB started on 48 GB | a job holds for at least one instant |
| `the_first_job_is_not_delayed_by_late_reports` | late reports moved the head's plan a minute, and backfill delayed it | an overdue job is expected back at once |
| `a_job_that_starts_in_another_partition_gives_its_planned_place_back` (in `sched/tests.rs`) | a job planned under one partition and started under another left its plan behind, which held a place and used up one of the pass's plans | the pass gives itself up |

## Open

**Owners that wait for guests.** An owner that is backfilled beside guests starts only when
they are gone, and is over that much later. It could put off the first waiting job again and
again: modelling it showed ten rounds that took a planned start from 600 s to 1480 s. It is now
placed only where there is time for its limit and for the grace of the guests. That this is
enough is tested with random histories (`guests_do_not_put_off_the_first_job` in
`hospitality/histories.rs`) and not proven.

On the guarantee in `docs/design/spare-capacity.md` that owners start exactly as they would
without guests: whether **one** owner has a place is decided from skylines that guests are
not in, which in the model is true by construction, so a theorem would say nothing. Over a
whole pass it holds only while every owner gets the nodes it would have got, as that
document says: two nodes of one weight and different size (8 and 6 cores) are enough for a guest
on the smaller to send an owner of 3 CPUs to the larger, where one of 7 behind it no longer
fits.
