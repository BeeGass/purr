# Controller experiments

**Follow-up.** The [six-policy confirmation study](controller-confirmation.md)
uses 50 new seeds and two-day traces. It reduced the wide-job tail at
the expense of other jobs. Both guarded controllers missed promotion.

**Keep the production controller as the default.** In this experiment, an
extended Kalman filter with a runtime prior, demand forecast and feedback
(`FullEkf`) is worth testing in shadow mode. It cut mean wait by 8.8% on
the mixed synthetic workload, at the cost of a longer tail for some wide
jobs. Its advantage did not carry over consistently to historical data.
The experiment changes no installed service, package, priority or power limit.

[Run the experiment](../bench/controllers/README.md) ·
[Download the tables](../bench/results/controller-study/) ·
[Compare actual Purr and Slurm binaries](../bench/README.md#test-against-stock-and-tuned-slurm)

## What changed for waiting jobs

A paired run starts with 256 jobs on 32 identical slots. Each policy sees
the same arrival times, requested widths, limits and realized durations for
a given seed. Each point below is a mean across 19 seeds at 85% offered
load. A negative difference means less waiting.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/figures/controllers-dark.svg">
  <img src="../.assets/figures/controllers-light.svg" width="100%" alt="Mean wait and 95 percent paired intervals for 18 alternatives to Purr. Full EKF reduces the mean by 56 seconds but adds 110 seconds to wide-job p95.">
</picture>

| Policy | Mean wait (s) | p95 wait (s) | Wide-job p95 (s) | Bounded slowdown | Advice cost (µs/tick) |
|---|---:|---:|---:|---:|---:|
| Purr, default depth 100 | 637.1 | 2,608 | 4,507 | 2.86 | — |
| One reservation, raw limits | 613.5 | 2,539 | 4,664 | 2.85 | — |
| GP + iterated filter | 605.2 | 2,609 | 4,623 | 2.65 | 8.49 |
| GP + iterated smoother | 616.0 | 2,660 | 4,624 | 2.69 | 52.25 |
| Smoother + jump forecast | 574.4 | 2,460 | 4,720 | 2.60 | 51.15 |
| Full, EKF | 581.1 | 2,419 | 4,617 | 2.68 | 3.84 |
| Full, iterated EKF | 587.5 | 2,461 | 4,672 | 2.71 | 8.33 |
| Full, iterated smoother | 588.2 | 2,456 | 4,675 | 2.72 | 51.61 |
| Full, iterated smoother, depth 100 | 596.4 | 2,484 | 4,618 | 2.69 | 50.61 |

The p95 columns average per-seed nearest-rank percentiles. A wide job
requests at least nine slots. Advice cost divides total advisory computation,
including completion updates, by the total number of control ticks. It
excludes placement. [Per-run measurements](../bench/results/controller-study/queue.csv)
also give p50, p99, per-size tails, worst group slowdown, occupancy, useful
work, idle capacity with a queue, retries, reservation slippage and timing.

**How much comes from the model?** Merely changing Purr's reservation
depth from 100 to one saved 23.7 s of mean wait. Against that matched
one-reservation control, `FullEkf` saved another 32.4 s (95% paired
interval 7.4–63.3 s). Against default Purr, it saved 56.0 s (27.8–89.6 s)
and won 14 of 19 seeds. Useful occupancy was 77.46% versus 77.44%.
The interval for the change in occupancy spans zero. The scheduler moved
work earlier for some users without establishing a throughput increase.

**Who waited longer?** On the burst workload, `FullEkf` reduced mean
wait by 10.6% but increased wide-job p95 by 472.6 s (95% interval
105.8–851.6 s). This is the strongest reason to hold deployment. On
mixed arrivals the wide-job difference was +109.8 s, with an interval
from −253.5 to +485.1 s. The forecast-only combination had the lowest
mixed mean on this sample, yet its wide-job p95 was also higher.

The [paired table](../bench/results/controller-study/paired.csv) compares
each policy with both Purr and the one-reservation control. Each comparison
resamples complete matched seed differences 2,000 times. Intervals are
pointwise and exploratory. Selecting the strongest of 19 policies after
looking at these data can overstate its advantage. The trials are independent
synthetic seeds, not 19 weeks of production history.

## Historical replay

We replayed 11,852 eligible rows from eight days of the
[JSSPP Frontier archives](https://www.jsspp.org/workload/index.php?page=frontier25).
Dates were fixed by the calendar, one Monday per quarter in 2024 and
2025. Each run began empty, retained the recorded interarrival gaps
and used a nominal 9,856 whole-node slots. No progress sensors were
fabricated. Each control sees elapsed time and prior completions.

| Window | Jobs | Purr (s) | One reservation (s) | GP (s) | Full EKF (s) |
|---|---:|---:|---:|---:|---:|
| 2024-01-08 | 776 | 11.92 | 12.07 | 12.07 | 12.07 |
| 2024-04-08 | 1,113 | 4.20 | 4.20 | 4.20 | 4.20 |
| 2024-07-08 | 961 | 38.04 | 21.86 | 21.46 | 21.86 |
| 2024-10-07 | 2,895 | 1,152.10 | 604.26 | 600.95 | 606.06 |
| 2025-01-06 | 1,792 | 0.00 | 0.00 | 0.00 | 0.00 |
| 2025-04-07 | 2,023 | 409.81 | 485.08 | 450.03 | 452.79 |
| 2025-07-07 | 838 | 2.30 | 2.30 | 2.30 | 2.30 |
| 2025-10-06 | 1,454 | 133.17 | 133.17 | 133.17 | 133.17 |
| Equal-weight mean of the eight daily means | | **218.94** | **157.87** | **153.02** | **154.06** |

These are simulated waits in seconds. No progress sensors means no online
filter corrections. `FullEkf`, `FullIekf` and `Full` produced identical
launch fingerprints on each trace. Their historical results test ranking
and placement, and cannot establish which filter is better.

Full EKF won two days, lost two
and tied four against default Purr. October 2024 accounts for most of the
aggregate improvement. The one-reservation baseline already captures most
of that day's gain. With the original planning depth, the full smoother
averaged 228.94 s across the eight days. The simpler GP deserves a place
in any follow-up trial.

The initial 256-job prefixes showed no difference in mean wait among the
policies. Six prefixes had zero wait throughout. The overlapping prefixes
are retained as a check on sample selection. See the
[public outcomes](../bench/results/controller-study/frontier.csv),
[input inventory](../bench/results/controller-study/frontier-audit.json)
and [selection, limitations and source acknowledgment](../bench/controllers/README.md#frontier-data).
These slices exclude prior-day occupancy and do not reconstruct the
historical site's full scheduling environment.

## Which controllers ran

| CSV name | Information or control added |
|---|---|
| `Purr`, `Easy` | The real Rust scheduler with 100 reservations or a single protected reservation, respectively. Both use requested limits. |
| `Oracle` | One reservation with the true duration supplied in advance. Diagnostic only. A point oracle can change packing and need not minimize waiting. |
| `Short` | Requested duration and age, with no learned model. |
| `Gp` | Matérn-3/2 Gaussian process on completed log runtime ratios. |
| `Linear`, `Ekf`, `Iekf`, `Ieks` | GP prior with a transformed linear filter, one nonlinear update, an iterated update, or a 16-observation fixed-lag smoother. |
| `Intrinsic` | Smooth the contention correction to the label learned on completion. Bound the log correction and shrink it when uncertain. |
| `Sde`, `Pid`, `Mpc` | IEKS with the jump forecast, PID, or finite-horizon feedback separately. |
| `FullEkf`, `FullIekf`, `Full` | Joint forecast and Riccati feedback with the indicated filter or the smoother. |
| `Guarded` | Full smoother with stronger aging and a variance-dependent weight on the size and fit preferences. |
| `Full100`, `Guarded100` | Same advice with Purr's default planning depth. |

The adaptive variants use depth one unless their name ends in `100`.
They rank pending jobs through [the scheduler's priority interface](../crates/core/src/sched.rs).
A protected head retains priority. A forecast of the next gap can raise
the rank of a candidate. The scheduler still checks the entire requested
duration against actual resource availability and higher-priority plans.
No prediction shortens a hard limit, kills a job or changes a physical
power cap. A reserve or power target is a soft preference on the width
of a proposed launch. This is not a power-management result.

[Independent replay](../bench/results/controller-study/reference.csv) also
runs the existing [Slurm scheduling model](../crates/sim/src/replay/slurm.rs)
with and without its timers. Its mixed-load mean waits were 661.9 s and
638.1 s. The two Purr controls matched the independent driver on mean
wait, p95 and slowdown in all 266 fault-free comparisons. Only the
[separate live benchmark](../bench/README.md) actually launches Slurm.
It tests the production binaries, not the experimental rankings.

## When the model is wrong

The [calibration experiment](../bench/results/controller-study/calibration.csv)
scores all estimators on the same synthetic sensor streams. At each elapsed
quartile it uses only observations already available. A separate generator
integrates work under correlated contention and noise. That signal differs
from the filter's assumed observation curve. Each trained stream begins
with 192 disjoint training jobs. Eight seeds supply 192 evaluation jobs
each. Timeouts contribute to the capped-duration scores and are excluded
from further GP training.

| Mean absolute remaining-time error halfway through a job (s) | GP | Linear KF | EKF | IEKF | IEKS |
|---|---:|---:|---:|---:|---:|
| Cold prior at five times intrinsic duration | 1,823 | 442 | 216 | **174** | 184 |
| Trained, ordinary conditions | **124** | 407 | 155 | 137 | 142 |
| Trained, contention pulse | **124** | 469 | 261 | 235 | 253 |
| Same pulse with a sensor gap | **124** | 560 | 337 | 323 | 327 |
| Duration shift after training | **245** | 609 | 290 | 255 | 260 |

The cold GP entry is a fixed prior centered on the request with log
variance 1.1. It receives no training in that case. Iteration helped
the bad prior. With training, the simple GP was often
more accurate. An interval that is too narrow can look decisive at
the cost of wrong fit decisions. Under the duration shift the GP's
nominal 80% bound covered about 46% of jobs at halfway. IEKF covered
about 83%. Its intrinsic scalar normalized squared error was 4.69, well
above the ideal value of one. An accurate mean and calibrated uncertainty
are distinct goals. See the table for log RMSE, 32-quantile CRPS estimates,
coverage by size, and prior innovation mean, variance and lag-one correlation.

The [iterated update](https://doi.org/10.1109/9.250476) holds the prior
fixed across Gauss–Newton iterations. The [smoother](https://doi.org/10.1137/0804035)
solves a linearized trajectory problem by filtering and a backward pass.
The tests compare it with an independent dense solve. Neither method
guarantees the global optimum of a nonlinear fit. A line search checks
descent. The completion model places 95% progress at the estimated
duration. The sigmoid midpoint occurs earlier. For survival,
the readout inverts the conditional tail directly, then clips at the
hard limit. Repeated reads never feed the survival observation back.

## Failure and recovery

At the middle submission of each mixed trace, one event occurs. A controller
restart pauses dispatch for 90 s, rebuilds Purr from surviving allocations
and queued requests, and discards learned state. A capacity fault removes
10 of 32 slots for 600 s. Interrupted jobs repeat from the beginning.
A separate producer stall or malformed sensor stream lasts 600 s.
Stale or invalid advice is discarded and scheduling continues with
neutral priorities and the existing protected head.

| Policy | Restart cohort (s) | Capacity-loss cohort (s) | Interrupted work lost (slot-s) | Late heads after capacity loss |
|---|---:|---:|---:|---:|
| Purr | 2,483 | 3,106 | 9,234 | 3 / 1,004 |
| One reservation | 2,370 | 2,938 | 8,295 | 2 / 1,005 |
| Full EKF | 2,461 | 3,087 | 9,879 | 3 / 1,100 |
| Full IEKF | 2,475 | 3,280 | 8,611 | 3 / 1,091 |
| Full IEKS | 2,475 | 3,276 | 8,611 | 3 / 1,085 |
| Guarded | 2,412 | 3,125 | 8,551 | 3 / 1,045 |

Cohort time starts **after service returns** and ends when every job
waiting at restoration has started. It includes queueing behind other
work. It is different from process startup time. The cohort itself may
differ by policy. Across all policies, the tracked head was late 48 times
in the capacity-loss runs and twice in restart runs. There were no late
tracked heads in the other nine cases. A permanently lost node, a
partitioned network and actual WAL corruption require separate system tests.

The replay records occupied slot-seconds exactly between events. Useful
occupancy removes lost attempts. The per-job bounded slowdown is the
larger of one and total response time divided by the larger of 10 seconds
and useful runtime. Area-weighted flow time weights response by useful
slot-seconds. Steady occupancy uses the interval between the 10th and 90th
percentile arrivals. Wait metrics include every admitted job so that a
long-draining policy cannot hide its last jobs. Settling requires 180
seconds continuously at or below the pre-fault queue length. A blank
observation is missing evidence, never an automatic zero.

## What the CPU actually spent

[Kernel timings](../bench/results/controller-study/cost.csv) come from
an optimized Linux build on a Ryzen 9 9950X3D in a six-thread allocation
on a shared machine. The clock-pair control and maxima are included.
Use these as measurements of this run, not upper bounds.

| Operation | Median | p99 |
|---|---:|---:|
| Snapshot and lookup, 16,384 entries, four readers | 60 ns | 120 ns |
| GP refit and prediction, 64 points | 37.14 µs | 107.16 µs |
| EKF update | 0.18 µs | 0.21 µs |
| Iterated EKF update | 1.06 µs | 1.46 µs |
| IEKS append, 16 observations | 19.95 µs | 72.86 µs |
| IEKS append, 64 observations | 75.68 µs | 139.87 µs |

With 10,000 active and 10,000 pending jobs, a direct, synchronous smoother
update and publication took a median 175 ms over 20 samples. The slowest
was 219 ms. This bypassed the threaded mailbox, which rejects frames
above 16,384 total running, pending and finished entries.

The [threaded worker test](../bench/results/controller-study/actor.csv)
used one running job and 256 pending jobs. The reader held an
immutable view with an epoch and an expiry time. An old view was rejected
after expiration, lost input, overload and worker replacement. The measured
median from submission to readable advice was 89 µs on 128 small frames.
Queue replay uses request and completion events and a deterministic
60-second sampling cadence with 90-second expiry. The live-thread test
uses a 30-second lifetime. Neither test measures an installed-path SLA.
