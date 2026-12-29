# Versioned command output

Place `--json` or `--json=v1` immediately after `purr`, before the command.
Use `--purr-json` or `--purr-json=v1` as the first option on a named link.
An unsupported version returns `ERR_VERSION` before the command runs.

```sh
purr --json check --config site.toml
purr --json=v1 run -c 1 -m 128M -t 5m -- sh -c 'echo hello'
purr --json squeue -h -o '%i'
sacct --purr-json -j 42
```

The command-local `squeue --json` and existing `PURR_AGENT=1` formats keep
their original schemas when there is no leading option. The leading option
does not set an environment variable, grant privileges, enter a scope, add a
commit label, redirect stdin or change job ownership. Output goes through
nonterminal descriptors. Use the ordinary command to interact through a
terminal. A long-running service ends its stream when the service returns.
Private daemon transports and exec helpers (including `bundle-exec`, the
internal pool launchers and `agent cache-exec`) require their own descriptors.
Explicitly wrapping them returns `ERR_UNSUPPORTED` without starting them.

## Reading the stream

Parse one JSON object per line of standard output against the
[command schema](purr-command-v1.schema.json). Standard error is captured
inside the records. Check `schema` for `purr.command/1`. Each line names
the `command`, a zero-based consecutive `seq` number and an `event`.
Allow new optional members. Process the records in order and require one
final `result` at end of file. A killed command, closed reader or interrupted
transport can leave a partial stream. An absent result means the final
outcome is unknown. Check the job or use an idempotency key before retrying
a submission.

| Event | Fields |
|---|---|
| `rpc` | `protocol`, `method`, `kind`, `ok` and a selective summary of one controller response. A refusal includes `error`. Multi-job replies also list individual `failures`. |
| `value` | `data` is a complete nested JSON object, such as a job record, node, configuration check or version. Nested schemas belong to the original command. |
| `stdout`, `stderr` | `encoding` is `utf8` or `hex`. Decode `data` and concatenate **bytes** in sequence order separately for each channel. |
| `result` | `status` is the exit status, `ok` means it is zero. Otherwise `error` describes the failure. `rpc_count` and `failed_rpcs` count RPC records. An optional `cause_seq` points to the matching failed RPC. |

Earlier v1 producers omit `method` and the counters. Treat new members as
additive. A command can fail before an RPC, with both counters at zero.

Application and log streams always travel as bytes. Output resembling
controller JSON cannot inject events or change the return code. The readers
use bounded socket buffers. A non-stream command can produce one `value`
per complete compact object of up to 256 KiB including its newline. Other
text, explicitly formatted output and longer lines use byte records. A split
UTF-8 sequence can make a chunk hexadecimal. Cross-channel order is the
order of receipt. Never infer a global job clock from it.

The RPC records describe messages received by this invocation's client.
The binary transport keeps its own negotiated protocol number. A submitted
job has `kind:"submitted"`, `job`, `tasks` and `known`. Startup and completion
notifications give job and attempt numbers. A query response can give a
count and cluster name, with the requested rows in subsequent output. The
projection excludes credentials, scripts and environment payloads. This
does not redact a command explicitly printing a token, script or job output.
Protect the resulting stream accordingly. Daemon connections serving others
are excluded. An idempotent command can succeed despite an individual RPC
failure, such as cancelling an already absent job. Check `result` separately.

### Interpreting responses

`method` identifies the request using a fixed name derived from its type.
For instance, a successful `reconfigure` has `kind:"done"` while a denied
`reconfigure` has `kind:"refused"`. Token checks and scope entry are distinct
`authenticate` and `enter_scope` operations. Later asynchronous notifications
on an open connection use `stream`. One operation can yield multiple records
including plugin notes. No count represents a number of committed changes.

| Response kind | Summary fields |
|---|---|
| `jobs`, `history`, `cluster`, `config`, `stats`, `scopes`, `accounts`, `priorities`, `report` | Counts and names where available. `stats` includes controller times, `submitted`, `started_jobs`, `finished`, `pending` and `running`. |
| `script`, `bundle`, `token`, `note` | `has_script` for script and bundle queries. Tokens and notes carry no contents in their RPC records. |
| `estimate` | `start_ms`, partition, nodes, CPUs, `cpu_ms`, `gpu_ms` and optional `remaining_cpu_ms`, `remaining_gpu_ms`, `credits_required` and `credits_available`. |
| `finished` | Job, attempt, state, reason, `exit_code` and `signal`. A delivered completion event is a successful RPC even if the job failed. |
| `accounted` | Counts of names, associations, orphans and notes. `account_preview` and `account_commit` distinguish a preview from an actual change. |
| `service` | Deployment ID, generation, desired replicas, enabled, ready and joined counts, formation and proposal status. |
| `sweep` | `outcome` is `status` (task counters), `granted` (task, generation, sequence, remaining milliseconds), `wait` (`retry_after_ms`), `accepted` or `stale`. Worker handles are private. |
| `federation`, `dispatch` | Aggregate bound and cancelled counts, or just `cancel` and `until_ms`. The dispatch authorization is never included. |
| `artifact` | Job, attempt, bytes, rows and SHA-256 digest. No storage handle or artifact payload. |

