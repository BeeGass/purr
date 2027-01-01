# Migrating from Slurm 25.11 to purr

Start by trying a representative job in a [private cluster](getting-started.md). You can use
many of your existing scripts, but Slurm and purr have separate queues and control protocols.
Keep the trial small or use spare machines. Both schedulers can allocate the same resources.

Choose the [manual cutover](installation.md#replacing-slurm), a
[side-by-side trial](installation.md#side-by-side-trials-and-automated-cutover),
or the [automated transfer](#transfer-a-slurm-site).

The [comparison with Slurm 25.11.2](benchmarks/slurm-comparison.md) covers
[208 command cases](../bench/results/format7/slurm-diff-175.json). In that run, 185 matched
exactly and 23 had deliberate differences. Check the [compatibility guide](compatibility.md)
for the options, output and failure behavior that matter to your scripts.

## Before switching

1. Install the [0.2.2 package](installation.md#get-it) without changing system command links.
   Inspect your site configuration and the host. The first command reports settings purr
   cannot honor. The second also checks the host and controller, so an inactive controller
   can produce a note before the trial starts.

   ```sh
   purr check --config /etc/slurm/slurm.conf
   purr doctor --config /etc/slurm/slurm.conf
   ```

2. Follow [Getting started](getting-started.md) to give the trial its own runtime directory,
   state and command links. In that shell use `purr squeue` or the trial's `squeue`.
   A script that calls `/usr/bin/sbatch` directly still uses the system binary. Compare
   job IDs, dependencies, output files, resource binding and exit codes before switching.
3. Plan the [cutover](installation.md#replacing-slurm) and [rollback](installation.md#going-back).
   Let running work finish. Save the scripts, submission options and dependencies of waiting
   jobs for resubmission. Choose `FirstJobId` above the old range to avoid reusing log names.
   Keep the old accounting history available separately.

## Which commands to use

| Task | purr 0.2.2 |
|---|---|
| Run one machine | `purr daemon` combines the controller, compute node, accounting and local storage. |
| Run a cluster | Run `purr ctld` on the controller and `purr noded` on compute hosts. [Installation](installation.md#several-machines) covers the shared key and service units. |
| Submit and inspect | `purr links DIR` makes links such as `sbatch`, `srun`, `squeue`, `sacct`, `scrontab` and `strigger`. [Plain commands](commands.md) use the same purr queue. |
| Place different components together | Use `sbatch` with a standalone `:` or a `#SBATCH hetjob` line. Within an allocation, `srun --het-group=1` selects the second [component](groups.md). |
| Display an X application | Run `srun --x11=first xclock` from a shell with a working X display and cookie. See [X11 forwarding](design/slurm-bridge-adr.md#x11-forwarding). |
| Port a SPANK plugin | Use the [executable hook protocol](design/slurm-bridge-adr.md#spank-hooks) and declare the options in `plugstack.conf`. Binary C plugins require porting. |
| Inspect a cluster remotely | `purr top --dashboard` prints one terminal snapshot. `purr top --json` prints one JSON snapshot. |
| Run a REST endpoint | Start [`purr rest`](rest.md) or the `slurmrestd` link separately. Use `https://` for native TLS 1.3 and optionally require client certificates. |

## Settings to check

- Review the [configuration](configuration.md) for `ClusterName`, `NodeName`, `PartitionName`,
  `SelectTypeParameters=CR_Core_Memory`, `KillWait`, `OverTimeLimit`, `DefCpuPerGPU` and
  `PreemptMode`. To compare with a fresh template, run `purr init --mode=cluster`.
- For normal cancellation the shepherd waits for the longer of `KillWait` and
  `ShepherdGraceFloor` before forced cleanup. The floor defaults to five seconds and
  accepts zero to 60 seconds, including millisecond values such as `250ms`.
- With `ScronParameters=enable`, `scrontab` uses UTC by default. A line such as
  `CRON_TZ=America/New_York` applies to following entries. A spring transition skips
  nonexistent times and a repeated fall time runs once. An empty `CRON_TZ=` restores UTC.
- Check software that calls `libslurm.so` or speaks the Slurm wire protocol. It needs
  a [different integration](design/slurm-bridge-adr.md). Test [MPI launch](mpi.md)
  with the library you deploy. Dynamic process creation with `MPI_Comm_spawn` is unavailable.

## Transfer a Slurm site

Use the [0.2.2 transition installer](installation.md#side-by-side-trials-and-automated-cutover)
and the full Linux `purr` binary. Keep Slurm's commands on your path for the
export. Confirm the version and the presence of the
[history importer](../crates/ctld/src/import_slurm.rs) before draining.

```sh
importer=$(command -v purr)
"$importer" version
"$importer" import-slurm --help
```

If you built from source, set `importer` to the absolute path of that binary.
The installer selects its own package with `--version` or `--package`. If you
select 0.2.0, the installer warns and leaves the accounting export for later import.

The transition has three distinct operations. An offline import adds finished
jobs to history. Administrator commands recreate selected configuration in
the live controller. A separate submission pass gives waiting work new job IDs.
Preserve the original database, output files and raw exports until you have
reconciled all three.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../.assets/diagrams/slurm-migration-dark.svg">
  <img src="../.assets/diagrams/slurm-migration-light.svg" width="100%" alt="Finished jobs go through purr import-slurm into the accounting history. Accounts, reservations and schedules are set up with live commands. Waiting batch jobs are submitted again and get new ids. Output files are linked, and exports are kept as an archive.">
</picture>

### Before draining

1. Identify the host running `slurmctld`. The installer uses local systemd
   service state to decide whether to export jobs and accounting. Running it
   on an isolated compute node cannot capture the controller's queue.
2. Record partition and node states. Take an independent, restorable backup
   of your accounting database, configuration, actual `StateSaveLocation`,
   spool and logs. Include any remote accounting and output hosts. Verify
   that the original Slurm tools can list all users and the required dates.
3. Use a fresh, private, absolute `--save-dir`. Its contents can include job
   environments, submission scripts and `slurmdbd.conf`. Keep it outside any
   directory scheduled for cleanup. Here `SAVE_DIR` names that archive and
   `PURR_STATE` names the purr controller's own store.
4. Review the plan. A dry run previews the detected services and paths.
   It cannot establish that later exports or package operations will succeed.

```sh
SAVE_DIR="$HOME/.local/state/purr/from-slurm-$(date +%Y%m%d-%H%M%S)"
sh install-transition.sh --help
sh install-transition.sh --version 0.2.2 --dry-run --save-dir="$SAVE_DIR"
```

The default archive for a user is `${XDG_STATE_HOME:-$HOME/.local/state}/purr/from-slurm`.
Under sudo the script can use the invoking user's home. For root without
an invoking user the fallback is `/var/lib/purr/from-slurm`.

### What to retain

The following paths are relative to `$SAVE_DIR` unless an absolute path is shown.
Availability depends on installed Slurm clients, enabled accounting, permissions
and visible files. Check each export against the original system.

| Source | Archive and use |
|---|---|
| Finished jobs and steps | `db/sacct-full.psv` and its copy `history.txt` contain the headed accounting export. The native importer reads these records. `db/sacct.json` is a separate snapshot when available. |
| Workload trace | `db/replay-jobs.psv` excludes steps. The installer attempts to copy it to `$PURR_STATE/from-slurm-replay.psv` for [configuration replay](operations.md#trying-another-configuration-on-past-jobs). |
| Accounts and policy | `db/sacctmgr.cfg` carries the portable cluster dump. Separate JSON and pipe-delimited snapshots cover accounts, associations, users, QOS, workload keys, clusters and TRES. |
| Accounting files and SQL | The script tries to copy `/etc/slurm/slurmdbd.conf` and regular files named by `AccountingStorageLoc` and `JobCompLoc`. For local MySQL or MariaDB with a dump utility and gzip, it attempts a `--single-transaction --quick` snapshot at `db/<database>.sql.gz`. |
| Reservations and schedules | `db/reservations.json` and `db/scrontabs/<user>.scrontab` are inputs to the live restore. An ordinary user can export only their own schedule. |
| Waiting and held jobs | `all_jobs.json`, `transfer_plan.json` and per-job directories hold scripts, options, metadata and available environments. The `ids` file maps old IDs to new submissions. |
| Daemon logs | Local files from `/var/log/slurm/`, `SlurmctldLogFile` and `SlurmdLogFile` are copied where accessible to `/var/log/purr/from-slurm/`. Retain remote logs and journal exports separately. |
| Job output | Existing readable output and error files can be indexed by symbolic links and a `manifest.tsv` under `~/.local/state/purr/logs/<cluster>/slurm/`. The two-week batch cleanup scans numeric `.out` files in the parent directory. Keep the link targets mounted and readable. |

The SQL dump is a backup. Native history comes from `sacct`, and account
definitions come from `sacctmgr`. No automatic dump is provided for a remote
server or PostgreSQL. Confirm the dump contains usable data by restoring a
copy on an isolated system. An existing gzip file alone is insufficient evidence.

### Rehearse the history import

Before cutover, export a sample with the original Slurm `sacct`. Keep the
header, both job IDs and step rows. Use Unix timestamps. An export using
`-X` omits the steps, and `-n` omits the header. Use a single cluster and
check the IDs for reuse across your chosen time range.

```sh
umask 077
trial=$(mktemp -d)
cols=JobIDRaw,JobID,JobName,User,UID,GID,Account,QOS,WCKey,Partition,WorkDir,StdOut,StdErr
cols=$cols,NodeList,NNodes,NCPUS,ReqMem,ReqTRES,AllocTRES,Submit,Eligible,Start,End
cols=$cols,ElapsedRaw,TimelimitRaw,UserCPU,SystemCPU,MaxRSS,ConsumedEnergyRaw,State,ExitCode
SLURM_TIME_FORMAT=%s sacct -a -P -S now-7days -E now -o "$cols" > "$trial/sample.psv"
"$importer" import-slurm --state-dir="$trial/store" --sacct="$trial/sample.psv"
"$importer" import-slurm --state-dir="$trial/store" --sacct="$trial/sample.psv"
```

On the second pass, expect zero new jobs. Compare imported jobs, attached
steps, existing IDs, non-final or malformed records and the highest ID with
the input. Inspect the exported rows for embedded pipes or newlines. The
reader splits plain UTF-8 text at those separators. It requires `State` and
either `JobIDRaw` or `JobID` and rejects mismatched row widths before opening
the destination. Each new terminal job needs a numeric UID or a locally
resolvable user. An unresolved owner stops the import before history is written.

- A recognized terminal parent is required. Batch and numbered steps such
  as `777.batch` and `777.0` attach to it. An auxiliary `.extern` row can
  contribute usage without a separate step entry.
- A positive numeric `JobIDRaw` identifies the job. Keep a distinct raw ID
  for each array task and the `base_task` display form in `JobID`. Repeated
  numeric IDs in one file can collapse together. IDs already in live state
  or history are skipped, including when the second file has more detail.
- The importer maps owner and group, account, QOS, workload key, partition,
  times, output paths, state, exit code and cancellation UID where supplied.
  Check numeric UID and GID mappings before importing. It prefers `AllocTRES`
  over `ReqTRES` and reconstructs allocation information using the first node.
  Detailed rank layout and live GPU samples cannot be recovered from this export.
- Parent and step CPU values can overlap. A nonzero parent total takes
  precedence. Otherwise the importer uses step CPU time. RSS and energy
  take the maximum reported values. Reconcile totals before using these
  records for resource estimates or billing. Scripts and environments for
  finished jobs are outside the history import.

### Cut over and check the destination

When the rehearsal and backups are complete, run the transition on the
controller host.

```sh
sh install-transition.sh --version 0.2.2 --wait --save-dir="${SAVE_DIR:?set the archive directory}"
```

The installer drains Slurm, waits for running jobs, captures available records,
stops Slurm services and attempts the history import before starting purr. `--now`
requests requeue and hold for running batch work and ends interactive sessions.
`--skip-jobs` skips capture and resubmission of waiting batches. Use `--dry-run`
for inspection. Running without a job-handling flag can still install software.

**Check the state directory before relying on automatic import.** An explicit
`--state-dir` takes precedence. With a configuration file, a root controller
normally appends `/purr` to `StateSaveLocation`, including the default
`/var/spool/slurmctld`. Without a configuration file its default is
`/var/lib/purr`. The installer reads the main configuration file directly.
If your site sets paths through includes or service overrides, confirm that
the [daemon](../crates/purr/src/daemons/roles.rs) uses the same destination.

If the binary lacks the command, an export failed or the wrong directory
was used, inspect the warnings and original exports first. For a manual
import, stop the controller that owns the destination, back up the store,
and run the following as its owner with both paths set explicitly.

```sh
"$importer" import-slurm --state-dir="${PURR_STATE:?set the controller store}" \
    --sacct="${SAVE_DIR:?set the archive directory}/db/sacct-full.psv"
```

Check `FirstJobId` against both historical and pending IDs before startup.
The transition script attempts to raise it and saves `slurm.conf.bak` when it
edits the file. Running `import-slurm` alone does not advance the next job ID.
Do not point the command at a running controller or at the Slurm spool itself.

### Reconcile the live queue

Once purr is serving requests, use its command links. For the examples below,
replace 777 with a known completed job and choose a date that covers the import.

```sh
sacct -j 777 -P -o JobID,JobName,State,MaxRSS,ExitCode
purr history -a -S 2000-01-01 -n 100
purr logs 777
purr logs -e 777
purr fit -a -S 2000-01-01
sreport job SizesByAccount Start=2000-01-01 End=now
sacctmgr show association
scontrol show reservation
scrontab -l
squeue
```

1. Compare job and step rows, including a cancelled job and an array task.
   `purr logs` opens the original path. It cannot recover missing output
   bytes from accounting. `purr fit` filters short and ineligible jobs.
   Job-based `sreport` results depend on the imported allocations and dates.
   Slurm's full node and reservation history is outside the job export.
2. Check the [account hierarchy](design/accounts.md), users, associations,
   QOS, fair-share settings and TRES limits after `sacctmgr -i load`.
   Compare running and future reservations with the JSON snapshot, including
   times, nodes, core counts and access. Check each user's recurring schedule.
   Check the `.loaded` markers and compare the actual entries with the archive.
   The live restore can succeed for some records before another fails.
3. Match waiting work against `transfer_plan.json` and `ids`. The installer
   submits parents before children, stages jobs on hold and releases work
   marked runnable. Check users, working directories, environments, dependency
   IDs, output paths and retained holds. Resolve omissions before resubmitting
   anything. A second installer run after Slurm stops may skip the export path.
4. For a scheduling comparison, run
   `purr replay "$SAVE_DIR/db/replay-jobs.psv" old/slurm.conf candidate/slurm.conf`.
   This runs an offline simulation without submitting jobs.

### Package removal and rollback

Leave `--purge-slurm` off during the migration. The installer disables Slurm
services, including `slurmdbd`, without issuing database drops or instructing
the SQL server to stop. Keeping the packages makes [rollback](installation.md#going-back)
easier. Reconcile jobs submitted on purr before reopening Slurm.

`--purge-slurm` requests removal of the Slurm and Munge packages. Before
package removal, the installer backs up selected files it finds in the
configured controller spool or its default. It copies records
such as `job_state`, `resv_state`, `assoc_mgr_state`, `assoc_usage`,
`qos_usage` and `trigger_state` under `spool-backup/`. It retains the packages
if the service is unavailable or a transfer reports incomplete history or
metadata. The script leaves original logs, spool directories, database files
and local overrides out of its own cleanup. Package managers can still remove
dependencies or run distribution-specific scripts. Keep independent backups.

### What the tests cover

The [import test](../crates/purr/tests/import_slurm.rs) imports a finished job,
a 4 GiB batch step and a 2 GiB numbered step. It skips a waiting job, repeats
the import, starts a private controller, checks the store lock and reads
the historical steps, stdout and stderr. The [installer fixtures](../tests/installers.sh)
exercise previews, store selection, spool copies and a failed SQL export.
These checks use synthetic data. Test your own database restore, package removal
and multi-user replay on a disposable copy before scheduling a production cutover.

## Upgrading an existing purr site

purr 0.2.2 uses the same [store format 7](design/format-7.md) as 0.2.0 and 0.2.1.
It also reads purr stores in formats 1 through 6. Back up the state directory
before the [upgrade](installation.md#upgrades). A controller that only understands
an earlier store format cannot read format 7 records.
