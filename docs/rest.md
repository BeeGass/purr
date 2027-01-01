# The REST interface

Run `purr rest` or its `slurmrestd` link on Linux to submit jobs, query the controller
and follow events. Responses use JSON or YAML. The event stream uses server-sent events.
For a local Unix socket, start the service like this.

```bash
slurmrestd unix:/run/purr/rest.sock
```

`purr links` installs the name `slurmrestd` beside the other commands. Without an address it
serves what comes in on standard input, for inetd or a systemd socket unit with `Accept=yes`. The
directory of a socket has to be the server's or root's, and not writable by everyone.

On the controller's host, run two services: one for local users on a Unix socket, and one for
tokens on TCP, run by a user who has no other rights.

```ini
# /etc/systemd/system/purr-rest.service: local users, known by the kernel
[Service]
ExecStart=/usr/local/bin/slurmrestd -a rest_auth/local unix:/run/purr-rest/rest.sock
RuntimeDirectory=purr-rest
Restart=always

[Install]
WantedBy=multi-user.target

# /etc/systemd/system/purr-rest-tokens.service: whoever shows a token
[Service]
ExecStart=/usr/local/bin/slurmrestd -a rest_auth/jwt 127.0.0.1:6820
# A user made for it, without rights; SlurmUser where the controller does not run as root.
User=slurmrest
Restart=always

[Install]
WantedBy=multi-user.target
```

## Who is asking

- **Over a Unix socket** the kernel says who is at the other end, and no token is needed. The
  controller takes the server's word for it only if the server runs as root or as the
  controller's user, on the controller's host: such a server serves every local user as
  themselves. Any other serves only its own user that way, and on a node or login host only who
  shows a token. A server that serves others can speak for anybody, so keep it off the network.
- **With a token** (`AuthAltTypes=auth/jwt`), over TCP or a socket: in `X-SLURM-USER-TOKEN`, with
  `X-SLURM-USER-NAME` if an operator's token speaks for somebody else, or as
  `Authorization: Bearer`. `scontrol token` makes one. A request that says who it is from twice,
  or with a field that is empty, is refused.

Use `-a rest_auth/jwt` on a Unix socket behind a proxy. Otherwise the kernel
identifies the proxy itself as the caller. [Access](design/access.md) describes
who can speak for another user and which requests a narrow token may make.

## HTTPS and client certificates

Use an explicit `https://` address for native TLS 1.3. A bare `host:port` or
`http://` address still serves plaintext, even when the process also serves HTTPS.
Keep plaintext listeners local or behind a TLS proxy.

For example, with JWT authentication configured on the controller, start a listener
with a PEM server certificate chain and its private key. The optional
`--tls-client-ca` makes a client certificate mandatory on the HTTPS listener.
Here the server certificate covers `localhost`.

```sh
purr rest -a rest_auth/jwt \
  --tls-cert=server.pem --tls-key=server.key --tls-client-ca=clients-ca.pem \
  https://127.0.0.1:8443
```

From a second terminal, use the CA that issued the server certificate and a client
certificate signed by a CA in `clients-ca.pem`. The controller still needs a user
token for the request. This example asks for YAML.

```sh
export "$(scontrol token lifespan=600)"
curl --fail --tlsv1.3 --cacert server-ca.pem --cert client.pem --key client.key \
  -H "X-SLURM-USER-TOKEN: $SLURM_JWT" -H 'Accept: application/x-yaml' \
  https://localhost:8443/slurm/v0.0.44/ping
```

JSON is the default. For ordinary REST documents, `?format=yaml` or `?format=json`
overrides `Accept`. Use `Content-Type: application/x-yaml` to send a YAML request.
The [YAML parser](../crates/cli/src/rest/yaml.rs) accepts a bounded subset of block
YAML and JSON. The [interoperability test](../crates/purr/tests/rest_enterprise_tls_yaml.rs)
covers mutual TLS with curl, content negotiation and accounting changes.

## Clients

