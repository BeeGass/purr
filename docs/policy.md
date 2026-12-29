# Isolated controller policies

Use a policy to approve submissions or edits, remove possible placement
nodes, or forward small accounting records. The site installs one extra
Linux binary. The controller starts it as a resident worker, outside the
scheduler. Ordinary [program and Lua plugins](plugins.md) continue to work
without the worker. Those programs still need the site's full trust.

## Enable a policy

Build the separate [policy package](../policy/Cargo.toml) with
`cargo build --locked --release --manifest-path policy/Cargo.toml`.
Install `purr-policy` at `/usr/libexec/purr/purr-policy` or specify
`PolicyRunner=/absolute/path/to/purr-policy` on a policy line. Use a
site-owned executable and directory. The runner and the interpreter are
trusted code. Do not give submitters write access to either of them.

The following are independent examples for `purr.conf`. Install the
selected modules and start any listeners before enabling their lines.

```ini
Plugin=admission Wasm=/etc/purr/limits.wasm Hooks=submit,modify Timeout=2s
Plugin=nodes Wasm=/etc/purr/nodes.wasm Hooks=filter Timeout=3s
Plugin=quota Socket=/run/purr-site/quota.sock Hooks=submit Timeout=1s
Plugin=archive Socket=/run/purr-site/archive.sock Hooks=account Timeout=5s
```

The runner inherits no job or daemon environment from the controller.
It has a 192 MiB address space ceiling, at most 32 file descriptors, no
core dumps and `no_new_privs`. Tighter inherited limits remain in force.
The module and endpoint paths come from the site configuration. Use
absolute paths without `..`. The paths must have trusted ownership.
The helper must be able to read the module or connect to the endpoint
as the controller user or its configured service user.

Each line names exactly one module or socket. `Timeout` ranges from
one to 30 seconds, default ten. Options, node or client hooks, a
simultaneous `Program` and `OnFailure=allow` are refused for this
interface. `purr check` checks the configuration and paths as the current
user. The worker validates the actual module and socket when first used.

## Order, state and failure

1. Conventional controller plugins apply trusted rewrites in their usual
   order. The controller checks rewritten requests and charges the updated
   payload size to the next queue.
2. Isolated `submit` and `modify` validators run in configuration order.
   Approval never grants rights to the caller or changes the request.
   A missing helper, malformed decision, trap, timeout or full queue
   refuses admission. A confined edit must select exactly one live job.
   The controller rechecks the caller and projected subject before use.
3. All `filter` modules run after submission validators, including on
   `--test-only`. Each gets one bounded batch. Every result is an
   intersection with the current candidate list. A single trap or malformed
   mask rejects the whole request. An empty result also refuses admission.
4. Ordinary admission, accounting, reservation and placement rules still
   apply. Scheduling makes no IPC or module calls. Only an independent
   `account` observer can receive committed history records.

A worker has at most one open question. Up to 1,024 requests and 64 MiB
of queued payload can wait behind it. Time in that policy's queue counts
against its deadline. The first call also pays for loading and validating
the module. A configuration reload involving confined policy cancels
outstanding plugin decisions. Clients can retry under the new configuration.
A lost acknowledgement can mean that a remote action already happened.
Validators should be pure. Use an idempotent sink for side effects.

### Placement

A filter can consider at most 512 configured nodes, including unavailable
nodes. A larger or unavailable roster causes refusal. Profiles are computed
at configuration time, ordered by the stable node registry index. The
controller retains an approved subset with the submitted request. Neither
a caller nor a saved job can supply an approval for a new submission.

A candidate remains eligible only while its index and **all four** values
shown to the filter still match. Changing CPU count, configured memory,
GPU count or weight invalidates that candidate until the same profile is
restored. Reload cannot add a new candidate to an admitted request.
Reconfiguration, requeue, history recovery and ordinary job updates retain
the existing restriction. A replacement filter applies to new submissions.
Revoke or resubmit existing work separately for a new site rule. Running
allocations are never evicted by this feature.

If all permitted nodes are busy, the job waits. If no approved node
satisfies the other requirements at submission, normal feasibility checks
can reject the request. Required nodes, excluded hosts, features, partitions,
capacity, topology and reservations continue to restrict placement.
An index identifies a configured node. A physical replacement with exactly
the same projected profile is indistinguishable through this interface.

## Numeric interface

A Wasm binary exports `purr_policy_v1` with 32 **i64** parameters and one
**i32** result. Only `1` approves and `0` declines. Any other result or
signature causes a worker failure. Each call uses a fresh instance, so
module memory and globals cannot carry over between users or candidates.

For example, this WebAssembly text admits at most four explicitly requested
CPUs per task. Zero in this field means the job left it unspecified.
Use a WebAssembly toolchain to assemble it into a binary module before use.

```wat
(module
  (func (export "purr_policy_v1")
    (param i64 i64 i64 i64 i64 i64 i64 i64
           i64 i64 i64 i64 i64 i64 i64 i64
           i64 i64 i64 i64 i64 i64 i64 i64
           i64 i64 i64 i64 i64 i64 i64 i64)
    (result i32)
    local.get 10
    i64.const 4
    i64.le_u))
```

