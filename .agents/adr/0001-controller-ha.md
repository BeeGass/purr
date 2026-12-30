# ADR 0001: Controller High Availability Replication and Fencing

- **Status**: Proposed (awaiting owner ratification for `T5.1.1`)
- **Date**: 2026-12-29

## Context

`purr-store` ([`crates/store/src/lib.rs`](../../crates/store/src/lib.rs)) currently guarantees
single-process durability with a local file lock, write-ahead log (`events-*.log`), background
snapshots, and commit tickets (`Store::durable()`). That beats stock Slurm 25.11 on crash
durability for accepted jobs on a single host, but leaves controller host failure as a manual
recovery event (restart `ctld` against shared/NFS storage) rather than automatic failover.

Before adding `crates/store/src/ha.rs` (`T5.1.2`), `crates/ctld/src/ha.rs` (`T5.1.3`), and
`crates/purr/tests/cluster/ha_failover.rs` (`T5.1.4`), we must choose a replication model,
split-brain fencing token, and zero-dependency single-node default without slowing down the
common single-controller deployment or adding heavy external consensus dependencies.

## Decision

1. **Active/Standby Replicated WAL with Majority Quorum (not full multi-Raft library).**
   - Default single-node mode stays **zero-dependency and unchanged**: no consensus network traffic,
     no extra daemon, same `Store::open` path and `fdatasync` latency profile.
   - HA mode is explicitly enabled by configuring `SlurmctldHost` with >= 2 (typically 3) peers and
     an HA peer key (reusing the cluster Noise `NNpsk0` framing from `purr-net::tunnel`).
   - One **Primary** owns sequencing and appends `(epoch, index, payload)` entries to the WAL.
   - **Quorum commit rule:** In a 3-node (or `2f+1`) deployment, an entry becomes `durable()` and
     may release `Effect`s only after local `fdatasync` **and** durable `AppendAck` from at least
     `f` followers (majority of `2f+1`). In a 2-node pair, an explicit witness/arbiter endpoint
     is required for automatic failover; without a witness, standby promotion requires manual
     operator confirmation (fail-closed against split-brain).

2. **Monotonic Epoch Fencing Token.**
   - Every election increments a durable 64-bit `epoch` stored in the WAL header and persisted by
     every node daemon alongside controller registration state.
   - State transitions:
     - `Follower` -> `Candidate` (lease timeout expired with no valid heartbeat for `epoch`):
       persists `epoch + 1`, votes for self, requests votes carrying `(epoch + 1, last_log_epoch, last_log_index)`.
     - `Candidate` -> `Primary`: only after receiving a majority of votes for `epoch + 1` whose
       logs are no more up to date than the candidate's (standard `(last_log_epoch, last_log_index)`
       comparison). Appends a durable `EpochFence { epoch }` barrier before serving client writes.
     - `Primary` / `Candidate` -> `Follower`: immediately upon observing any RPC or node rejection
       carrying a strictly higher `epoch`.
   - **Node fencing:** Node daemons (`purr-node`) refuse control orders (`Launch`, `End`, `Signal`,
     `Freeze`, `Limit`) from any controller whose `epoch` is strictly less than the highest `epoch`
     the node has durably seen, matching the existing federation authority epoch discipline.

3. **Store Format Compatibility Plan.**
   - Append-only framing: single-node `Format-6` logs remain readable verbatim. HA records wrap
     existing `Event` / `History` / `NodeHistory` bytes in a new optional WAL envelope record
     carrying `(epoch, term_index)` rather than altering existing `Event` encodings.
   - Upgrading single-node -> HA starts at `epoch = 1` from the latest Format-6 snapshot + WAL.
   - Downgrading HA -> single-node requires stopping all replicas and draining to a clean snapshot
     so stale standbys cannot resurrect old leadership.

4. **Failure Assumptions.**
   - Assumes crash-stop / network-partition faults (not Byzantine replicas inside a cluster sharing
     the 0600 cluster key).
   - Running jobs stay untouched across leader loss: shepherds outlive `noded` and `ctld`, and the
     new Primary reconciles live runs via `NodeHello` against the replicated durable log.
   - Clock skew affects only liveness (election timeout jitter), never safety.

## Consequences

- `T5.1.2` (`crates/store/src/ha.rs`) implements the pure WAL framing, `(epoch, index)` quorum
  tracker, and log-truncation/catch-up rules with disk-backed crash tests.
- `T5.1.3` (`crates/ctld/src/ha.rs`) wires heartbeat/vote/append transport, node epoch fencing,
  and immediate step-down on higher epoch or lost quorum.
- `T5.1.4` (`crates/purr/tests/cluster/ha_failover.rs`) exercises 3-controller kill, partition,
  split-brain fence, and zero-lost-accepted-job verification.
- `T7.2.1` (`proof/tla/HaFailover.tla`) models Primary/Follower/Candidate, epoch fencing, and
  majority quorum with negative mutants (missing fence, stale election, premature effect release).
- Single-node `purr` keeps zero extra threads, zero extra dependencies, and unchanged `bench/`
  latency.