Install the [Python wheel](installation.md#get-it) to use the standard-library
[`PurrClient`](../sdk/python/purr_client.py) over a Unix socket, HTTP or HTTPS.
This example uses the local service from the unit above.

```python
from purr_client import PurrClient

with PurrClient(unix_socket="/run/purr-rest/rest.sock") as client:
    for job in client.list_jobs():
        print(job.job_id, job.name, job.states)
```

For HTTPS, pass a base URL, `jwt_token` and optionally `ca_file` to validate the
server. Use a client such as curl for listeners that require a client certificate.
Rust's [`purr_net::retry::sdk::ClusterClient`](../crates/net/src/retry/sdk.rs)
uses the controller's native Unix socket protocol. It connects to a different
socket from the REST service.

## Examples

On a one-node cluster with `AuthAltTypes=auth/jwt` and `slurmrestd unix:/run/purr-rest/rest.sock
127.0.0.1:6820`, with `jq` to shorten the answers:

```console
$ R=/run/purr-rest/rest.sock
$ curl -s --unix-socket $R http://localhost/slurm/v0.0.44/ping | jq -c .pings
[{"hostname":"n1","pinged":"UP","responding":true,"latency":241,"mode":"primary","primary":true}]

$ export $(scontrol token lifespan=600)
$ curl -s -H "X-SLURM-USER-TOKEN: $SLURM_JWT" http://127.0.0.1:6820/slurm/v0.0.44/ping | jq -c .meta.client
{"source":"127.0.0.1:56232","user":"alice","group":"alice"}

$ curl -s -o /dev/null -w '%{http_code}\n' http://127.0.0.1:6820/slurm/v0.0.44/ping
401
```

Submit a job, look at it, and at its output:

```console
$ curl -s --unix-socket $R http://localhost/slurm/v0.0.44/job/submit -d '{
    "script": "#!/bin/sh\necho \"hello from $SLURM_JOB_NAME on $(hostname)\"\n",
    "job": {"name": "hello", "time_limit": 5, "environment": ["PATH=/usr/bin:/bin"],
            "current_working_directory": "/srv/users/alice"}}' | jq -c '{job_id, step_id, errors}'
{"job_id":1,"step_id":"batch","errors":[]}
$ curl -s --unix-socket $R http://localhost/slurm/v0.0.44/job/1 \
    | jq -c '.jobs[0] | {job_id, name, job_state, exit_code: .exit_code.return_code.number}'
{"job_id":1,"name":"hello","job_state":["COMPLETED"],"exit_code":0}
$ cat /srv/users/alice/slurm-1.out
hello from hello on n1
$ curl -s --unix-socket $R "http://localhost/slurmdb/v0.0.44/jobs?job_name=hello" \
    | jq -c '.jobs[] | {job_id, state: .state.current, elapsed: .time.elapsed}'
{"job_id":1,"state":["COMPLETED"],"elapsed":0}
```

Change a held job and release it, then cancel it:

```console
$ curl -s --unix-socket $R http://localhost/slurm/v0.0.44/job/submit -d '{
    "script": "#!/bin/sh\nsleep 300\n",
    "job": {"name": "nap", "hold": true, "environment": ["PATH=/usr/bin:/bin"],
            "current_working_directory": "/srv/users/alice"}}' | jq .job_id
2
$ curl -s --unix-socket $R http://localhost/slurm/v0.0.44/job/2 \
    -d '{"time_limit": 30, "hold": false}' | jq -c .results
[{"job_id":2,"step_id":"","error":"","error_code":0,"why":""}]
$ curl -s --unix-socket $R -X DELETE http://localhost/slurm/v0.0.44/job/2 | jq -c '{status, errors}'
{"status":[],"errors":[]}
$ curl -s --unix-socket $R -X DELETE http://localhost/slurm/v0.0.44/job/99 | jq -r '.errors[0].error'
Invalid job id specified
```

If the cluster has no licence named `x`, the controller refuses the request.

```console
$ curl -s --unix-socket $R http://localhost/slurm/v0.0.44/job/submit -d '{
    "script": "#!/bin/sh\n", "job": {"licenses": "x:1", "environment": ["PATH=/bin"],
    "current_working_directory": "/srv/users/alice"}}' | jq -r '.errors[0].description'
there is no license "x"
```

Follow what happens (`-N` keeps curl from waiting for more; end it with Ctrl-C):

```console
$ curl -sN --unix-socket $R "http://localhost/events?since=0&jobs=1"
id: 5
event: submitted
data: {"position":5,"time":1798327857.448,"event":"submitted","job_id":1,"name":"hello","user_name":"alice","restart_cnt":0}

id: 6
event: started
data: {"position":6,"time":1798327857.448,"event":"started","job_id":1,"name":"hello","user_name":"alice","restart_cnt":0,"partition":"main","nodes":"n1","cpus":1}

id: 8
event: finished
data: {"position":8,"time":1798327857.477,"event":"finished","job_id":1,"name":"hello","user_name":"alice","restart_cnt":0,"job_state":"COMPLETED","reason":"None","exit_code":0,"signal":0}

id: 15

```

A [narrow token](design/access.md#narrow-tokens) sees and touches only its scope:

```console
$ purr agent start demo >/dev/null
$ export $(scontrol token scope=demo lifespan=600)
$ curl -s -H "Authorization: Bearer $SLURM_JWT" http://127.0.0.1:6820/slurm/v0.0.44/job/submit -d '{
    "script": "#!/bin/sh\nsleep 60\n", "job": {"name": "mine", "environment": ["PATH=/usr/bin:/bin"],
    "current_working_directory": "/srv/users/alice"}}' | jq .job_id
3
$ env -u SLURM_JWT sbatch -J other -o /dev/null --wrap 'sleep 60'
Submitted batch job 4
$ curl -s -H "Authorization: Bearer $SLURM_JWT" http://127.0.0.1:6820/slurm/v0.0.44/jobs | jq -c '[.jobs[].name]'
["mine"]
$ curl -s -H "Authorization: Bearer $SLURM_JWT" -X DELETE http://127.0.0.1:6820/slurm/v0.0.44/job/4 \
    | jq -r '.errors[0].description'
Access/permission denied
```

`slurmrestd --generate-openapi-spec > openapi.json` writes the description without a cluster,
for a client generator.

## Paths

The [router](../crates/cli/src/rest/route.rs) accepts `v0.0.40` through `v0.0.46`
on both `/slurm/` and `/slurmdb/`. All use the `v0.0.44` document layout. The
following paths are relative to `/slurm/v0.0.44/`.

| Method | Path | What |
|---|---|---|
| GET | `ping`, `diag` | |
| GET, POST | `reconfigure` | Read the configuration again |
| GET | `licenses` | Cluster totals, use, free and reserved counts from `scontrol show licenses --json` |
| GET | `shares` | The fair-share tree of `sshare`, filtered by `accounts` and `users` |
| GET | `topology` | Network topology switches or blocks from `scontrol show topology --json` |
| GET | `jobs`, `job/{job_id}` | The job objects of `scontrol show job --json` |
| POST | `job/submit` | Submit a batch job |
| POST | `job/{job_id}` | Change a job: `hold`, `time_limit` (including relative `+`/`-` adjustments), `priority`, `nice`, `name`, `account`, `qos`, `comment`, `partition`, `reservation`, `begin_time`, `dependency`, `requeue`, `licenses`, `deadline`, `switches`, `array_task_throttle`, `core_specification`, `thread_specification` |
| DELETE | `job/{job_id}` | Cancel it; `signal=` and `flags=BATCH_JOB` or `FULL_JOB` send a signal |
| DELETE | `jobs` | Cancel or signal the jobs that a `kill_jobs_msg` picks |
| GET | `nodes`, `node/{node_name}` | |
| POST | `nodes`, `node/{node_name}` | `state` (`DRAIN`, `DOWN`, `RESUME`, `UNDRAIN`) and `reason` |
| GET | `partitions`, `partition/{partition_name}` | `flags=ALL` shows hidden ones too |
| POST | `partition/{partition_name}` | Change a partition's `state` (`UP`, `DOWN`, `DRAIN`, `INACTIVE`); wildcards are rejected |
| GET | `reservations`, `reservation/{reservation_name}` | |
| POST | `reservation`, `reservations` | Create or change one reservation or a list. Fields include `accounts`, `core_count` and `licenses`. The command parser rejects `burst_buffer`, `max_start_delay` and `tres`. |
| DELETE | `reservation/{reservation_name}` | Delete a named reservation. |

Below `/slurmdb/v0.0.44/`: `GET jobs` with `users`, `start_time`, `end_time`, `state`,
`partition`, `job_name`, `account`, `node`, `groups`, `qos`, `step` and `show_duplicates`, and
`GET job/{job_id}`. The window is that of `sacct`: since midnight, unless said otherwise.

Besides: `GET /openapi/v3` describes all of it, `GET /healthz`, `/livez` and `/readyz` need
nobody's leave, and `GET /events` is the stream below.

### Accounting

The following queries under `/slurmdb/v0.0.44/` read the controller's current
records. The names follow the
[Slurm REST API](https://slurm.schedmd.com/rest_api.html).

| GET | Filters |
|---|---|
| `accounts`, `account/{account_name}` | `name`, `account`, `description`, `organization` |
| `associations`, `association` | `account`, `cluster`, `user`, `partition`, `id`, `qos`, `default_qos`, `parent_account` |
| `clusters`, `cluster/{cluster_name}` | `name`, `cluster` |
| `users`, `user/{user_name}` | `name`, `user`, `default_account`, `admin_level` |
| `qos`, `qos/{qos}` | `name`, `id`, `description`, `preempt_mode` |
| `tres` | `name`, `type`, `id` |
| `config` | *(none)* |

Use commas for alternatives within one filter. Different filters must all match.
`with_assocs=true` includes visible associations in account, cluster and user records.
`with_coords=true` lists direct coordinators on managed accounts, and coordinated accounts
on visible user records.
`WithAssociations` and `WithCoordinators` also work. A bad filter or an ambiguous
`association` gets 400. A single record that is missing or hidden gets 404.

Operators can also change these records through [accounting requests](../crates/cli/src/rest/accounting.rs).
Use the same `/slurmdb/v0.0.44/` prefix. A request with several entries can commit
earlier entries before a later entry fails. Check the current records before retrying.

| POST | DELETE |
|---|---|
| `accounts` | `account/{account_name}` |
| `users` | `user/{user_name}` |
| `qos` | `qos/{qos}` |
| `associations` | `association` or `associations` with an account or user selector |

The `wckeys` catalog returns an empty list. Its operator write routes return 501.
To inspect job usage by workload key, use `sacct --format=JobID,WCKey` or
`sreport job SizesByWckey`.

For example, to list one account with its associations and inspect its shares, run

```bash
curl -s --unix-socket "$R" 'http://localhost/slurmdb/v0.0.44/account/lab?with_assocs=true' \
    | jq '.accounts[].associations'
curl -s --unix-socket "$R" 'http://localhost/slurm/v0.0.44/shares?accounts=lab&users=alice' \
    | jq '.shares.shares[] | {name, usage, fairshare}'
```

Users see their accounts, their own user record, their own and the account-level
associations, and the QOS available to them. Coordinators also see the accounts they
manage, the users and associations below them, and the QOS available there. Operators
see all records. `clusters` and `config` expose this controller's single cluster record
and TRES names/IDs; `config` returns the visibility-filtered snapshot of `clusters`,
`tres`, `accounts`, `users`, `qos` and `associations`.
The fair-share calculation uses the whole tree before filtering. `total_shares` sums
the raw shares of the rows returned. `tres.run_seconds` expresses the remaining
resource minutes of running jobs in seconds.

A [narrow token](design/access.md#narrow-tokens) gets 403 for these accounting paths and
`shares`. Like other authenticated readers, it can read `licenses`. The counts identify
neither jobs nor users. `Free` is `Total` less `Used`, with `Reserved` shown separately.

### Submitting

The job is a `job_desc_msg`: `environment` and `current_working_directory` are required, and
nothing of the server's environment, limits or files goes into the job. Each field means what the
option of `sbatch` of the same meaning means, so what `sbatch` refuses here is refused with the
same words, and what has no effect is said in `warnings`. A field that is not known is a warning
too. A script that runs on several nodes starts on the first, as with `sbatch`; `jobs` with more
than one component (heterogeneous jobs) is refused.

### Events

`GET /events` follows the cluster as [`purr events`](commands.md#purr-events) does, as
server-sent events: `event:` is the kind, `data:` the same JSON line, `id:` the position. A
browser's `EventSource` comes back with `Last-Event-ID` and misses nothing that is still known.
`since=`, `jobs=`, `users=` and `scope=` pick as the options of the command do. The stream ends
when the token that opened it expires.

## Differences from slurmrestd

- `error_number` is -1: Slurm's numbers are not part of what it documents. `error` and
  `description` say what went wrong, and the status says what kind of thing it was: 400 the
  request, 401 who, 403 not allowed, 404 not there, 409 the state, 429 too much, 502 no
  controller.
- Start the server as the intended user. The `-u` and `-g` flags and the `util` paths are unavailable.
- The server may run as root or `SlurmUser`.
