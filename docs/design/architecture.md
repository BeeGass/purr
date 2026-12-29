# Architecture

- [Intent](#intent) and [evidence](#what-the-evidence-says)
- [Shape](#shape): the parts and how they fit together
- [The core is a pure state machine](#the-core-is-a-pure-state-machine)
- [Scheduling](#scheduling)
- [Launching](#launching), measuring and limits
- [Between hosts](#between-hosts), and several clusters
- [Upgrades](#upgrades), [state on disk](#state-on-disk), [failures](#failure-behaviour)
- [Security](#security)
- [Rules for contributors](#rules-for-contributors)

## Intent

Slurm, much smaller, much faster where it matters, and correct by construction in the places
where a scheduler must not be wrong. Three tools share the work:

- **TLA+** for the distributed protocol: crashes, lost messages, requeues, durability.
- **Lean 4** for the algorithms: the scheduler never oversubscribes a node, and
  a job that is started early never delays the job at the head of the queue.
- **Rust** for the implementation, tested against both models.

It has to run anywhere from one workstation to several clusters of many nodes,
without anything that is specific to one site.

## What the evidence says

From looking at how a shared GPU workstation with Slurm 25.11 is used, and from measuring Slurm
itself:

| Fact | Consequence for the design |
|---|---|
| Half of the jobs ran for less than ten seconds, and four in five for less than a minute | Per-job overhead and start latency matter more than cluster scale |
| Six 1-CPU `true` jobs that fitted immediately each took 30 s, because backfill runs on a 30 s timer | Scheduling must be event driven; no polling interval anywhere |
| Half of the jobs had to queue, and most of the time there was some room while they waited. Memory ran out before CPUs did | Backfill quality is worth real work, and memory is the scarce resource |
| Three in four jobs came through `srun` | The interactive path is the hot path |
| 5 daemons (slurmctld, slurmd, slurmdbd, mariadbd, munged), 150 threads, plus two helper processes per running job | One daemon, a handful of threads, one small helper per job |
| Slurm is 521,727 lines of C code, 173,696 of them plugins | Keep site policy in [separate programs](plugins.md) |
| 99 of 100 jobs that `sbatch` had accepted were gone after `kill -9` of slurmctld | A job is acknowledged when it is on disk |
| One `fdatasync` took 1.3 ms on one NVMe drive and 7.6 ms on another | Everything that waits for a sync shares it, and running jobs never wait for one |

## Approaches considered

1. **Port Slurm's architecture to Rust, module by module.** Keeps every feature
   and every internal protocol. Rejected: it imports the global locks, the
   polling loops and the plugin surface that cause the problems above, and a
   translation of GPL-2.0 code would be bound to the GPL.
2. **Event-sourced core with a Slurm-compatible surface.** Keep what people and
   scripts touch (commands, flags, output formats, `slurm.conf`, environment
   variables, job semantics) and replace everything behind it. **Chosen.**
3. **Keep Slurm and replace only the scheduler plugin.** Least work. Rejected:
   the controller's locking, the launch path, accounting and the daemons remain.

Compatibility is therefore at the command line, the configuration file and the
job environment. It is *not* at the RPC, plugin or `libslurm` level.

The code is written from the public documentation, observed behaviour, and a
behaviour description prepared by a separate reader who wrote none of the code.
No Slurm source is copied or translated, which is what makes the MIT licence
possible. `CONTRIBUTING.md` has the rule that keeps it so.

## Shape

```mermaid
flowchart LR
    commands["sbatch, srun, squeue, ...<br/>(links to one binary)"]
    subgraph controller
        io["io loop"] -- inputs --> core["core<br/>(pure state machine)"]
        core <--> scheduler
        core -- events --> log[("log on disk")]
        log -- "effects, once their<br/>events are safe" --> io
    end
    subgraph node ["compute node"]
        daemon["node daemon"] --> shepherd["shepherd<br/>(one for each job)"]
        shepherd --> processes["the job's processes<br/>in a control group"]
    end
    commands -- "unix socket" --> io
    io <-- "unix socket, or<br/>Noise over TCP" --> daemon
```

The kernel says who is calling on a unix socket (`SO_PEERCRED`), so there is no munge. The same
framing is used everywhere.

`purr daemon` runs both roles in one process, which is the single-machine
setup. `purr ctld` and `purr noded` run them apart for a cluster.

### Crates

| Crate | Contents | Unsafe |
|---|---|---|
| `core` | Types, messages, the state machine, the scheduler. No I/O, no clock, no threads | forbidden |
| `conf` | `slurm.conf`, `gres.conf`, `cgroup.conf`, host lists, time/size grammars | forbidden |
| `net` | Framing, unix sockets, the tunnel between hosts, descriptor passing, peer credentials | forbidden |
| `store` | Write-ahead log, snapshots, blobs, job history | forbidden |
| `sys` | The few raw system calls the rest needs | here only |
| `node` | Node daemon, shepherd, cgroups, stdio, steps | forbidden |
| `ctld` | Controller process around `core` and `store` | forbidden |
| `cli` | The Slurm commands | forbidden |
| `plugin` | JSON protocol, program checks and single-request execution | forbidden |
| `sim` | Deterministic simulator, and `purr replay` | forbidden |
| `purr` | The binary | forbidden |

## The core is a pure state machine

```
handle(now, input) -> events, effects
```

- **Inputs** are client requests, node messages, disconnects and timer expiry.
- **Events** are facts ("job 7 attempt 0 started on these cores"). They are the
  only thing that changes state, through one `apply` function used both live
  and in recovery. Events record *outcomes*, not requests, so replaying a log
  never re-runs the scheduler and an upgrade cannot change history.
- **Effects** are things to do in the world: reply, launch, signal, run a hook.

The core never reads a clock, touches a file or draws a random number. The same
code therefore runs in production, in the simulator, and in the trace checks
against the TLA+ model.

### Durability rule

No effect leaves the controller before the events that justify it are on disk.
The io loop collects a batch, the core turns it into events and effects, the log
writer appends and syncs the batch once, and only then are the effects released.
One sync covers the whole batch. A slow sync can still delay every effect
behind it. A decided race and its withdrawals can be committed before
computing later placements, so the writer can work during the next pass.
After the commit is durable the controller flushes the affected node
sockets ahead of watcher replies, preserving order within each socket.

Consequences, all checked in the TLA+ model:

- A job id that a user has seen survives a crash or power loss.
- A node never runs an attempt the controller does not remember starting.
- `srun` returning means the job's final state is already in accounting.

### Attempts

`(job, attempt)` identifies one incarnation. Requeueing increments `attempt`, and
every message about a running job carries it. Stale messages are recognised and
dropped. A new attempt starts only after every node of the previous attempt has
confirmed that its processes are gone, or the node has been declared dead.

A node keeps its records in a spool directory with an identity of its own, the
*epoch*. When a node connects, it lists the attempts it holds; the controller
sends a launch again if the node never received it, and ends the attempt if the
epoch shows that the node has lost its records.

### Reading snapshots

Jobs live in 64-entry chunks behind `Arc`. A snapshot clones one pointer
to the chunk directory. The first write while a snapshot remains live
copies that directory and the affected chunk and job. The controller
drops its own cached view before handling a new state-machine input.

Reader threads encode large listings and reports, count jobs for statistics
and assemble inventory from a per-turn capture. They count each active rank
once, even for a wide job. GPU usage rows are filtered for each viewer
before encoding. A cached listing requires the same protocol, access
context and filter. Reuse across turns also requires the same clock
millisecond, event position, layout and job directory, with no outstanding
plans, missing nodes or reservations in either view.

The completion channel holds two frames. The controller can hold up to
eight more behind the durable ticket and takes up to 32 new frames per turn.
It stops taking after either held or newly drained bytes reach 1 MiB.
The last complete frame may cross a byte threshold. A full pending queue
waits for the writer, while an exhausted turn requests another wake.
These bounds apply to the reader handoff. Connections and their output
queues have separate limits. The writer still incurs connection, dispatch
and snapshot costs. See the
[concurrency measurement](../performance.md#concurrent-array-queries-in-development).

## Scheduling

One pass, one rule, run when something changes:

> Walk the queue in priority order. Start the job if it fits from now until its
> time limit without touching anything planned for a job ahead of it. Otherwise
> plan it at its earliest possible start. After `reserve_depth` plans, later jobs
> may still start now but are no longer planned.

There is no separate main scheduler and backfill scheduler. Jobs of partitions marked as
`Spare` are guests: they come after everything else, use what is left over or lent, and
leave when it is needed. [spare-capacity.md](spare-capacity.md) describes that part.

- **Skyline.** Each node has a step function of free resources over time: cores,
  memory, countable resources and every GPU separately. Running jobs hold their
  resources until their time limit; plans hold theirs from the planned start.
  Slurm plans in whole nodes, so on a one-node cluster the first blocked job
  blocks everything that would outlive it. A resource-level skyline lets a job
  use what the blocked job will leave over.
- **Event driven.** Time passing never makes a job startable; only events do. So
  there is no scheduling interval.
- **Incremental.** The skyline only shrinks during a pass. A shape that failed
  once fails for the rest of the pass, as does any job that needs at least as
  much for at least as long. A newly submitted job at the end of the queue
  continues the previous pass instead of starting over.
- **Full nodes are not looked at.** A small table says what every node has free at most, when
  that can change, and the same for 64 of them in a row. On 10,000 full nodes a pass over 10,000
  waiting jobs of 2 to 16 nodes that all ask for something else takes 0.04 s with it, and 2.9 s
  without.
- **Jobs on several nodes are planned by a sweep over time.** Every node has a level, which is how
  many tasks it has room for at most, and a time from which on it may have room for more. It is
  looked at again when that time comes, and not whenever a job ends anywhere. When the levels
  say that the job fits, the nodes that it would use are looked at once more, until one of them
  has too little. And whoever cannot take its share of a job, given what the other nodes can take
  at most, is left out from the start. On 10,000 nodes this plans ten jobs that fill two nodes
  each in 0.02 s. Trying the end of every job took more than three minutes.
- **In turns.** A pass that takes longer than some tens of milliseconds is interrupted, so that
  commands are answered, and goes on where it was. If something has changed that matters it
  begins anew, so what becomes free is offered to the front of the queue first.
- **Placement.** Single-node jobs go to the best fitting node. Within a node,
  cores are chosen to share as few L3 caches as possible. A shard request goes to
  the GPU with the least room that is still enough.
- **Reservations.** Each node knows the times at which it is kept for somebody, once or again
  and again. A job of somebody else fits only where it is over before; one that names the
  reservation fits only within it, and ends with it at the latest.
- Requests that no configured node could ever satisfy are rejected at submission.
  Slurm accepts some of them and leaves them pending for ever.

### What is proven, and what is not

Proven in Lean for the model, and tested for equality between model and code:

- Nothing is oversubscribed at any instant.
- Within a pass, the plan for a job does not depend on the jobs behind it.
- The first waiting job never starts later than it was first planned, as long as
  running jobs respect their limits, no node leaves service, and nothing with a higher
  priority arrives.
- Remembering which shapes failed changes no decision.
- Continuing a pass at the same instant gives the same result as one pass over the longer
  queue.

Spare partitions and reservations are not part of the model. What is promised about them is
tested with random histories.

*Not* claimed, because it is false for this rule and for every backfill of this
kind: that the plan of a job further back never moves to a later time. When a job
ends early, a job ahead may start at once and take the place that a job behind it
had been planned into.

A known limit: a job that names several partitions is considered and planned once for each.
The plan under one partition counts under the next like that of another job. So it can be in its
own way where the partitions differ in what they give by default, and then starts when it was
planned under the first, although it could have started sooner under the second.

## Launching

- The node daemon starts one **shepherd** per job, the same binary re-executed.
  It owns the job's cgroup, starts and reaps processes, enforces the time limit,
  handles steps, samples usage and writes the exit record. Jobs survive a restart
  or crash of the daemon because the shepherd does not depend on it.
- The jobs of a node live in a systemd scope of their own and not below the
  daemon's service. systemd takes the controllers of a service's cgroup away
  when it restarts it, and with them every limit below it.
- **srun on the same host** hands its stdin, stdout and stderr to the job by
  descriptor passing. No output is copied. Its connection is handed to the
  shepherd too, so the daemon is not in the path.
- **srun disappearing ends the job.** Losing the client connection cancels an
  interactive job, so a dead session cannot leave an orphaned allocation.
- **Exit records** are kept on the node until the controller confirms they are
  durable, and are matched by `(job, attempt)`. Delivery is at least once and
  processing is idempotent.
- **Peak memory** is the larger of the sampled anonymous plus shared memory of
  the cgroup and the kernel's per-process maximum, so jobs shorter than the
  sampling interval still report a real value.

### Measuring

- Shepherds read what their job uses from its cgroup, every `SampleInterval` (30 seconds unless set).
- What GPUs do is read by one small process per node, `purr meter`, which talks to
  the driver and nothing else. A driver call that hangs then hangs this process, which
  can be replaced, and not the daemon. The daemon decides what follows from the numbers
  and passes them on to the shepherds and the controller. A site can put a program of
  its own in place of the meter; the protocol is lines of text.

### Enforcement

With a `slurm.conf`, `cgroup.conf` says which of these are enforced, as in Slurm; a machine without
either enforces them all.

| Resource | As root | Without root |
|---|---|---|
| Memory | `memory.max`, no swap | same |
| CPU | `cpuset.cpus` | affinity and `cpu.max` (the cpuset controller is not delegated to users) |
| GPU devices | eBPF device filter | `CUDA_VISIBLE_DEVICES` only |
| GPU shards | optional: usage per job is read through NVML and a job over its share is ended | same |

If a limit cannot be enforced, the node says so in its registration and in
`scontrol show node`. It is never silently skipped.

### MPI programs

The tasks of an MPI step are connected by PMI. The shepherd starts one server per step and
node, `purr pmi`, as the job's user. What it reads is a user's, and libpmix is not ours, so it is
kept out of the shepherd, which runs as root: if the server fails, only its step does. PMI-1 and
PMI-2 are spoken over a socket per task, and the server starts when a task first speaks. PMIx is
served by the system's libpmix, loaded when it is asked for, before the tasks start.

What the servers of the nodes share goes through `srun`, which has a connection to every node
already. It collects the data of a fence and sends all of it back to every node, passes on what
one server asks another, and keeps the published names. Nothing new has to be connected or
secured between nodes. What an `srun` holds for a fence grows with the size of the step, as
what every node is sent does.

While a step has PMI, `srun` sends a node no more standard input than its tasks have taken:
what it says about a fence goes over the same connection and must not wait behind input that
nobody reads.

## Between hosts

Commands never use the network. They talk to the daemon on their own host over a
unix socket, where the kernel says who is calling. Daemons on different hosts
talk through a **tunnel**: a Noise session (`NNpsk0`, X25519, ChaCha20-Poly1305,
BLAKE2s) that carries one unix-socket connection each, together with the identity
that the kernel reported on the other side. Descriptors cannot cross hosts, so
`srun` output is copied by the node daemon in that case. The name of the daemon that is
meant is part of the handshake: whoever sends a connection to another host of the same
cluster only makes it fail.

The host that accepts a connection decides how far to believe it, by the key the
other side used:

| Key | Who holds it | What it may say |
|---|---|---|
| Cluster key | Every host of the cluster | "This is uid 1000 with these groups", or "this is node n7" |
| Key of a peer cluster | The hosts of two clusters | "This is the user *named* alice" |

A **peer cluster** is a guest. Numeric ids may differ between sites, so a guest is
looked up by name and gets the ids and groups that name has here. An unknown name,
`root` and every other user of the system (below 1000) become nobody. A guest is never an operator and never a node, whatever
it claims.

### Several clusters

Every cluster has its own controller, log, queue and history. Local queues
can run independently. What connects them is a list of peers in
`purr.conf`. For each peer the local daemon opens a *door*, a unix socket
`clusters/<name>.sock` in its run directory, and carries what enters there to that
cluster's controller.

A host that belongs to no cluster, a laptop say, has only such a `purr.conf`, and `purr login`
opens no door of a cluster of its own. There `ctl.sock` is a link to the door of the first peer
with a `Controller`, so that commands without `-M` go to that cluster.

`-M name,name` and `-M all` in the commands choose doors. Queries go to every
cluster named and are printed one after the other, as Slurm does. `sbatch -M a,b`
asks each cluster when the job would start and submits it to the one with the
earliest answer.

An optional [federated batch queue](../federation.md) also assigns a durable
key to each request. Its home records one destination before authorizing
delivery. The selected site records the receipt as part of admission and
retains it after a job leaves the queue. A network break can block new
federated work without disabling local scheduling.

Slurm needs a shared slurmdbd for `-M`, because the clusters find each other's
address there. Here two administrators exchange one key, and either can end the
arrangement alone.

## Upgrades

Daemons are replaced under running jobs, one host after the other, so two versions meet.
They do not try to understand each other's messages. What never changes is how a connection
begins: the protocol number, what the connection is for, and the name of a node. That is
enough to handle the time in between:

- A controller refuses a node of another version, but counts it as alive. Its jobs go on; it
  gets no new ones until it has been upgraded.
- A command of another version is told so.
- The client of an interactive job that was started before says only "I am still here", in
  a form that every version understands, and hears when the job is over.
- Shepherds are never replaced. The daemon speaks a small, append-only protocol with them.

A new version reads everything an older one has written: records only grow at the end, and
each file names the version that wrote it.

Format 2 added accounts, billing and usage. Format 3 adds placement requests, licences
held by jobs and reservations, and changes to those licences. Recovery reads each
segment at its recorded version. A new log or history segment uses the current format,
including when a record from an older log has to be written to the history again.
The history header determines how to decode its records even when the index has been rebuilt.

An existing shepherd can answer a new client directly, without a controller greeting.
Its step grant keeps the original field layout. Placement has already happened at that
point, so the grant omits the new accounting and placement fields and any constraints
that require newer syntax. Ordinary messages and stored jobs retain them.

## Following the cluster

`purr events` hands out the events that mean something outside, as JSON lines with a
position. A subscriber that comes back with the last position it saw misses nothing: the
controller remembers the last 16,384 events since it started, and says so if that was not enough. Positions
count the events of the log, so they stay valid when the controller restarts.

## Programs as users

A session can put its jobs into a *scope*: a named group with a budget, limits and an end.
Scopes are part of the state and change only through events, like jobs. A connection that has
entered a scope sees and touches nothing outside of it. [agent-mode.md](agent-mode.md)
describes this part. Nothing of it is visible to anybody who does not use it.

## State on disk

`StateSaveLocation/purr/`:

- `wal-<lsn>.log`: what was committed together, with one checksum (CRC-32C) for each such
  group. Recovery stops at the first bad group of the last segment (a torn write) and
  refuses to start if anything before that is damaged. A failed sync aborts the process;
  it is not retried. A full disk is waited for.
- `snap-<lsn>.bin`: the whole state, written beside the log and renamed into place.
- Blobs (scripts and environments) are written to the log once per distinct
  content and referenced by hash. They are read back from disk at launch, so a
  pending job costs a few hundred bytes of memory.
- `history-<n>.log`: finished jobs, with a small index in memory. This replaces
  slurmdbd and MariaDB. It is written before the log it came from is dropped.

## Security

- Local callers are identified by the kernel (`SO_PEERCRED`, `SO_PEERGROUPS`).
- Every user of a host can connect to the daemons, so nobody is given more than a share of
  what they have: connections, memory for unfinished requests, and turns. Whatever a request
  contains is bounded before the state machine sees it.
- Between hosts, whoever has the cluster key can speak for any user, which is the
  trust a munge key carries today. Unlike munge, the tunnel also encrypts.
- Another cluster can only speak for ordinary users by name (see above).
- Output files are opened after dropping to the user's identity.
- A PMIx server takes a client's word for who it is unless munge is asked for, see
  [MPI programs](../mpi.md#nodes-shared-between-users).
- Without root the daemon only accepts jobs from its own user. Its limits then protect that user
  from accidents and not from intent: a job could kill the helper that watches it.

## Failure behaviour

| Failure | Result |
|---|---|
| Controller crash | Jobs keep running. State is recovered from snapshot and log; nodes reconnect and report. |
| Node daemon crash | Jobs keep running under their shepherds; the restarted daemon finds them again. |
| Shepherd killed | The cgroup is killed. The job is queued again if it may be, and fails with an explanation otherwise. |
| Node reboot | Its jobs end in `NODE_FAIL`, or are requeued if allowed. |
| Node unreachable | After `SlurmdTimeout` it is `DOWN` and its jobs are requeued or failed, as in Slurm. If the node was only cut off, the old attempt may still be running until it reconnects and is told to stop. The TLA+ model shows this case; it cannot arise on a single machine. |
| Client disconnect | Interactive jobs are cancelled; batch jobs are unaffected. |
| Peer cluster unreachable | Commands that name it report it; everything else is unaffected. |

## What is not there

[Compatibility](../compatibility.md#not-supported) has the list. Everything on it is reported as
unsupported by the command that is asked for it or by `purr check`, and never ignored.

## Rules for contributors

- `core` stays deterministic: no clocks, no I/O, no hash-order dependence.
- Persisted enums only gain variants at the end. A committed log fixture must
  decode for ever.
- `unsafe` lives in `sys`, one block per operation, each with its reason.
- No library code panics on input from a file, a socket or a user.
- A new optimisation needs a test that compares it with the simple version.