An explicit command error takes precedence over the job's terminal state,
then a retained RPC failure, then a local diagnostic. A successful lookup
for advice leaves the original refusal available. A successful submission
supersedes a prior admission refusal. A command with zero exit status has no
terminal error even if some individual operations failed. A worker or step's
reported status takes precedence over arbitrary application text.

### Administrative operations and uncertain delivery

The leading JSON option selects protocol-4 `DetailedControl` for
`scontrol reconfigure`, `scontrol shutdown` and `sdiag --reset`. The
controller uses its usual authorization checks. An invalid token prevents
sending an order. A scoped caller or guest gets a typed rejection. An
authorized but failed reload produces `ERR_INVALID_CONFIG` and keeps the
previous settings. The RPC summary excludes raw configuration diagnostics.

The controller client may reconnect before sending a mutation, and can
repeat read-only queries. It never retries a structured administrative
order after attempting delivery, including as an older binary order on
an unrecognized peer. A lost acknowledgement produces the following
terminal record when no other records preceded it.

```json
{"schema":"purr.command/1","command":"sdiag","seq":0,"event":"result","status":1,"ok":false,"rpc_count":0,"failed_rpcs":0,"error":{"code":"ERR_OUTCOME_UNKNOWN","reason":"OUTCOME_UNKNOWN","message":"controller did not acknowledge reset_stats","remediation":[{"action":"verify_controller_state"}]}}
```

Verify the controller state or its audit records before taking another
action. Evidence of delivery may be unavailable, particularly after a
restart. Existing idempotent protocols, such as renewing the same sweep
claim after a dropped connection, retain their own recovery rules.

## Handling errors

Every error has `code`, `reason`, `message` and an array of independent
`remediation` alternatives. Branch on `code`. The original reason is retained
for callers migrating from agent mode. Optional `detail` gives more context.
Optional `limit` names the specific policy limit. A remediation can include
an `action` describing the next check to perform. These are identifiers,
never commands to execute.
Optional `options` give suggested command options. A null value there means
to omit an option. Treat suggestions as data and pass arguments individually.

```json
{"schema":"purr.command/1","command":"run","seq":1,"event":"result","status":1,"ok":false,"error":{"code":"ERR_MEM_EXCEEDED","reason":"MEMORY","message":"Memory specification can not be satisfied","remediation":[{"memory_basis":"node","suggested_mem_mib":1000}]}}
```

| Code | Meaning and useful fields |
|---|---|
| `ERR_MEM_EXCEEDED` | Impossible memory request or job killed for memory. A feasible request can include `suggested_mem_mib` and `memory_basis` of `node`, `cpu`, `gpu` or `whole_node`. |
| `ERR_BAD_CONSTRAINT` | Required or preferred feature constraint cannot be met. |
| `ERR_INVALID_PARTITION`, `ERR_PARTITION_ACCESS`, `ERR_PARTITION_UNAVAILABLE` | Look for `valid_partitions` filtered for this user and scope. |
| `ERR_BUDGET_EXHAUSTED`, `ERR_TIME_LIMIT` | Look for `suggested_time_s`. |
| `ERR_RATE_LIMITED` | Look for `retry_after_s`. |
| `ERR_JOB_EXIT` | The command ran and returned a failing status. Its own streams and the status carry the details. |
| `ERR_AUTHENTICATION`, `ERR_ACCESS_DENIED` | Check credentials or the active scope and role. A role does not override a scoped connection. |
| `ERR_ACCOUNTING` | Review the requested account changes and the controller's explanation. |
| `ERR_OUTCOME_UNKNOWN` | An administrative acknowledgement is missing. Verify state before deciding whether any further action is safe. |
| `ERR_STALE_LEASE` | Discard this task result. It can no longer commit. A worker may continue with later tasks. |
| `ERR_POOL_FAILED`, `ERR_SWEEP_FAILED` | Inspect the per-call records or sweep counters for failed and exhausted tasks. |
| `ERR_UNREACHABLE`, `ERR_VERSION`, `ERR_IO` | Contact, compatibility or I/O failure. Establish whether a request reached the controller before resubmitting. |
| `ERR_INVALID_CONFIG`, `ERR_INVALID` | Invalid configuration or command arguments. A local error without a more specific classification also uses `ERR_INVALID`. |

Other controller codes use `ERR_` followed by the stable controller reason.
An empty array means no supported remedy was computed. For eligible refusals
the protocol-4 `DetailedSubmit` request searches the partition actually
authorized and checked, up to 4,096 nodes. Ordinary unscoped submissions
continue to skip that search. A proposal concerns feasibility at the time of
the request and cannot guarantee admission after concurrent changes.
