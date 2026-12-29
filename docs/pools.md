# Warm workers for short requests

`purr pool` keeps a fixed set of scheduled jobs ready on a partition. Start the
client **outside an allocation**. Supply one UTF-8 request per line on standard
input. The response is one JSON object per line. All workers use the same
user, account, scope, program and resource request. The input pipe belongs
to the process that starts the pool. There is no shared server or network port.

## A disposable job per request

On a site with [private temporary storage](configuration.md#private-temporary-storage),
a privileged node daemon and a job cgroup, run a normal command in each sandbox.

```sh
printf 'first\nsecond\n' | purr pool --sandbox --slots 2 --partition main \
    --cpus 1 --mem 256M --time 5m -- sh -c 'read -r value && echo "checked $value"'
```

The pool prepares the jobs, cgroups, temporary filesystems and writable views of
the working directory before announcing readiness. A small adapter starts the
command only after its request arrives. Each program receives a line on standard
input and `PURR_POOL_REQUEST` in its environment. The next request gets a new job
and a fresh view. The worker job must end before its result is released.
The pool replenishes spent slots while it is open.

A sandbox requires a private `/tmp` and `/dev/shm`, plus a working-directory
overlay. A site can also make `/var/tmp` private. The node refuses setup if
required isolation is unavailable. Commands still run as their normal user.
Absolute paths outside those mounts, access to user credentials and network
permissions are unchanged. Use a stronger isolation boundary for hostile code.

For disposable GPU jobs, sites can opt into [whole-device clearance](gpu-scrub.md)
on a dedicated partition. An independent site program checks the
full device and surviving host mappings before releasing a node. A failed
cleanup withholds the result and prevents reassignment.

## Fresh protected workers

Use a [tenant partition](tenant-isolation.md) when input requires an
isolated root, fresh temporary identity and an explicit network policy.
Install the matching Purr executable, command and their runtime libraries
in the trusted tenant image. Every job gets its own /work and /tmp.

```sh
printf 'first\nsecond\n' | purr pool --tenant lab --partition sandbox \
    --slots 1 --time 1m --mem 128M -- /bin/check
```

The client uses `--export=NIL`, verifies both the required and assigned
policy, and sends a request only after validating the worker's allocation.
The worker checks its effective tenant UID and workload identity. No backend
reuse, GPU grant or user-provided overlay is available in this CPU mode.
A crash retires the allocation without replaying the request. The
[two-user trial](../tests/vm/tenant-fabric.sh) checks identity changes,
empty private filesystems and reuse after a killed worker.

## Reusing an initialized application

For a **trusted** application that implements the protocol below, use
`--backend`. It can load an immutable model once and reuse that model
within its own job. This example uses the [CPU reference worker](../crates/purr/examples/pool_score.rs).

```sh
cargo build --release -p purr --example pool_score
printf 'abcd\nA\n' | purr pool --backend --reuse 50 --slots 1 \
    --time 10m -- "${CARGO_TARGET_DIR:-target}/release/examples/pool_score"
```

If the Cargo target directory is unset, use `target/release/examples/pool_score`
under the workspace root. The example computes a weighted byte sum over a
fixed-size buffer. It returns `990` and `65` for these requests.

For a GPU application, provide `--gpus 1` and the appropriate partition. Each
slot holds its own scheduled GPU allocation while it is warm. The
[CUDA reference worker](../tests/gpu/pool-score.cu) initializes a context,
uploads immutable weights and runs the kernel before announcing readiness.
It clears the full input allocation and accumulator, synchronizes and reads
both allocations back before acknowledging each reset. Build it with the
CUDA toolkit on a compatible machine. The current checks compile this example.
A physical device run and device-specific memory isolation remain unverified.

`--reuse` bounds the number of calls per process, from 1 to 100,000. The default
is one. A value above one requires a trusted backend and excludes `--sandbox`.
Never multiplex different tenants or mutually distrusting inputs within a
reusable backend. No process is handed from one user, scope or account to
another. The controller checks still apply on every call.

## The wire protocol

All headers use ASCII, one space between fields and a final LF. The body of a
frame follows its header immediately, has exactly the stated number of bytes
and has no trailing delimiter. Flush after each message. Leave standard error
for diagnostics. The pool passes each input line without its final LF, up to
256 KiB, and accepts up to 1 MiB of UTF-8 output per call.

| Direction | Header or action |
|---|---|
| Backend to client | `READY 1` once, after initialization and warm-up |
| Client to backend | `CALL id length` followed by the request |
| Backend to client | `RESULT id code length` followed by the output. The exit code is 0–255 |
| Client to backend | `RESET id challenge` if a successful worker is eligible for reuse. The challenge is a fresh 32-digit hexadecimal value |
| Backend to client | `CLEAN id challenge` only after resetting and verifying all request-specific state |
| Client to backend | EOF instead of another frame when the job is being retired. Clear remaining state and exit successfully |

The manager checks the worker's job ID, attempt, active state, user, account,
scope and launch identity against the controller. It withholds the result
during reset. A stale reply, missing reset, timeout, malformed frame, failed
startup or process death retires that job. The client never automatically
replays a failed request. A nonzero application result retires the slot as well.
A background process may have performed external writes before failing.

A reset response proves that the selected backend acknowledged this particular
request. It does not establish that an arbitrary application, driver or device
erased every byte. Backend authors must verify their own mutable state.
The disposable mode relies on process, mount and cgroup teardown between jobs.

## Limits and results

- `--slots N` starts 1 to 64 jobs, default one. Reserve capacity for all of them.
  Slots are charged like ordinary jobs, including while idle.
- `--partition`, `--account`, `--qos`, `--cpus`, `--mem`, `--gpus` and `--time`
  apply per slot. Time must be finite and defaults to 10 minutes.
- `--startup SECONDS` defaults to 60 and includes allocation and warm-up.
  `--timeout SECONDS` defaults to 30 for a call and its reset or cleanup.
- The client emits `{"event":"ready",...}` once the initial workers are ready.
  It numbers requests from one. Each `result` includes `id`, `slot`,
  `slot_kind` (`"cold"`, `"warm"`, or `"replacement"`), `job`, `code`, `data`,
  `elapsed_us`, and per-phase timings (`launch_us`, `call_us`, `reset_us`,
  `shutdown_us`). A `failed` event carries the same timing and `slot_kind`
  fields plus an `error` and omits the unconfirmed data. If launching an idle
  replacement fails, the client logs to stderr, increments its failure counter,
  and emits `{"event":"replacement_failed","slot":...,"slot_kind":"replacement","launch_us":...,"replacement_failures":...,"error":...}`
  instead of silently swallowing the error. Responses may arrive out of order.
  The client's exit code is nonzero if any request failed.
- Request payloads, response/output buffers, protocol headers, handshake
  tokens, and wire receive buffers are zeroized (`fill(0)` + `black_box` +
  `SeqCst` fence) on drop/retirement in the client, slot, wire, and worker
  adapter. Note that in-process zeroization does not guarantee physical RAM
  erasure against cold-boot attacks, DMA, rowhammer, swap/zswap, or kernel
  copies, nor does the opt-in tmpfs scratch wipe helper (`Temporary::wipe_dir`).

## Verification and timing

The [Lean model](../proof/PurrProofs/WarmPool.lean) checks the owner and reset
fence, terminal quarantine and ownership over arbitrary transition lists.
A Rust comparison exercises all 256 combinations of matching and mismatching
fields. The [TLA+ model](../proof/tla/WarmPool.tla) explores two tenants and two
worker generations and includes four negative controls. Neither model
establishes that an external program performed the scrub it reports.

The [cluster tests](../crates/purr/tests/cluster/pool.rs) compare twelve
requests to a shell echo backend on one isolated node. Starting a fresh pool,
running one request and waiting for teardown had a median of **14.550 ms**.
Sending the same request to an already warm process and verifying its reset had
a median of **0.182 ms**. The warm figure excludes initial pool preparation.
These are local CPU round trips, with no GPU or physical network in the path.
The [disposable VM tests](../tests/vm/pool.sh) exercise two real user IDs,
forced worker death, process cleanup and private mounts.
