# One batch queue across several sites

For a user whose jobs can run in more than one cluster, a federation provides
one list and a permanent identifier for each submission. The home controller
stores one choice of destination. That destination stores the receipt with
the job. Retrying after a lost reply asks the same site about the same job.
Ordinary local submissions and `-M` remain independent.

## Submit and follow

From a member cluster with a login on every site, try

```console
$ purr federation sites
$ purr federation submit --key run-42 --dataset model --fabric fast -- -t 10 ./train.sh
{"id":"lab/alice/run-42","site":"beta","job":17,"state":"PENDING","dataset":"model","fabric":"fast","staged":false}
$ purr federation show run-42
$ purr federation queue
$ purr federation cancel run-42
```

The part after `--` is an independent, non-requeueable `sbatch` request.
Use a batch file or `--wrap`. Arrays, dependencies, `--wait`, `--test-only`,
`--clusters`, a second submission key, scopes and yield are excluded. Run the
command from an unconfined Unix login. The client refuses `SLURM_JWT` and
sets `--export=NIL` by default. Export individual variables deliberately.
Ensure the working directory, output paths and any software used by the job
exist on the selected site.

Names, keys and tags use 1 to 64 ASCII letters, digits, dots, underscores or
hyphens. A key belongs to its authenticated login. Local numeric IDs may differ
between clusters. Each controller remembers the UID at first use and rejects
a later mismatch. Changing the request, including its script, environment,
staged bytes or working directory, requires a new key. Keep absolute times
and a stable environment for retries. A new key can run new work.

`queue` and `show` print one JSON object per key, including a site-local job
number once it is known. Use that number with the site for ordinary queries,
for instance `squeue -M beta -j 17`. A local job number alone is ambiguous.

## Placement and data

Advertise warm datasets and fabrics using node features, for example
`Feature=data_model,fabric_fast`. Keep them accurate as datasets move.
Only `data_` and `fabric_` features are advertised for locality. Treat those
tag names and aggregate counts as visible to federation users.

### Reading the local directory

`purr federation sites` reads one controller's current view without contacting
each listed site. It emits one JSON object per member. A sample might read

```json
{"site":"beta","home":false,"reachable":true,"fresh":true,"observed_ms":1735689600000,"age_ms":380,"remaining_ms":5620,"partial":false,"queued":3,"capacity":[{"cpus":32,"memory_mib":131072,"gpus":4,"datasets":["model"],"fabrics":["fast"],"nodes":8,"online":7,"idle":5}]}
```

* `reachable` describes the last completed summary exchange. It is null
  before the first poll. A failed poll can leave a fresh observation visible
  for diagnosis. Placement treats these observations as unknown.
* `fresh` is false when no usable observation exists. The timestamp, age,
  remaining validity, queue and capacity fields are then absent. An age of
  6,000 ms has expired. The age includes transit time and uses a local
  monotonic floor so a clock rollback cannot renew an observation. A source
  more than one second ahead is rejected.
* `queued` counts scheduler entries. A job eligible in several partitions
  can contribute more than one. Each capacity row groups nodes with the
  same CPU thread count, MiB, configured GPU count and locality tags.
  `online` counts connected in-service nodes. `idle` excludes nodes with
  assigned jobs. These numbers cannot establish that a partition, account,
  reservation, GPU model or policy will allow a specific request.
* A controller reports at most 32 profiles, 16,384 node slots and six tags
  of each type per profile. `partial:true` warns of missing detail.

Each configured controller polls its direct peers every two seconds through
the existing peer tunnels, independently of submissions. The scheduler
does no blocking network I/O for these polls. There is one outstanding
challenge per peer, up to 15, with a 900 ms deadline and a 32 KiB response
body limit. A controller shares only its own summary. Relays cannot renew
stale information. The exchange uses separate authentication domains for
challenges, replies and dispatch grants. A challenge binds the roster,
source, destination, time and a random nonce. Its signed reply is accepted
only for the matching active pull. This role closes after one response and
never becomes a client connection.

The cache is volatile. Restart or successful local reconfiguration drops
old samples and pending challenges, and rebuilds local profiles. A remote
reconfiguration becomes visible after the next successful exchange.
The directory requires an unconfined federation login. It carries no node
names, user names, scripts, environments, file paths, credentials or grants.

### Choosing a site

For a new key, the client first contacts the home. It then asks reachable
members in parallel for strict start estimates using the required constraints
and a placeholder script. The probe omits the real script, arguments, submit
line, labels, comment, I/O paths, staging data and exported environment. Job
metadata such as working directory, job name, account and resource requirements
remains visible to probed sites. A policy needing omitted metadata can reject
an estimate or the eventual job.

