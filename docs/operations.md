# Operations

- [Day to day](#day-to-day)
- [Having a machine for oneself](#having-a-machine-for-oneself)
- [Watching the cluster](#watching-the-cluster)
- [Launch forwarding](#launch-forwarding)
- [Reservations](#reservations)
- [Logging in to nodes with ssh](#logging-in-to-nodes-with-ssh)
- [Trying another configuration on past jobs](#trying-another-configuration-on-past-jobs)
- [When something fails](#when-something-fails)
- [Disks and backups](#disks-and-backups)

## Day to day

| Task | Command |
|---|---|
| Take a node out of service | `scontrol update NodeName=n1 State=DRAIN Reason="new fan"` |
| Bring it back | `scontrol update NodeName=n1 State=RESUME` |
| Quarantine a node | `scontrol update NodeName=n1 State=QUARANTINE Reason="replace fan"` |
| [Qualify a repaired node](soak.md) | `scontrol update NodeName=n1 State=SOAK` with the site policy enabled |
| Read the configuration again | `scontrol reconfigure`, or `systemctl reload purr` |
| Restart or upgrade a daemon | `systemctl restart purr`; jobs keep running |
| Counters | `sdiag` |
| Inspect current health and load | `purr doctor` and `purr top --dashboard` |
| Log | `journalctl -u purr`, or `SlurmctldLogFile` if there is one |

## Having a machine for oneself

```console
$ sudo purr off
n1 is yours, until you say purr on.
Back in the queue, to begin anew: 2 (train.py), 5 (pytest).

$ sudo purr on
In service: n1.
```

`purr off` takes the machine it is said on out of service, or the nodes that are named. Batch jobs that
run there go back into the queue; sessions, and jobs that must not be repeated, are cancelled.
`purr off --drain` leaves alone what runs and only starts nothing new. The daemon stays, so that jobs can
be submitted all the while and the queue can be looked at. It lasts until `purr on`, also when the machine
is restarted.

## Watching the cluster

| Question | Command |
|---|---|
| What is going on right now? | [`purr top`](commands.md#purr-top) |
| Why does my job not start, and what would let it? | [`purr why JOBID`](commands.md#purr-why) |
| Which GPUs do nothing, and who holds them? | [`purr gpus`](commands.md#purr-gpus) |
| Who asks for much more than they use? | [`purr fit`](commands.md#purr-fit) |
| What happens right now? | [`purr events --follow`](commands.md#purr-events) |
| What is my job doing, seen from inside? | [`purr shell JOBID`](commands.md#purr-shell) |
| Where does a job that hangs stand? | [`purr stacks JOBID`](commands.md#purr-stacks) |

`purr events` is made for dashboards, notifications and workflow managers: they get a line of JSON
for everything that happens, and do not have to ask `squeue` again and again.

## Launch forwarding

Set `LaunchTree=4` in `purr.conf` to use four-way forwarding for larger
allocations. Choose a width from 1 to 16. Zero is the default. Enable it
after updating every node daemon and checking the peer paths. A width of
one is useful for exercising a chain of relays. Allocations no wider than
the chosen width use direct launches.

The controller sends rank zero the ordinary payload and sends each other
rank an invitation naming the attempt, rank and expected digest. Parents
forward the common run description and environment through the peer
gate. The script stays on rank zero. Each receiver verifies the payload
and its own position before launching. Forwarded data by itself grants
no permission. Keep the cluster key and the participating daemons trusted.

Payloads over 7 MiB use direct delivery. A daemon allows four forwarding
workers and 128 pending invitations. After two seconds without valid data
it requests a direct launch. It buffers up to 64 subsequent signals, limit
changes or freezes for a waiting attempt. Overflow forces reconciliation.
Only a direct cancellation can withdraw a pending launch.
Disconnection clears pending invitations and cancellation commitments. See the
[three-node failure test](../crates/purr/tests/cluster/nodes.rs) and
[message-order model](../proof/tla/LaunchRelay.tla).

### Cancellation forwarding

With `LaunchTree` enabled, `scancel JOB` by the owner can follow the
same tree. The job must have received a tree launch. Every participating
daemon must have advertised support on its current controller connection.
Changing a connection, losing a rank before dispatch, turning off forwarding
or mixing versions selects direct cancellation. Operator cancellation on
behalf of another user, signals, preemption and requeue also stay direct.

At launch, the controller keeps a fresh random value in memory and sends
only its digest to each daemon over the control connection. The daemon
binds this commitment to the job, attempt, rank and tree width. The value
is released to rank zero only after the controller has durably recorded
the owner's decision. Rank zero also receives its normal direct order.
Children accept a peer copy on the authenticated cluster tunnel only for
the matching live supervisor with a current commitment. They consume it
once, use the allocation's own destination list and send the ordinary
end order to the supervisor. Neither launch data shared with the job nor
spool records, client queries or log messages carry this value.

Each daemon tries each child once without waiting for the socket to
become writable. After 250 ms the controller begins direct retries for
the ranks still awaiting a receipt. It handles up to 128 deadlines per
event-loop turn. Descendants use the same deadline regardless of tree
depth. Delivery acknowledges the order only. The usual process cleanup,
`KillWait`, completion reports and accounting still govern release.
A restart recovers the durable decision and uses direct reconciliation.
A restart alone cannot cancel an active run.

The controller retains at most 1024 active tree authorizations across
65,536 ranks and at most 65,536 retry entries. A daemon retains at most
1024 commitments. Overflow uses direct delivery or the timed direct
retry. The root, daemon service accounts, cluster key and daemon socket
directories must be trusted and isolated from untrusted jobs. A client
that reaches the user socket or presents a run ID alone has no authority
to forward a cancellation.

The [private-cluster tests](../crates/purr/tests/cancel_tree.rs) exercise
two-hop delivery, a stalled sibling, missing forwarding, control-link
replacement and controller crashes. The optional upgrade case takes
`PURR_OLD_NODE` pointing at a prior protocol-4 executable. It starts the
job on a matching old controller and nodes, replaces those four daemons
while all three supervisors survive, and cancels through the new controller.
New launches cannot use a mismatched node protocol. These tests
use three logical nodes on one host. They establish no throughput or
tail-latency result for a physical cluster.

## Reservations

Use `CoreCnt=2` to reserve two cores on a node while leaving the remaining
capacity available to other jobs. A job can name alternatives in order with
`sbatch --reservation=course,overflow lab.sh`. Check the
[reservation rules](compatibility.md#reservations) for account access and time limits.

Operators can change a live partition with a command such as
`scontrol update PartitionName=main MaxTime=00:30:00`. Check the result with
`scontrol show partition main`. These [overrides survive a controller restart](../crates/purr/tests/reservations_partitions_energy.rs).

Nodes can be kept for some users, or for maintenance, for a while:

```bash
scontrol create reservation ReservationName=course Users=alice,bob Nodes=n[1-4] \
    StartTime=2027-01-11T09:00 Duration=3:00:00 Flags=WEEKLY
scontrol create reservation Users=root NodeCnt=2 PartitionName=main StartTime=now Duration=60 \
    Flags=MAINT
sbatch --reservation=course lab.sh
scontrol show reservation
scontrol update ReservationName=course Duration=4:00:00
scontrol delete ReservationName=course
```

Jobs that would run into a reservation wait or go elsewhere, and shorter ones still run before it.
Guests leave when it begins.

A job that names the reservation runs only on its nodes and only while it lasts. If its time limit
is longer than what is left, it gets a shorter one when it starts, which `squeue` shows and
`--signal` goes by; for less than a minute it does not start. A job whose reservation is gone waits
with the reason `ReservationDeleted`, until it is moved out with
`scontrol update JobId=... ReservationName=`.

A reservation is refused if a running job may still be there when it begins, or if another
reservation is in the way. `Flags=IGNORE_JOBS` and `OVERLAP` allow it anyway, and `MAINT` may
overlap others. `HOURLY`, `DAILY` and `WEEKLY` repeat it until it is deleted.

## Logging in to nodes with ssh

As `pam_slurm_adopt` does: whoever has a job on a node may log in there with ssh, and the session
is part of the job, with its cores, memory and GPUs, until the job ends. Whoever has no job there
is kept out. Set it up on every compute node:

1. Take `pam_systemd` out of what `sshd` runs, as `pam_slurm_adopt` asks too: on Debian and
   Ubuntu remove its line from `/etc/pam.d/common-session`, on Fedora and RHEL from
   `password-auth` and `system-auth`. Package updates can put it back, so look again after them.
2. Add `purr adopt` to the PAM stack of `sshd`:

```bash
# /etc/pam.d/sshd: the account check, after the other account lines
account required pam_exec.so quiet /usr/local/bin/purr adopt action_adopt_failure=deny action_generic_failure=deny
# /etc/pam.d/sshd: after the line that loads the common session ones ("@include common-session")
session required pam_exec.so quiet /usr/local/bin/purr adopt action_adopt_failure=deny action_generic_failure=deny
```

`UsePAM yes` must be set in `sshd_config`, as it usually is. Give both lines the same options:
`allow=@admins` on the account line alone would let them past it and refuse them at the session.

`pam_systemd` moves every login into a session of its own, out of the job, and starts a systemd
manager for the user. Where it stays or comes back, the session line takes the login back into
the job, and refuses it if the job ended in between. What the login asks the user's manager to
run (`systemd-run --user`, user units, D-Bus services) is still outside of every job: without a
limit on cores or memory, with every GPU, and it may stay when the job ends. Only step 1 takes
that way away. A manager that runs for another reason can also be reached, so do not let users
linger on compute nodes (`loginctl enable-linger`).

Leave `user_readenv` of `pam_env` off, as it is by default: what a user puts into the PAM
environment also reaches the programs that `pam_exec` runs as root.

Try it with a second root shell open: with `deny` for failures, a mistake here keeps every user
but root out.

| Option | Meaning |
|---|---|
| `action_no_jobs=deny\|ignore` | The user has no job here (`deny`) |
| `action_unknown=newest\|allow\|deny` | Several jobs, and which one the login comes from cannot be told (`newest`) |
| `action_adopt_failure=allow\|deny` | The login cannot be made part of a job (`allow`) |
| `action_generic_failure=ignore\|allow\|deny` | Anything else fails, such as no answer from the node daemon (`ignore`) |
| `allow=USER,@GROUP` | Who may log in without a job, such as administrators; root always may |
| `warn_only` | Say what would be refused, and let it in, to try it out |
| `service=NAME` | The PAM service it acts for (`sshd`); `*` for all |
| `run_dir=DIR` | Where the node daemon's sockets are (`/run/purr`) |

The defaults are those of `pam_slurm_adopt`. For production, deny what fails, as above.

With several jobs on a node, the session goes into the one the connection comes from: an
`ssh n2` from inside job 7 on `n1` goes into job 7 on `n2`. From a login host it goes into the
newest.

A refused login sees only that the connection was closed; why is in the system log:
`journalctl -t purr-adopt`. OpenSSH 9.8 and later also turns an address away for a while after
logins of it were refused (`PerSourcePenalties`).

Jobs need cgroups on the node (`ProctrackType=proctrack/cgroup`, which needs `purr` to run as
root there). The variables of the job, such as `CUDA_VISIBLE_DEVICES`, are not set in the session;
devices the job does not hold cannot be opened anyway with `ConstrainDevices=yes`.

## Comparing recorded dispatches

```sh
purr replay --events /backup/state/purr old/slurm.conf alternate/site.toml
```

Use a stopped controller's state directory, its `StateSaveLocation`, or a
consistent backup. A separate `events` directory can also be read alone.
The reader validates the frame checksums, closed commit ranges, snapshot
prefix and state transitions. It refuses torn frames and gaps. It never
opens a controller writer, repairs a tail, executes a script or calls a
site plugin. Keep a copy of the old configuration with the backup.

With `KeepEvents=yes` in `purr.conf`, snapshot rotation saves private
copies of retiring event segments below `events/`. Activation after
earlier rotations starts with a copy of the preceding state. These files
exclude blob payloads and separate accounting records. Events can still
contain user identities, commands, labels, file names and output tails.
Treat the directory as private controller data. Retention is off by
default. It consumes disk until an administrator archives or removes
data. Turning it off stops future copies and can create a gap if it is
later re-enabled. Never remove files from the live store to run a replay.

The report reconstructs the historical state at each contiguous group
of starts and at the end of other committed batches with pending jobs.
For every configuration it rebuilds a private scheduler with the actual
running jobs, node status, placement constraints, reservations, accounts,
scope state and dependencies. It recalculates unfixed priorities.
Registered nodes are assumed present until recorded administrative
changes. Transient links and live meters are unavailable offline.

`unique_runs` counts attempts with any grant opportunity. `grants` counts
all proposals, including a repeated opportunity in different windows.
`same_run_nodes` counts matches of attempt and node list to a recorded
start. Wait percentiles use submission to the first opportunity. CPU
fairness is Jain's index over proposed CPU grants per observed submitting
UID, including zeros. GPU slots per window include fractional shares
under the named configuration. The recorded row uses the first
configuration's device catalog. Recorded GPU busy microseconds come from
the actual node reports. Measurements and proposal counts have different
units.

The next window always uses the recorded grants and releases. This
isolates the effect of a policy at a particular historical decision.
To follow the consequences of a different start, use continuous replay.

## Continuous event replay

```sh
purr replay --events /backup/state/purr --continuous old/slurm.conf alternate/site.toml
```

Use the same private backup as above, with its original configuration
first. The first row shows what happened. Each configuration then gets
one private controller for the entire observed interval, from the first
to the last timestamp in the retained log. It starts with the snapshot's
actual pending jobs, owners, usage, registrations and reservations. A job
already running contributes resource time only inside the interval.
The reader opens no writer and the simulator discards launch and hook
effects. It never restores job blobs or executes archived commands.

The experiment holds **admission** fixed. Each recorded submission keeps
its real job ID, UID, association, QOS, eligible partition list, resolved
limit, resource request, array, dependencies and scope. Use this for
dispatch policy, priorities, partition membership and capacity experiments.
A changed default partition or submission plugin cannot reroute past jobs.
A new node needs a recorded registration before it can run anything.
The scheduler recomputes unfixed priorities and uses its own grants, start
times, dependency outcomes, accounting charges, reservations, timers,
backfill and shortened limits. No recorded usage debit is charged twice.

Suppose a job actually ran from 1 to 9 seconds. Starting it at 6 occupies
the new grant until 14, subject to its time limit and administrative
events. The old release at 9 has no effect. If the archive stops at 12,
the job is running in this row and contributes six seconds of allocation.
The simulation does not extrapolate hardware speedups or infer behaviour
after the log ends.

* A measured run takes the recorded start-to-finish duration, including
  cleanup, on all granted nodes together. Normal exits, failure states
  and result fields follow the run. A shorter grant, including configured
  overtime, can force a timeout and suppress its result fields. An observed
  timeout remains a timeout even with a larger limit. Completion releases
  every node together. Recorded occupancy instead uses each node's actual
  release time.
* Explicit user cancellations stay at their original wall time, including
  cancellations while pending. A simulated stop releases its allocation
  immediately. Drains prevent new starts and allow owners to finish. DOWN
  fails current owners. Reconnects, soak and quarantine follow recorded
  registrations and administrative state. There are no artificial loss
  timers, new health probes, driver readings or estimates of client presence.
* Equal timestamps process due synthetic completions, then external events
  in archive order, then a dispatch pass. A zero-duration job can wake a
  dependent in another pass at that same millisecond. The archive omits
  some controller times, notably for reservation and account changes.
  `imputed_inputs` counts changes assigned to the preceding timestamp
  or the first timestamp for an untimed prefix. A log with no usable time
  or a backward clock is refused.
* Unknown demand includes unfinished jobs, jobs that never started and
  runs interrupted by a recorded scope end, node failure order or usage
  limit. An alternative grant with no measured duration holds to its limit
  or the observation boundary unless stopped first. Its limit produces a
  timeout. `unknown_runtime_starts` counts starts in this category,
  excluding explicitly cancelled jobs. `stale_inputs` counts historical
  changes whose targets are already gone, including expired reservations.
  `ignored_samples` counts skipped progress, profiling and trace events.

The tab-separated rows count new starts, finished jobs by terminal state,
pending and still running jobs. Wait percentiles measure submission to
start among new starts. `charges` counts recorded or simulated accounting
usage entries. `CPU_ms_Jain` is the square of total allocated CPU-ms
divided by the number of distinct workload UIDs times the sum of squared
per-UID CPU-ms, including users receiving zero. CPU and GPU allocation
percentages divide held resource-ms by configured capacity times the
common elapsed interval, including downtime. Each GPU share contributes
its units divided by that device's units. Device indices use the named
configuration for its row and the first configuration for recorded data.
Keep device order and share definitions consistent for inherited owners.
Missing device indices increment `unmapped_devices` and suppress the GPU
percentage. A dash indicates an unavailable statistic. Only
`recorded_gpu_busy_us` measures reported physical activity.

Use paired windows for histories involving retries, suspension, undo,
guest grants, runtime relicensing, services, sweeps, federation, priced
jobs or checkpoint-driven moves. Continuous replay rejects these cases,
active prefix owners already ending, edits to running jobs other than
result fields, conflicting scope lifetimes and candidate displacements
that require new attempt durations. Scope lease ends follow the archive.
The controller determines race winners from alternative completions.
Transient pressure and health samples cannot be recreated, so policies
needing fresh meters can make fewer grants. Neither mode models physical
utilization under a different policy. For a workload without retained
controller events, use the accounting history mode below.

## Trying another configuration on past jobs

`purr replay` plays a job history through the controller, faster than it happened, and compares
how long the jobs would have waited. The history can come from Slurm:

```bash
SLURM_TIME_FORMAT=%s sacct -a -X -P -S 2026-11-01 -E 2026-12-01 \
    -o JobIDRaw,Partition,Submit,Eligible,Start,End,ElapsedRaw,TimelimitRaw,ReqTRES,State > jobs
purr replay jobs /etc/slurm/slurm.conf new/slurm.conf
```

It lists the jobs that gain and lose most. Dependencies, constraints and the limits of users are
not in the history, and people would have behaved differently if they had waited less, so take the
result as a hint.

## When something fails

| What | What happens |
|---|---|
| **A daemon crashes or is killed** | systemd restarts it. Job shepherds keep running and the controller recovers acknowledged jobs from its local store. |
| **A standby takes over** | With separate stores, the last replicated state can lag the primary. See [the failover sequence](design/format-7.md#what-survives-a-controller-failure) before choosing a recovery plan. |
| **A node restarts or loses its power** | Its jobs go back into the queue and begin anew, or end as `NODE_FAIL` if they must not (`--no-requeue`, `JobRequeue=0`, and sessions of `srun` and `salloc`) |
| **A node is cut off** | It keeps its jobs until it has been silent for `SlurmdTimeout` and a little more; then it is `down*` and they are treated as above. What ran there runs on until the node is back and is told to end it, so for that time a job may run twice |
| **It comes back** | `ReturnToService` decides, as in Slurm: with 0 somebody has to say `State=RESUME`, with 1 only if it had restarted before it was missed, with 2 never |
| **An automatic retry would exceed `MaxBatchRequeue`** | Lost nodes, node launch failures and configured exits count together. Only an administrator can release a job held with reason `JobHoldMaxRequeue` |
| **A job shows `SPECIAL_EXIT`** | Its script matched [`RequeueExitHold`](configuration.md#retrying-a-batch-script). Check `sacct -D -j JOB` and release it with `scontrol release JOB` once ready |
| **A job cannot be killed** | The node is drained, with a reason that names the job |

**If the disk is full,** the controller waits for space and says so in its log. Commands wait too,
running jobs go on, nothing is lost, and it continues by itself. The same holds for
`SlurmdSpoolDir` on a node: a job that ends there is reported once there is room for its record.

**If the daemon does not start** because its log is damaged, it names the file and the place. A
damaged end of the last file is repaired without asking, since that is what a power failure leaves
behind. Anything else means that the disk has lost data that it had confirmed: restore a copy, or
move the directory away to start empty.

**Do not clear or move `SlurmdSpoolDir` while jobs run.** A node that finds it empty ends the jobs
that it still ran, and the controller queues them again or counts them as failed. To change the
setting, drain the node first: jobs of the old directory would go on unseen.

## Disks and backups

For a complete backup, stop the controller cleanly and copy
`<StateSaveLocation>/purr`. Keep the same permissions on the backup. It can
contain job environments and submitted bundles. For an online backup, take a
consistent filesystem snapshot of the **whole** state directory. An online
snapshot restores the log prefix present at that instant. It cannot include
later commits or submissions still held only in runtime memory.

Restore into a **new directory** and keep the original intact until you have
checked the queue, accounting, and next job number. Do not restore files over
a running controller or let a test restore contact its workers. An independent
copy ignores the original controller's runtime files even on the same boot.
It can skip reserved job numbers. A clone is an independent cluster. Fence
the original before giving a replacement controller access to production nodes.

### What an answer waits for

`CommitMode` is an opt-in controller setting in this development tree. The
published 0.2.2 package predates it. A controller restart applies changes.
Every HA role uses `disk`, including a shared-store standby promoted by a
socket watchdog. A controller elected by quorum must start WAL replication
before it announces promotion. A socket watchdog alone provides no quorum
confirmation.

| Mode | Earliest acknowledgement | Earliest launch | If controller power fails |
|---|---|---|---|
| `disk` (default) | Local log sync, plus configured quorum confirmation | Durable launch record | Confirmed local commits survive with intact storage. |
| `crash` | Complete runtime record with a reserved job number | Durable launch record | Recent acknowledged submissions can be lost. |
| `fast` | Same as `crash` | The first launch can use its runtime record | A running job can lose its record or run again after reconciliation. Use only for repeatable work. |

Both early modes rely on a private, memory-backed runtime directory that
survives a process restart, normally `/run/purr`. The controller keeps two
rotating files there while it writes the durable log. The same store on the
same boot checks their identity and replays a contiguous missing suffix.
Do not remove these files during a restart, restore an individual marker, or
downgrade a running early-mode store. Stop cleanly and take a backup first.
Recovery refuses malformed metadata and missing owned files. If it stops,
preserve the state and runtime directories together for inspection. For an
older experimental marker containing only a path, first recover and stop
cleanly with the matching writer. Confirm durable state before migrating.

After an uncertain `fast` restart, pending first attempts advance to the
next attempt. New launches wait for every configured worker to reconnect
and account for its outstanding runs. Neither `SlurmdTimeout` nor marking
a node down proves its previous work has stopped. A permanently unreachable
worker therefore blocks new starts in this recovery state. Keep membership
stable while recovering. This is a narrower condition than ordinary node
loss during normal operation.

Before switching an early-mode store to HA, stop it cleanly and upgrade all
peers. If the store contains an `ids` file, the bridge replicates that job
number reservation atomically before snapshots and the WAL. Older peers
reject that file. Wait for an asynchronous standby to catch up before
promotion. The runtime files stay on their original host.

The job's shepherd syncs its final report and directory entries before
signalling completion. A slow disk can delay completion. The node daemon
can send its own failure reports while retrying a failed local write until
the controller confirms them. See the [model assumptions and
comparison tests](../proof/README.md#what-an-answer-waits-for).

**Choose storage with low sync latency.** The writer can use
`pwritev2(RWF_DSYNC)` for frames that fit in preallocated space on supported
Linux filesystems. Otherwise it writes and syncs separately. Concurrent
submissions can share a sync. Use `sdiag` to check the observed times.

By default the controller can acknowledge a durable local write while its
standby catches up. With [quorum replication](design/format-7.md#what-survives-a-controller-failure)
enabled, check peer health and the original state directory if acknowledgements
stall. A failed replication check withholds the acknowledgement without undoing
the local write. Look for the submitted job before sending it again.

Many SSDs save power when they are idle and need some 10 ms to wake up for the first submission
after a pause; the kernel parameter `nvme_core.default_ps_max_latency_us` limits that.
