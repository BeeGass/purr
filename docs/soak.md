# Qualifying a node for service

A cluster can require every newly registered node to pass a set of checks
before taking production work. An operator can run the same checks after
a repair. They exercise host RAM, a collective over the existing controller
connections and the CPU under a measured thermal load. Runtime checks
continue after promotion.

## Set the policy

The feature is off unless the administrator sets `Soak=yes` in `purr.conf`.
Use one line for the whole cluster. For example, on machines where `ib0`
is the required interface and thermal zone 0 measures CPU temperature,
these settings require two nodes to pass three rounds together.

```text
Soak=yes Fabric=ib0 Sensor=/sys/class/thermal/thermal_zone0/temp Peers=2 Rounds=3 MemoryMiB=64 HeatSeconds=15 MaxCelsius=85 TimeoutSeconds=45 IntervalSeconds=30
```

Choose a local numeric sensor file controlled by the administrator and
readable by the node daemon. Check its units and what it measures on each
machine before enabling the policy. The daemon rejects a final symlink,
a non-regular file, and an unreadable or malformed value. Use a local path
that will respond promptly. The daemon reads this value synchronously for
ordinary health checks.

| Setting | Default | Accepted values |
|---|---|---|
| `Fabric` | Required | A Linux network interface name. Its `carrier` file must read 1. |
| `Sensor` | Required | Absolute path to a signed integer in millidegrees Celsius. |
| `Peers` | 1 | 1–64 nodes, up to the cluster size. |
| `Rounds` | 1 | 1–64 consecutive complete rounds. |
| `MemoryMiB` | 16 | 1–256 MiB per node. |
| `MinFreeMiB` | 1 | Positive minimum `MemAvailable` in MiB, also required after reserving the test buffer. |
| `MaxCelsius` | 85 | 1–125. Reaching the threshold fails the check. |
| `HeatSeconds` | 5 | 1–300 whole seconds of CPU work. |
| `TimeoutSeconds` | 30 | At most 3,600 whole seconds per stage, strictly longer than `HeatSeconds`. |
| `IntervalSeconds` | 30 | 1–3,600 whole seconds between runtime checks. |

A group smaller than `Peers` waits for additional isolated, idle nodes.
For example, with `Peers=2`, a single repaired node needs a second test
partner. Include a second node in the operator's request, or set `Peers=1`
for independent single-node checks. The one-node case still exchanges
a partial vector and a broadcast over the control connection.

## Isolate, inspect and retry

```bash
scontrol update NodeName=n1 State=QUARANTINE Reason="replace fan"
sinfo -N -t soak,quarantine
scontrol show node n1
scontrol show node n1 --json
scontrol update 'NodeName=n[1-2]' State=SOAK
purr events --follow
```

`QUARANTINE` stops new allocations. Existing jobs may finish. `SOAK` waits
for those jobs, any stray runs and unsettled resource changes to clear.
Only an operator can request either transition. Initial node definitions
also accept `State=SOAK` or `State=QUARANTINE`.

Every registration of an in-service node starts a new qualification, including
after a controller restart. A policy change also makes connected in-service
nodes qualify again. A node already down or drained still needs its usual
authorization to return. With the policy enabled, a permitted return enters
`SOAK`. A failed node stays in `QUARANTINE` through `ReturnToService=2`,
reconnection and restart. Neither `RESUME` nor a detour through `DOWN` or
`DRAIN` can promote it. After repair request `SOAK` explicitly. Removing
the policy leaves isolated nodes isolated. Re-enable it to run their checks.

## What passes

Each stage has a fresh ticket from the controller's durable event sequence.
All members must respond on their original connections before the stage
deadline. A duplicate or obsolete reply cannot count toward another rank or
another stage. The controller dispatches the next stage only when all replies
pass. A stage failure or timeout quarantines the group. A broken connection
discards partial progress. The scheduler admits the complete group only after
all rounds pass.

1. **Memory** writes two complementary patterns, mixed with word offsets,
   into the test buffer and verifies every word.
2. **Reduction** adds two synthetic rank vectors per daemon. The controller
   checks the partial vectors, adds them across the cohort and compares
   the result with the closed-form sum over all ranks.
3. **Broadcast** sends the aggregate back to every daemon. Each checks all
   16 lanes against the expected sum before acknowledging it.
4. **Thermal load** runs an integer workload on one CPU worker per node.
   The worker checks temperature, memory headroom and carrier repeatedly
   during the load. The controller also checks the peak reading and duration.

The daemon runs a lightweight check on registration, at each interval, before
starting a job's shepherd, after a failing task and when a failed attempt ends.
A failed pre-launch check returns a node failure without starting the script.
A failed runtime check isolates the node from new work. Two missed intervals
while connected also cause quarantine. A later good sample alone cannot put
the node back into service. The latest sample appears in `scontrol show node`
and the `health` object of its JSON output, without a job identifier. The
existing `HealthCheckProgram` remains a separate site hook.

## What the checks establish

The [private-daemon tests](../crates/node/tests/node/soak.rs) use the loopback
interface and a controlled temperature file. They exercise a real two-daemon
collective, failure in a live allocation, failed pre-launch checks and bad
sensor and broadcast data. [Controller scenarios](../crates/core/src/machine/tests/soak.rs)
cover restart, repeated and obsolete replies, idle gating and quarantine.
The [Lean model](../proof/PurrProofs/Soak.lean) proves the rank gate requires
a fresh receipt per member. The [TLA+ model](../proof/tla/Soak.tla) checks
two nodes and two rounds with a possible restart and failure.

This is a CPU and control-path qualification. A carrier reading says nothing
about fabric bandwidth or remote paths. The collective uses the controller
transport, which may use a different interface. GPU memory stress, GPU
collectives, vendor diagnostics and physical multi-host performance still
require separate validation. A trusted local daemon reports observations.
These checks provide no cryptographic hardware attestation.
