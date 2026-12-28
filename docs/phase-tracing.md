# Measuring a job's phases

A site can put `TracePhases=yes` in [purr.conf](configuration.md) to measure each
attempt. The default is off. No endpoint, network client or sampling thread
is added to a controller or node. To collect traces and metrics, run an
authorized [event follower](commands.md#purr-events) separately.

Scoped jobs, `purr agent run` and bundled jobs retain input and machine
evidence even when interval timing is off. An empty `intervals` array
then means no phase timings were collected. These jobs do not receive a
trace parent from Purr until the site enables `TracePhases`.

```console
$ purr events --follow --otlp=http://127.0.0.1:4318
$ sbatch --label=commit="$(git rev-parse HEAD)" train.sh
$ sacct -j 172 --json
```

Use the job ID returned by `sbatch`. The `phase_trace` member of the job
contains `intervals`, `omitted` and `provenance`. Trace and root span IDs
appear once the allocation starts, or at a terminal decision before launch.
Current jobs can also be inspected with `scontrol show job --json`. Node
measurements arrive at the end of work on each node. A requeue archives
that attempt and clears its trace before the next one runs.

## Live warnings

```ini
TracePhases=yes
SlowLaunchMs=3000
SlowFenceMs=5000
SlowClockMHz=400
```

Each threshold defaults to zero, which disables it. The launch and
collective thresholds require phase tracing. A collective wait measures
an observed PMI fence, excluding explicit freezes. It does not identify
the slow participant, and a wait inside an application library may be
invisible. The clock rule is independent of tracing. It requires at
least 50 percent reported job activity, an assigned device and three
low readings at least one and at most fifteen seconds apart. Zero MHz
means unknown. A suspension, pause, lost connection, clock rollback or
change to these thresholds resets the sequence.

Look for `slow_launch`, `collective_wait` and `low_gpu_clock` in the
job's `warnings` and in the event feed. The controller records the first
occurrence per node and step or device for each symptom, up to 64 per
attempt. The event identifies where to investigate. It cannot distinguish
thermal throttling, power policy and application stalls on its own.

## Reading the intervals

The usual `waiting`, `starting`, `running` and `ending` spans give context.
The following child spans measure actual operations when they happen.

| Span | What its duration covers |
| --- | --- |
| `controller.submit` | The admission mutation that created a job. An array shares one measured submission. |
| `controller.schedule` | The scheduler pass selecting this job. Several starts in a pass share that observation. Queue waiting is shown separately. |
| `controller.prolog` | The launch gate, including the wait for an available hook worker and execution of controller prologs. |
| `node.setup` | Setting up the job's control group and related supervisor state. |
| `node.prolog` | One invocation of a node prolog. |
| `node.mount` | Creating a private scratch or throwaway filesystem view when requested. |
| `pmi.prepare` | Preparing task sockets for PMI. The PMI server can start lazily. |
| `pmix.bootstrap` | Starting the PMIx helper and waiting for readiness. |
| `mpi.fence` | From a local request for a distributed fence to its final reply fragment, matched within the step and group. Single-node operations resolved inside the helper need no distributed fence. |
| `step.launch` | Preparing and spawning tasks on this node, including any nested mount and MPI preparation. |
| `step.execute` | From successful launch to collecting the step's final state on this node. |
| `node.epilog` | Job-end plugins and the configured node epilog when present. Controller epilogs can continue after history is stored. |

Each item gives the phase, wall-clock `start_ms` since the Unix epoch,
monotonic `duration_us`, success flag `ok` and, when applicable, a zero-based
allocation `node_rank` and `step`. Clocks on different hosts can disagree.
Use durations for comparisons. Intervals can overlap and summing them will
overestimate elapsed time. A 90-second wait with a 2-ms scheduler pass points
to time before selection. A 90-second `pmix.bootstrap` points to the helper
startup path. A long fence can include ranks waiting for one another.

The shepherd sets `TRACEPARENT` to a W3C version 00 parent with the
attempt's trace ID, root span ID and sampled flag. Application instrumentation
can extract this context to attach spans for library initialization, CUDA
kernels or NCCL calls. Purr does not instrument those libraries. The site setting
replaces an inherited `TRACEPARENT` in task environments while enabled.
The IDs are stable correlation values and carry no authority.

## Provenance and privacy

Detailed OTLP records use a numeric job ID in the root name. They omit user
names, free-form job names, raw scope paths, ordinary labels and outcomes,
arguments, environment, scripts, hook output and collective payloads.
Cluster, partition and node names and resource counts remain visible.
The ordinary command output and earlier summary-only OTLP format retain their
existing fields. Protect the collector, event history and command access
accordingly. The exporter speaks HTTP. A local collector can forward using TLS.

* The lead shepherd computes `script_sha256` over the batch script it received.
  `argv_sha256` hashes the UTF-8 bytes of each submitted argument, in order,
  each prefixed by its length as eight big-endian bytes. The batch script is
  separate from its arguments. No script fingerprint is inferred from a
  missing lead report.
* `scope_sha256` and `parent_scope_sha256` apply that framing to the decimal
  UID and the corresponding scope path. These group reused paths. Where a
  branch-generation record is available, use `branch_sha256` to distinguish
  reopened scopes. `inputs_sha256` and `program_sha256` carry the pinned
  input and program records when present. Access tokens and their hashes
  are never used. These digests allow correlation and can reveal guesses
  about low-entropy inputs. They do not anonymize the data.
* `git_commit` is an optional user assertion, accepted only as a full
  40- or 64-digit hexadecimal `commit` label. The site does not run Git.
  Retain a [bundle](commands.md) for the actual material needed to rerun.
* Up to eight distinct registered machine profiles include CPU, kernel,
  driver and up to eight GPU model strings each. Each text field is limited
  to 100 printable ASCII characters. `machine.N.sha256` hashes those fields
  in that order with the same length framing. Profiles describe the host,
  not a particular physical board or which of its devices executed a kernel.
* Numeric host CUDA and ROCm releases are read from at most 16 KiB of
  standard installation metadata per file. Up to 32 ranks with a detected
  installation are retained. Missing versions are unknown. Container,
  module and runtime loader choices can differ. When GPU clock samples
  exist, `gpu_mhz` and `gpu_slowed_us` report the accounting aggregates.
  Matching versions and clocks alone cannot establish equal operating conditions.
* `assigned.N` describes up to 32 GPUs selected by placement, in grant
  order. The controller records allocation rank, configured device position
  and, when known, registered model, capacity in MiB, per-device driver
  and PCI address. A complete model, driver and capacity triple has a
  `profile_sha256` digest. It identifies a configuration, not a serial
  number. A profile cannot prove identical silicon, application clock
  settings, or the layout after a site program changes it. Unknown fields
  stay absent. Compare the assigned profiles, inputs, command digests and
  actual observed clock and slowdown counters before interpreting timings.

## Limits and failures

At most 64 measurements per node report and 256 per attempt are kept, in
recording and report arrival order. A shepherd tracks at most 64 running
steps and 64 outstanding fences for tracing, with up to 1,024 group members
per tracked fence. Work continues when capture fills. Overflow and rejected
measurements increment a saturating omission count. A missing report, an older
shepherd, a crash before the report is written or a change of site setting
can leave gaps with no corresponding count. A missing phase is not a zero
duration. The controller checks attempt and reporting rank and rejects
controller phases in node evidence. The measurements depend on honest clocks
and trusted daemons.

The exporter posts to `/v1/traces` and `/v1/metrics`. Its cumulative
`purr.phase.count` and `purr.phase.duration_us` sums have only the fixed
`purr.phase` dimension. `purr.phase.omitted` appears when omissions were
reported. These count observations in consumed attempt records. Several
jobs in one pass can each contribute the shared duration. Reposting to a
temporarily unavailable collector does not recount the records. A new
follower starts new counters, and replay from a saved cursor can resend
traces with the same IDs. Event retention, the exporter's finite retry
queue and accounting retention all limit recovery.