Every member with a local endpoint is eligible to answer, including one with
no hint or a previous negative hint. Each round waits up to 1.5 seconds and
collects competing replies for at most another 200 ms within that deadline
after the first strict offer. The client prioritizes the earliest estimated
start **second**. Within that second it favors fresh matching profiles with
lower pressure, then unknown profiles, then apparent mismatches. Pressure is
1,000 times the sum of queue entries and occupied matching nodes divided by
matching online nodes, rounded down. Exact start time and site name resolve
remaining ties. Estimates from late or unavailable members can be missed.

Neither the cache nor an estimate reserves anything. Only a strict offer
can lead to a new pin. The destination still verifies its permit, payload,
locality constraints and local admission policy before accepting the job.
Previously pinned keys bypass placement even when another member looks
idle or gains a new dataset. Only the original destination can execute them.

To fall back to a site without a warm copy, give one small input explicitly.

```sh
purr federation submit --key convert-7 --dataset sample --stage sample.bin -- \
    -t 5 --wrap='cat "${PURR_STAGED_INPUT:-/datasets/sample}" > converted.bin'
```

When no warm site offers a start, the second probe drops only the dataset
requirement. Fabric and user constraints remain. On this path the client
embeds the regular file in the authenticated batch script sent to the
selected controller. It accepts up to 512 KiB of data and 768 KiB including
the original script. The controller stores all bytes before admission.
The first process on the node uses a private directory in `/tmp`, verifies
the input with `/usr/bin/sha256sum` and sets `PURR_STAGED_INPUT` before
invoking the original script. Materialization uses job time and needs a
Linux node with coreutils and an executable `/tmp`. Normal exit removes the
private copy. A forced kill can leave files for site cleanup. The input
remains in the saved batch script under normal retention, so avoid secrets.
There is no transfer for a warm offer. A program should use its resident
path when the variable is absent.

## Recovery

| What you see | What to do |
|---|---|
| A peer cannot be reached during discovery | A new key can use another member with a strict offer. If none responds in time, retry the same key. |
| The home cannot be reached | No new binding or grant can be made. Wait for the same authority to return. |
| `PINNED` or a lost reply | Submit the identical request with the same key. An existing choice survives a lost connection and a restart. A rejected job can remain pinned. |
| `UNREACHABLE` | Keep the key. Another destination cannot take over. A successful job may already be running or finished. |
| `CANCEL_UNCONFIRMED` | Repeat `cancel KEY` until the receiving site acknowledges. The home refuses new grants, but an issued grant may still arrive before the receiving site records the fence. |
| `CANCELLED` or another final job state | The retained receipt prevents resubmission. A cancellation never undoes an already completed job. |

Both list commands return nonzero when a destination cannot confirm its
state. A cancellation of running work follows ordinary local termination
and cleanup. Acknowledging the fence prevents a later acceptance. It cannot
promise that an already started process has exited. Reconciliation is
client driven. A partition can block progress indefinitely.

## Operate the queue

First connect the sites as [mutual peers](installation.md#several-clusters).
Use a separate dispatch key made once with `purr keygen` and copied securely
**only to the controllers**. Use a private regular file with mode `0600` owned
by the controller account. Keep this key distinct from every peer, cluster
and token key. In `purr.conf` at `alpha` use

```text
PeerCluster=beta Controller=beta.example.org:6817 KeyFile=/etc/purr/peers/lab.key
Federation=lab Home=alpha Sites=alpha,beta KeyFile=/etc/purr/dispatch.key
```

At `beta` use

```text
PeerCluster=alpha Controller=alpha.example.org:6817 KeyFile=/etc/purr/peers/lab.key
Federation=lab Home=alpha Sites=alpha,beta KeyFile=/etc/purr/dispatch.key
```

Configure 2 to 16 member clusters, each with a controller address for every
other participant. Match `ClusterName`, roster and authority, use matching
software versions, synchronize clocks and restart the daemons. All sites
must trust each other's administrators. A peer key allows assertions about
login names and any holder of the dispatch key can authenticate a grant.
Network peers cannot act as operators. Use ordinary user IDs from 1000 up.

The home records the binding before issuing a five-minute, operation-specific
permit. Its authenticator covers the named federation, home, destination,
login, key, dataset, fabric, staging choice, request digest and expiry.
The receiving controller verifies and removes the authenticator before local
admission. A single journaled submission installs the execution receipt.
Only this site admits and accounts for the job. There is no cross-site
transfer of credits. Failed delivery can leave a binding with zero runs.

Controllers retain bindings and final receipts beyond normal job purging.
They refuse new keys at 4,096 per login or 65,536 per log. Existing keys
remain usable. The home is a single authority with no automatic failover.
Preserve both logs, including their snapshots. Running two authorities,
forgetting a receipt or restoring an older log independently can destroy
the one-admission guarantee. Drain and reconcile before coordinated offline
migration or key rotation. An incompatible live reload or conflicting
saved identity at startup is refused. Without `Federation` on a fresh
cluster there is no federated queue.
