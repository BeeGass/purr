# Job notifications

Mail is opt-in for the site and for each submission. An administrator can
configure a local program in `slurm.conf` or the corresponding unified
configuration. The example values below are placeholders.

```text
MailProg=/opt/site/bin/job-notice
MailDomain=site.invalid
```

Purr has no default mail program. With no setting or with `MailProg=None`,
a new request for active notifications is refused with a diagnostic.
The controller checks the executable on startup, reload and dispatch.
A missing or untrusted program at startup or reload disables job mail and
logs a warning. Scheduling continues. Fix the program and reconfigure to
resume the retained queue. A reload does not withdraw an invocation already
running. A valid replacement provider can receive outstanding messages.

Use an absolute path without arguments, owned by root or the effective
controller service account. The existing site-plugin ownership and write
checks apply to the path, its resolved target and parent directories. The
file must have execute permission and no set-user-ID or set-group-ID bits.
The controller uses its configured `SlurmUser` identity when running as
root, otherwise its own. Keep the executable and its interpreters on
trusted, responsive local storage. The program is trusted site code.

## Requesting notifications

```sh
sbatch --mail-type=BEGIN,END,FAIL --mail-user=ops@site.invalid run.sh
sbatch --mail-type=TIME_LIMIT_80,TIME_LIMIT --time=20 run.sh
sbatch --array=0-4 --mail-type=FAIL,ARRAY_TASKS run.sh
```

The same options work in batch directives and for new allocations through
`srun` and `salloc`. A step inside an existing allocation cannot change
the job's subscription. The REST submission fields are `mail_type` and
`mail_user`. The owner can inspect the resolved selection using
`scontrol show job` and the JSON job listing.

* No selection, `NONE`, a recipient alone or `ARRAY_TASKS` alone generates
  no notices. `NONE` suppresses other valid selections. Names are
  case-insensitive and repeated list elements count once.
* `BEGIN` reports an allocation start. `END` includes all final states.
  `FAIL` covers any unsuccessful terminal result, including cancellation.
  If both apply, the controller queues one `FAIL` notice.
* `REQUEUE` reports an attempt returning to the queue. `INVALID_DEPEND`
  reports the first impossible dependency of an attempt, including a job
  left pending by policy. `ALL` selects these two plus `BEGIN,END,FAIL`.
  Purr has no burst-buffer stage-out transition, so an explicit
  `STAGE_OUT` is refused.
* `TIME_LIMIT_50`, `TIME_LIMIT_80`, `TIME_LIMIT_90` and `TIME_LIMIT`
  use elapsed active time and the actual granted limit, including
  shortened backfill grants. Suspension pauses the clock. Changing the
  limit reschedules outstanding thresholds. A threshold fires at most
  once per attempt. Unlimited jobs have no threshold timers. An explicit
  node time-limit result can also trigger the full-limit notice.
* Arrays normally get one start, one requeue per attempt number and one
  result when the last outstanding task finishes. Any unsuccessful task
  makes the combined result unsuccessful. The summary preserves minimum
  and maximum exit codes and the largest terminating signal, including
  tasks already purged. Reopening a finished task adjusts those counts.
  `ARRAY_TASKS` selects individual lifecycle notices. Time and impossible
  dependency notices always identify the task.

The submitting login is the default recipient. An unknown login requires
an explicit address. Purr accepts up to eight distinct comma-separated
ASCII mailboxes or local logins. A local part starts with an alphanumeric
or underscore, then permits these plus dot, hyphen and plus. No empty dot
segments, options, paths, display names or shell syntax are permitted.
The controller qualifies local recipients with `MailDomain` at submission
and retains that choice after reload. The trusted program is responsible
for recipient policy, rate limits and transport. The submission, journal
and retained job history can contain addresses. Ordinary non-owner job
views and node launch orders omit the plan and its command line. Standard
process arguments can be visible to other local users under site policy.

See the public [submission options](https://slurm.schedmd.com/sbatch.html#OPT_mail-type)
and [mail program contract](https://slurm.schedmd.com/slurm.conf.html#OPT_MailProg)
for the reference behavior. Explicit site enablement, refusal of disabled
requests, restricted addresses and the limited environment below are Purr
choices.

## Provider contract and recovery

The controller runs `MailProg -s SUBJECT ADDRESS [ADDRESS ...]` directly.
Each address is one argument. The subject and small text body on standard
input use identifiers, state and numeric data. No command, environment,
script, output or user-selected subject is interpolated. Standard output
and error go to the null device.

The program receives a clean environment with `PATH=/usr/bin:/bin`,
`SLURM_JOB_ID`, `SLURM_JOB_UID`, `SLURM_JOB_MAIL_TYPE`, `SLURM_JOB_STATE`,
`SLURM_JOB_RUN_TIME`, `SLURM_JOB_QUEUED_TIME` and its documented spelling
`SLURM_JOB_QEUEUED_TIME`, `SLURM_JOB_EXIT_CODE_MIN`,
`SLURM_JOB_EXIT_CODE_MAX` and `SLURM_JOB_TERM_SIGNAL_MAX`.
`SLURM_ARRAY_JOB_ID` and `SLURM_ARRAY_TASK_ID` are present when applicable.
Times are whole seconds for the triggering attempt. Array results use the
array ID and combined exit range. The provider also receives
`PURR_MAIL_ID`, stable within this controller history, and
`PURR_MAIL_TRY`, starting at one.

The event position of the originating transition is the message key.
A dedicated worker can start only after the job event and its dispatch
claim are durable. It handles one message at a time outside the scheduling
loop. The outbox holds 1,024 messages. Overflow drops the newest notice,
increments a durable counter and logs the loss. Job results are independent
of this queue. Pre-v5 records default to no subscription or pending mail.

Exit zero records program acceptance. Only the transport can establish
delivery to a mailbox. Other exit codes or inability to start count as a
failed attempt. A three-second timeout sends a kill to the process group.
Timeout, signal, worker loss and recovery of an unacknowledged claim count
as uncertain outcomes. The provider should stay in the foreground and
manage any external work it starts. The controller allows three durable
claims per message with one- and five-second retry delays. An interrupted
claim spends a try even if the program had yet to start. Delayed retries
may arrive after later notices. Failures log the identifier and attempt
without addresses.

`sdiag` and `sdiag --json` expose the current pending count and durable
totals for messages accepted by the program, exhausted messages, uncertain
attempts and dropped messages. An uncertain attempt may later result in an
accepted message. These counters survive both restart and `sdiag --reset`.

A crash after provider acceptance but before the receipt is durable can
cause another invocation. Providers should atomically deduplicate by
controller history and `PURR_MAIL_ID` before forwarding. Reusing a key
across independent clusters or restored old backups requires an additional
site-defined namespace. There is no exactly-once delivery guarantee.

## Checks

The core mail tests replay every generated journal and include v4 input,
attempt fencing, bounded overload, partial array purges and suspension.
`tests/vm/run-mail.sh` uses a private file recorder in a disposable guest.
It covers a nonzero exit, a timeout, a crash between external work and
receipt, address visibility and program trust. No mail transport is needed.
`proof/tla/Mail.tla` models one message under three claims. Its six
configurations check the durability boundary, retry cap, stale receipts,
stable keys, progress under fair execution and a reachable repeated call.
The model abstracts transport, queue contention and clock delays.
