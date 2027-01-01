# Format 7, upgrades and controller failover

purr 0.2.0, 0.2.1 and 0.2.2 use **store format 7** and **protocol 6**. The numbers
answer different questions. The [store version](../../crates/core/src/format.rs)
determines how to decode each file. The [protocol number](../../crates/core/src/msg.rs)
in the greeting governs which messages a connection can exchange.

## Upgrading a store

1. Take a [consistent backup](../operations.md#disks-and-backups) of the whole
   state directory. Keep the old binary and configuration with it. Protect the
   backup as carefully as the live store, which includes job environments.
2. Rehearse the upgrade on a private copy. Check pending jobs, scheduled entries,
   triggers and accounting history after opening the store and again after a restart.
3. Follow the [rolling upgrade instructions](../installation.md#upgrades).
   Local clients on protocols 1–5 retain a [limited set of requests](../installation.md#older-local-clients).
   Node, peer and direct step connections have separate compatibility rules.

**Rolling back to format 6 requires the old backup.** A format 6 controller cannot read new
format 7 records. Restoring the backup returns the queue to that point in time.
Account for submissions and running attempts since the backup before resuming work.

The [store reader](../../crates/store/src/format.rs) decodes each snapshot and
log segment at its recorded version. New `postcard` fields and enum variants go
at the end. When reading older records, `since_7` supplies defaults for the new
fields. The writer starts a current-format segment when it needs to append to
an older log. The [first fixture](../../crates/store/tests/store/fixture.rs)
and [subsequent fixtures](../../crates/store/tests/store/fixture_accounts.rs)
cover formats 1–6. The format 6 case checks a snapshot, later log entries and
history, commits another job, then reopens the store and checks the job,
crontab, trigger and history.

## What the records carry

| Record | Behaviour in format 7 |
|---|---|
| [Controller state](../../crates/core/src/state.rs) | `ha_epoch` and `ha_term_index` default to zero. Replaying an `EpochFence` event rejects a lower epoch. Live partition overrides persist across restart. |
| [Dynamic nodes](../../crates/core/src/dynamic_nodes.rs) | Registration, activation, draining and active run counts are recorded separately from static nodes. Eviction requires a draining node with no active runs. |
| [Jobs](../../crates/core/src/spec.rs) and [site resources](../../crates/core/src/machine/ecosystem.rs) | Jobs carry an optional workload key (`--wckey`) and burst buffer request (`--bb` or `--bbf`). The controller records workload accounting, buffer claims, power state and remote licences. |
| [Reservations](../../crates/core/src/reserve.rs) | `CoreCnt=` reserves physical cores per node. An empty list preserves whole-node reservations. |
| [Recurring jobs](../../crates/core/src/scron.rs) | `CRON_TZ=America/New_York`, for example, applies to subsequent `scrontab` entries. An empty `CRON_TZ=` restores UTC. The scheduler skips nonexistent local times and uses the earlier occurrence of a repeated time. |
| [Node parameters](../../crates/core/src/cluster.rs) | `ShepherdGraceFloor` in `slurm.conf` accepts 0 to 60 seconds, including values such as `250ms`. The [shepherd](../../crates/node/src/shepherd/end.rs) waits for the greater of `KillWait` and this floor between termination and forced cleanup. The default floor is five seconds. |

## What survives a controller failure

A job ID from `sbatch` confirms a [local commit](architecture.md#durability-rule).
With separate stores, the optional [replication bridge](../../crates/ctld/src/ha/daemon_bridge.rs)
wakes on commits and also scans periodically. Its default scan interval is 25 ms.
The Revision 13 fixture measured 0.63 ms to catch up on a single host.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../../.assets/diagrams/acknowledge-dark.svg">
  <img src="../../.assets/diagrams/acknowledge-light.svg" width="100%" alt="In async mode, the default, the job id is returned once the job is on this disk, and the copy on the standby follows. In quorum mode the job id is returned after the standby has its copy.">
</picture>

| Mode | When the client can receive an acknowledgement |
|---|---|
| `PURR_HA_SYNC_MODE=async` (default) | After the local write is durable. If the primary and its disk are lost before the standby catches up, the latest write can be missing on the standby. |
| `PURR_HA_SYNC_MODE=quorum` | With an active replication bridge and peers, the writer also waits for a complete replication scan covering its request. The default wait is 500 ms. |

Setting the mode alone does not enable replication. Check the controller's
peer configuration, listener and shared key before relying on quorum mode.
The scan must see a nonempty write-ahead log (WAL) in the same store. A
directory read error, an incomplete transfer or a lost leadership role leaves
the request unconfirmed. The writer also checks that the path still names
the same open WAL segment before and after the wait.

If confirmation times out, the local bytes can still exist. A later successful
scan can cover them. Check the controller, queue and accounting before retrying
a submission. Restore access to the original directory if it was moved.
An empty directory at the old path is insufficient.

The diagram shows the default asynchronous case in the
[daemon and CLI test](../../crates/purr/tests/daemon_cli_ha_e2e.rs).

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../../.assets/diagrams/failover-dark.svg">
  <img src="../../.assets/diagrams/failover-light.svg" width="100%" alt="The primary returns each job ID after a local sync. The test waits for replication, kills the primary and retrieves all three held jobs from the promoted standby.">
</picture>

The CLI uses a comma-separated list of run directories in `PURR_HA_RUN_DIRS`.
The same test also exercises a shared store with five held jobs. Both cases
check that a new submission after promotion gets a fresh ID. The
[64-node daemon run](../../bench/results/format7/cluster-64node-vs-slurm.tsv)
recorded a **55.05 ms** takeover and 20 of 20 jobs retained on one host (and
**53.66 ms** retaining 20 of 20 jobs across immediate zero-wait `SIGKILL` plus
primary WAL deletion under `PURR_HA_SYNC_MODE=quorum`).
[Measurement conditions](../benchmarks/slurm-comparison.md) matter when
estimating recovery time or the risk of losing recent writes.

### How a standby takes over

The [Linux daemon](../../crates/purr/src/daemons/ha_boot.rs) enables automatic
quorum election for a standby with at least three voters. A separate local
watchdog can monitor the primary's Unix socket through
`PURR_HA_STANDBY_PRIMARY_SOCKET`. It can promote after the socket stays
unreachable for the configured grace period. The two-daemon test above uses
this local watchdog. A read-only replica stays out of promotion.

The [three-peer test](../../crates/purr/tests/live_ha_failover.rs) exercises
a different interface. It writes 50 payloads through `HaClientPool`, checks
that reads on both replicas have reached the requested sequence, and tests
promotion after lease expiry. These checks establish the behaviour of the
replication service. For CLI submissions, the configured bridge and mode
determine the additional acknowledgement requirement described above.
