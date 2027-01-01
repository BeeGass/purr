# Can extra reservations protect wide jobs?

**Yes, with a substantial cost to other jobs. Neither candidate qualifies for deployment.**
On new burst traces, the guarded EKF reduced wide-job p95 wait by 45.2%
but raised all-job p95 by 22.9%. The raw width policy captured nearly all
the wide-job gain without a learned runtime model. Both guarded policies
also missed the calibration and recovery requirements.

This is the follow-up to [19 exploratory policies](controller-experiments.md).
Production Purr keeps its current behavior. The scheduler hook is compiled
only with the `reservation-experiment` feature. No daemon or installer
selects it. The default experiment excludes the iterated smoother.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/figures/wide-jobs-dark.svg">
  <img src="../.assets/figures/wide-jobs-light.svg" width="100%" alt="Compared with default Purr, the four tiered policies reduce wide-job p95 wait by about 3,000 seconds and increase all-job p95 by roughly 1,000 seconds.">
</picture>

## The six policies

Every row below used the same 50 new seeds (1001–1050). Each seed supplied
256 jobs on 32 slots at 85% offered load. Six cases per seed give 1,800
replays. Trials use the same placement engine and check the entire requested
duration. Only the oracle in the earlier experiment can see future runtime.

| Policy | Protection and advice | Mixed mean (s) | Burst wide p95 (s) | Burst all p95 (s) | Burst slowdown |
|---|---|---:|---:|---:|---:|
| Purr | Unmodified depth 100 | 637.0 | 6,736 | 4,639 | 4.56 |
| Easy | One reservation at the raw limit | 607.2 | 6,653 | 4,555 | 4.44 |
| WidthTiered | Head plus at most two aging wide jobs | 653.2 | 3,719 | 5,612 | 4.87 |
| GpSde | Width tiers, GP and demand forecast | 653.1 | 3,636 | 5,768 | 4.34 |
| GuardedEkf | Width tiers, GP, forecast, adaptive EKF and online upper quantiles | 668.7 | 3,690 | 5,701 | 4.30 |
| GuardedIekf | Guarded version with an iterated update and Riccati feedback | 671.3 | 3,739 | 5,775 | 4.52 |

Numbers are averages of per-seed statistics. Lower is better for these
columns. [All runs](../bench/results/controller-study/confirmation/followup.csv)
include per-width tails, weighted flow time, idle capacity, occupied and
useful slot time, failed attempts and fallback time. The two guarded
variants change both the update algorithm and feedback. Their difference
cannot isolate the effect of iteration or MPC alone.

A wide job needs **more than one quarter** of the nominal slots, giving
a threshold of 9 on 32 slots and 2,465 on 9,856. The [tier rule](../bench/controllers/src/tier.rs)
keeps the current protected head. At 600 seconds the two oldest eligible
wide jobs behind it can each earn a named reservation. The scheduler cannot
give an unused extra reservation to another job. For learned advice, variance
damps the bounded preference. At the gate, a wide job loses any negative
model adjustment. Positive adjustments fade to zero by 1,800 seconds.
Thereafter age takes precedence over unprotected model scores. Capacity,
previously protected jobs and hard limits still matter. This prevents
unbounded model-driven bypass but cannot promise a particular launch time.

## What passed the promotion tests

The [decision table](../bench/results/controller-study/confirmation/gates.csv)
records all 24 directional statistical tests, four historical observations
and two open operational requirements. The family covers both candidates.
Each synthetic contrast uses the same 50 seeds, paired by workload.
The statistical tests use one-sided Student t probabilities on seed-level
contrasts and Holm step-down adjustment at familywise 5%. The reported
two-sided 95% simultaneous intervals use the more conservative Bonferroni
critical value. This approach assumes independent seeds and approximately
normal sampling errors for the means. It is less informative for very rare
events such as a delayed head. An unfavorable sample mean fails the gate.
That alone does not establish a statistically significant regression.

| Contrast, candidate minus control | Guarded EKF | Guarded IEKF | Required result |
|---|---:|---:|---|
| Burst wide-job p95 vs Purr (s) | −3,046 [−3,927, −2,165] | −2,997 [−3,895, −2,099] | At most +60, both pass |
| Mixed mean wait vs WidthTiered (s) | +15.5 [−39.1, +70.2] | +18.1 [−31.2, +67.5] | Below zero, neither passes |
| Capacity-loss recovery vs Purr (s) | +166 [−409, +741] | +121 [−399, +641] | At most zero, neither passes |
| Capacity-loss recovery vs Easy (s) | +106 [−459, +671] | +61 [−448, +570] | At most zero, neither passes |

Recovery measures how long the jobs waiting when capacity returned took
to start. Ten slots went offline for 600 s, interrupting running jobs.
There were 4 late tracked heads in 2,897 plans with Guarded EKF, 6 in
2,927 with Guarded IEKF, 2 in 2,639 with Purr and 2 in 2,663 with Easy.
The gate compares the per-seed late rates against both controls. Neither
candidate established parity. Replaying the failure with identical
arrivals changes which jobs are interrupted when the policy changes.

