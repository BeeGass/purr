# Operations

- [Day to day](#day-to-day)
- [Having a machine for oneself](#having-a-machine-for-oneself)
- [Watching the cluster](#watching-the-cluster)
- [Reservations](#reservations)
- [Trying another configuration on past jobs](#trying-another-configuration-on-past-jobs)
- [When something fails](#when-something-fails)
- [Disks and backups](#disks-and-backups)

## Day to day

| Task | Command |
|---|---|
| Take a node out of service | `scontrol update NodeName=n1 State=DRAIN Reason="new fan"` |
| Bring it back | `scontrol update NodeName=n1 State=RESUME` |
| Read the configuration again | `scontrol reconfigure`, or `systemctl reload purr` |
| Restart or upgrade a daemon | `systemctl restart purr`; jobs keep running |
| Counters | `sdiag` |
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
| Why does my job not start, and what would let it? | [`purr why JOBID`](commands.md#purr-why) |
| Which GPUs do nothing, and who holds them? | [`purr gpus`](commands.md#purr-gpus) |
| Who asks for much more than they use? | [`purr fit`](commands.md#purr-fit) |
| What happens right now? | [`purr events --follow`](commands.md#purr-events) |
| What is my job doing, seen from inside? | [`purr shell JOBID`](commands.md#purr-shell) |

`purr events` is made for dashboards, notifications and workflow managers: they get a line of JSON
for everything that happens, and do not have to ask `squeue` again and again.

## Reservations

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
| **A daemon crashes or is killed** | systemd starts it again. Jobs and their sessions go on, and no accepted job is lost |
| **A node restarts or loses its power** | Its jobs go back into the queue and begin anew, or end as `NODE_FAIL` if they must not (`--no-requeue`, `JobRequeue=0`, and sessions of `srun` and `salloc`) |
| **A node is cut off** | It keeps its jobs until it has been silent for `SlurmdTimeout` and a little more; then it is `down*` and they are treated as above. What ran there runs on until the node is back and is told to end it, so for that time a job may run twice |
| **It comes back** | `ReturnToService` decides, as in Slurm: with 0 somebody has to say `State=RESUME`, with 1 only if it had restarted before it was missed, with 2 never |
| **A job brings its node down again and again** | After `MaxBatchRequeue` lost runs in a row it is held with the reason `JobHoldMaxRequeue` |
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

**Backup:** copy `<StateSaveLocation>/purr` while the daemon is stopped, or take a file system
snapshot at any time; a copy from any instant is good. The directory contains the environments of
recent jobs, and only the daemon can read it.

**The disk with the state should be fast at syncing.** A job is acknowledged once it is on disk, so
`sbatch` takes at least as long as one `fdatasync`: well below a millisecond on a server SSD, several
on a consumer one, ten and more on a hard disk. Many submissions at the same time share one sync.
`sdiag` shows how long the syncs take.

Many SSDs save power when they are idle and need some 10 ms to wake up for the first submission
after a pause; the kernel parameter `nvme_core.default_ps_max_latency_us` limits that.