The fixed order below also defines the `policy_v1` integer array in local
RPC. Unspecified counts are zero. Large unsigned resource counters saturate
at the largest signed 64-bit value. No names, credentials, file paths, labels,
script, argument strings or environment values are included.

| Index | Value |
| --- | --- |
| 0 | 1 for submit, 2 for modify, 3 for account, 4 for filter |
| 1–2 | Owner UID and requesting UID. Accounting uses the owner for both. |
| 3 | 1 for batch, 2 for run, 3 for allocation |
| 4–5 | Job ID and attempt, zero before submission |
| 6 | Test-only submission, one if true |
| 7–10 | Requested minimum nodes, maximum nodes, tasks, CPUs per task |
| 11–12 | Memory mode and MiB. Mode is 0 unspecified, 1 per node, 2 per CPU, 3 per GPU or 4 whole node. |
| 13–15 | GPU counts per job, per node, per task, summed across models |
| 16–17 | Exclusive flag and limit in milliseconds. An unset limit at submission is −1. |
| 18–20 | Total declared watts, storage MiB/s and network Mbit/s |
| 21 | Number of indices in the submitted array ranges before deduplication, one for a single job |
| 22 | Requested partition registry index plus one. Zero means default, −1 unknown and −2 several. |
| 23 | Update mask. Add the bits for time limit (1), partition (2), priority or nice (4), account or QOS (8), reservation, licence or switches (16), begin, deadline or dependency (32), requeue or throttle (64), other (128). |
| 24–25 | Accounting exit code and signal |
| 26–28 | Accounting CPU microseconds, GPU microseconds and maximum RSS in KiB |
| 29–30 | Allocated CPUs and nodes if known |
| 31 | One for a completed attempt in accounting, zero otherwise |

A modification projects the requested new limit and partition when supplied.
For the other changes it gives the class, so policies needing the actual
values should decline those classes or use trusted programs. These are request
fields. Zero does not imply a zero effective grant after defaults.

For a filter, indices 6, 17, 22 and 23 are zero. Indices 24–28 are replaced
by the stable zero-based node index, hardware threads, MiB of configured
memory, configured GPU device count and weight. The last three words are
zero. The controller sends the base words and candidate tuples in one
batch of at most 64 KiB to the worker. The worker runs the module on each
candidate and replies with exactly one bit per candidate in the same order.

The separate worker pins the [Wasmi interpreter](https://docs.rs/wasmi/latest/wasmi/)
with validation and extra checks. Binary modules are limited to 512 KiB.
All imports are forbidden, including WASI. A module has no host functions
for environment, file, clock, credential or network access. The runner itself
has the OS rights of its account. This boundary relies on the interpreter
and host being trustworthy. There is no separate OS jail for the runner.

Each instance, including any start function, gets 100,000 fuel units,
one memory of at most 1 MiB, one table of at most 256 entries, a 256 KiB
value stack and recursion depth 64. Float instructions and memory64 are
disabled. The wall-clock timeout applies to the whole question, including
all candidate instances.

## Local RPC

Use a separate local Unix stream server for external checks or accounting.
It runs under site management with whatever access the site gives it. Only
the named endpoint receives the numeric projection. The runner checks the
socket path, file type and owner, then verifies Linux peer credentials
before sending the request. The socket owner must be root or the worker's
effective UID and must match the server UID. Use a private parent directory
and a socket mode such as 0600. Symlinks and group- or world-writable
sockets are rejected.

Each connection carries a single compact JSON line of at most 1,024 bytes,
followed by end of input. A validator can use this example with
`purr plugin test NAME --config FILE` on a private configuration.

```json
{"purr":1,"hook":"submit","policy_v1":[1,1000,1000,1,0,0,0,1,0,2,4,1,1024,0,0,0,0,60000,0,0,0,1,0,0,0,0,0,0,0,0,0,0]}
```

Write exactly `1` or `0` and one newline, then close the response.
Extra bytes, missing newline and silence fail the decision. Socket reads
and writes also have a five-second timeout.

Use a dedicated `Hooks=account` socket per listener. Acknowledgement is
best effort. Full queues, worker loss, restarts or a negative acknowledgement
can lose observer records. The durable accounting history remains authoritative.
Deduplicate by cluster, job ID and attempt, with a separate endpoint or
external cluster identity for each cluster. A sink never changes the job
outcome and cannot prevent resource release.

## Checking the boundary

Run the helper tests and the [disposable VM checks](../tests/vm/run-policy.sh)
with the workspace toolchain. The VM image needs a systemd user bus, including
`dbus-user-session`, and the host needs KVM. The VM tests start private
controllers and compute nodes and bind local fixture sockets only.

```sh
cargo test --locked --manifest-path policy/Cargo.toml
bash tests/vm/run-policy.sh
```

The [Lean model](../proof/PurrProofs/Policy.lean) covers charge arithmetic,
decision words and candidate intersection. The bounded TLA+ models cover
[decision ordering](../proof/tla/Policy.tla) and
[placement after recovery](../proof/tla/Candidates.tla). The interpreter,
Unix credential check and actual daemons are exercised separately.