## What happened to uncertainty

The filter computes the normalized innovation squared (NIS) from the
predicted state, divided by the number of available observation channels.
It separately tracks signed, standardized progress residuals and their
lag-one persistence. A high, persistent residual raises process noise
and can widen the next job's prior within its signature. A transient
spike increases observation noise. Scales are bounded. These are
diagnostic hypotheses, not a way to identify the cause of a sensor error.

The [online calibrator](../bench/controllers/src/conformal.rs) records
one forecast at the first usable observed update, before the job ends.
It retains up to 128 probability-integral-transform scores. An upper
miss moves the adaptive error target downward. The adjusted 80% point
comes from an empirical rank, with interpolation above the median.
Capped bounds and censored outcomes do not enter the score window.
[Update counts](../bench/results/controller-study/confirmation/diagnostics.csv)
include exclusions. Clipping, selection and the difference between early
and halfway forecasts preclude a universal coverage guarantee.

| Halfway evaluation | GP control | Guarded EKF | Guarded IEKF | Target |
|---|---:|---:|---:|---|
| Trained mean absolute error (s) | 125.18 | 156.14 | 137.71 | At most 131.44 |
| Cold fivefold prior error (s) | 1,863.58 | 216.84 | **177.20** | At most 200 |
| Intrinsic normalized squared error under shift | — | 5.48 | 4.72 | 0.7–1.5 |
| Nominal 80% upper-bound coverage under shift | 46.0% | 95.2% | 94.7% | 76–84% |

Each of the five [calibration streams](../bench/results/controller-study/confirmation/followcal.csv)
uses 192 scored jobs per seed. The cold control is an untrained fixed
prior. The iterated update passed the cold-start requirement. Both
guarded upper bounds were too conservative for halfway completion,
while uncertainty about the latent intrinsic duration remained too small.
Those quantities measure different things. In particular, the normalized
error alone does not establish why recovery slowed down.

## Carrying yesterday's work into today

The [two-day replays](../bench/results/controller-study/confirmation/warm.csv)
kept 8,973 Sunday submissions in queue and model history and scored only
11,852 Monday submissions across eight windows. The [audit](../bench/results/controller-study/confirmation/warm-audit.json)
records each day boundary and the digests of the paired inputs. Dates,
capacity and filters match the [original Frontier selection](../bench/controllers/README.md#frontier-data).

| Mean wait on the scored day (s) | Purr | Easy | WidthTiered | GpSde | Guarded EKF | Guarded IEKF |
|---|---:|---:|---:|---:|---:|---:|
| 7 October 2024 | 1,152.14 | 604.26 | 604.26 | 606.68 | 606.68 | 606.76 |
| 7 April 2025 | 478.95 | 425.96 | 425.96 | 431.93 | 431.93 | 426.43 |
| Average of all eight daily means | 229.48 | 152.37 | 152.37 | 153.42 | 153.42 | 152.74 |

**Carry-in reversed the April comparison.** The empty-start day favored
depth 100 over depth one by 75.27 s. With Sunday included, depth one
won by 52.99 s. April wide-job p95 was 13,303 s across all six policies.
Both guarded variants met the observed April checks. One historical
window does not establish a confidence interval. Frontier supplied no
progress sensors. No measurement from it can validate the live filter.

## Controlled measurements and remaining work

We ran [12 controlled workloads](../bench/results/controller-study/confirmation/probes.csv)
inside one Purr allocation, six CPU and six file-I/O runs with 24 work units
each. Each unit reported elapsed time, throughput relative to a prior warm-up
and Linux CPU or I/O pressure. The 276 samples precede their respective
completions. File readbacks could hit the page cache. These are short test
workloads. They provide neither ordinary production histories nor GPU curves.

[Halfway mean absolute errors](../bench/results/controller-study/confirmation/measured.csv)
were 259, 495 and 457 ms for GP, EKF and IEKF respectively on CPU work.
On file work they were 398, 2,680 and 2,515 ms. The fixed sensor model
transferred poorly to these traces. The [guarded worker](../bench/results/controller-study/confirmation/actor.csv)
also rejected stale and dropped input. Application-level accuracy and
publication safety are separate tests.

The next useful comparison is **one reservation versus selective protection
under measured queue pressure**. Keep an explicit bound on all-job tails
alongside the wide-job limit. For uncertainty, score a forecast issued at
the same progress stage where coverage matters. Keep separate calibration
windows by stage, retain the GP control, and require a new untouched
workload set. Neither the scheduling results nor the sensor tests justify
changing the installed controller.

[Reproduce the study and the negative gate](../bench/controllers/README.md#six-policy-follow-up)
