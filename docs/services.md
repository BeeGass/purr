# Supervised services and elastic workers

## Run a service

```sh
id=$(purr service start --replicas=2 --spares=1 --max-replicas=4 \
    --warmup='./check-model /shared/model' -c4 --mem=8G -t60 -- ./serve)
purr service status "$id"
```

Use a copy of this build on the workers' PATH. The optional warmup command
runs in the allocation. A failed check cannot register a worker. Each worker
runs a monitor that waits for a rank before starting the command. A standby
holds its allocation and has run the warmup. The example can warm a file
cache. The process that runs the command starts after promotion.

The controller admits five single-node slots as one job array. Two commands
and one warm spare can run, and two slots are parked for growth. All five
count against submission limits and price reservations immediately. Running
workers, including warm spares, pay normal allocation charges. Each slot
uses the resource options given to the command. The site can allow
[borrowing from a nonexclusive owner](design/spare-capacity.md). Configure
the guest partition and the owner partition separately. The normal guest
monitor reacts to GPU pressure. The monitor does not measure endpoint
request rates. A measured service latency budget requires a load test.

In a [private cluster test](../crates/purr/tests/cluster/service_lending.rs)
the service held nine of ten shards. A guest needing four ran on the
unused share plus lent capacity. Scripted readings for the real service
and guest PIDs then raised compute use and memory pressure. The controller
reported the freeze after 69 ms. Within 188 ms of the memory change the
guest had saved, acknowledged and left. It restored the file after the
service stopped. The service process stayed alive throughout.

| State during 64 local request and response exchanges | Median | p95 |
|---|---:|---:|
| Service alone | 2.759 ms | 3.002 ms |
| Guest active | 2.999 ms | 3.074 ms |
| Guest frozen | 2.757 ms | 3.001 ms |
| Guest yielding | 2.998 ms | 3.091 ms |

These timings include a file-based request loop and polling. The last
row spans the transition. This single run exercises controller and
process behavior using a simulated meter. It cannot establish the response
time of a real GPU service or bound memory growth before eviction.

Run the following commands with the ID and current generation from status.
For example, when deployment 431 reports generation 3, scale it to four
active workers with `purr service scale 431 3 4`. A conflicting resize or
a change of rank assignment invalidates that generation. Use
`purr service stop 431` to revoke the deployment and cancel all its slots,
including held and parked members. Ordinary `scancel` on an individual
array element retires that slot. The deployment cannot regrow beyond the
surviving slots without a new submission.

An unexpected command exit, including a successful exit, causes the controller
to retry under the same job ID after 1, 2, 4, 8, 16, 32 and then 64 seconds.
A minute of stable runtime resets the short-exit count. Exceeding
`MaxBatchRequeue` places the job on administrative hold. A completed time
slice can renew. Ordinary cancellation, scope closure, an unfunded retry
and site exit holds take precedence. Node failure uses the site's batch
retry policy. An owner never receives an early release of another attempt's
resources while it is still cleaning up.

## Elastic ranks and a durable save

```sh
purr service start --elastic --replicas=2 --spares=1 --max-replicas=6 \
    --warmup='./validate-device' --gpus=1 -t120 -- ./train
```

`--elastic` and `--on-node-fault=replace` request exclusive single-node
reservations. The surviving allocations and their monitors persist.
On the loss of an active member the oldest ready standby takes its rank.
If no standby is ready, the new generation waits for enough workers. A new
assignment invalidates the previous generation before a new command can
receive authorization. Each surviving monitor stops the previous foreground
process group and acknowledges the new view. All desired ranks must
acknowledge it before the elastic commands can run. Ordinary service replicas
may continue independently while a peer is being replaced.

The command receives the zero-based `PURR_RANK`, `PURR_WORLD_SIZE`,
comma-separated `PURR_MEMBERS` in rank order, `PURR_GENERATION`,
`PURR_SERVICE_ID`, `PURR_SERVICE_SLOT` and `PURR_SERVICE_CAPACITY`.
After writing an immutable checkpoint accessible to all workers, rank zero
can call `purr service save 42 /shared/model/step-42`. Further saves must
advance the sequence. Retrying an identical save is safe. Commands started
afterward receive `PURR_RESUME_FROM` and `PURR_SAVE_SEQUENCE`. A new
generation without any confirmed save starts from the beginning. An
application that cannot do that safely must refuse startup. Purr records
the leader's acknowledgement and relies on the application for the bytes.

## Balancing an elastic batch

Use the same unit of work on every rank. Have each command call
`purr progress COUNT` with completed items in this attempt. Begin a
restarted command at `PURR_PROGRESS_OFFSET`, the last accepted count for
that worker. Reporting twice after joining gives a rate measured entirely
within the current generation. A rank that has made no new progress since
joining cannot contribute a rate. Each rate must be positive and less
than 60 seconds old.

For a two-rank deployment with ID 20 and generation 3, preview a global
batch of 30 items, make a durable checkpoint at the leader, and apply it.

```sh
purr service balance 20 3 30
# In rank zero after saving
purr service save 42 /shared/model/step-42
# In the controlling client
purr service balance 20 3 30 --apply
purr service status 20
```

The preview returns `proposed` without a state change. Applying recomputes
the split from the current samples. It requires the same generation and a
checkpoint confirmed by its leader. It increments the generation and runs
the restart barrier. The new commands receive `PURR_GLOBAL_BATCH` and
`PURR_LOCAL_BATCH`. Status reports the current `balance`. A resize or
replacement invalidates it. No application receives a new batch in the
middle of a step. The application interprets the item counts and must
weight reductions correctly when local sizes differ.

For rate `r` in thousandths of an item per second, a rank can finish at
most `floor(r × t / 1,000,000)` items in `t` milliseconds. Search for the
smallest integer time with a positive capacity on every rank and enough
total capacity. Assign items fastest first, reserving at least one for
each remaining rank. Ties preserve the active order. Rates of 10 and 20
items per second give 20 items to the new rank zero and 10 to rank one
in 1,000 ms. At 999 ms only 28 items fit. The
[proof](../proof/PurrProofs/Balance.lean) assumes fixed independent rates.
The [state model](../proof/tla/Balance.tla) covers stale views, expiry
and restart. Neither predicts collective costs, memory use or device
performance as batch size changes.

## Fencing and limits

```sh
purr service check "$PURR_SERVICE_ID" "$PURR_GENERATION" \
    "$SLURM_JOB_ID" "${SLURM_RESTART_COUNT:-0}"
```

A check requires the exact current job attempt, a current generation and
an active, acknowledged rank. Membership changes and revocation share the
allocation log. On loss of controller contact the monitor stops its child
and re-reads membership before relaunch. The normal poll period is 200 ms.
It is possible for a disconnected process to execute until the monitor or
node supervisor stops it. The check protects the controller operation at
the instant it is processed. An external store must validate the generation
and attempt as part of its own writes to prevent stale output. Use foreground
commands that keep their children in the same process group. A process
that detaches from this group can survive a rank change within the same
allocation until ordinary job cleanup. This is a cooperative restart
interface. It cannot transplant an arbitrary live CUDA or MPI context.

The [Lean model](../proof/PurrProofs/Membership.lean) covers the decision
for any generation and worker ID. [TLA+](../proof/tla/Membership.tla)
checks a leader, a peer and one spare, a resize, one failure, checkpoint
updates and controller restart. [Controller tests](../crates/core/src/machine/tests/service.rs)
include node failure and replay. [Private daemon tests](../crates/purr/tests/cluster/service.rs)
run actual commands and restore a file across failover and resizing.
