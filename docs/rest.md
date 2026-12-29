# The REST interface

`slurmrestd`, Slurm's REST API, also as `purr rest`. It answers with the documents of `--json`,
tells what happens as server-sent events, and keeps nothing between requests.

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

`-a rest_auth/jwt` believes tokens only, which is what a server behind a proxy on a Unix socket
needs: the kernel would name the proxy. Nothing is encrypted here: put a proxy that speaks TLS in
front of an address that others can reach. [Access](design/access.md) says what is checked and
what is bounded.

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

Below `/slurm/v0.0.44/` (also v0.0.41 to v0.0.46):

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
| POST, DELETE | `reservation`, `reservations`, `reservation/{reservation_name}` | As `scontrol create`, `update` and `delete reservation` (`licenses` is supported; `accounts`, `burst_buffer`, `comment`, `core_count`, `features`, `max_start_delay` and `tres` are listed in `reservation_desc_msg` and rejected as unsupported by `scontrol` reservation parsing) |

Below `/slurmdb/v0.0.44/`: `GET jobs` with `users`, `start_time`, `end_time`, `state`,
`partition`, `job_name`, `account`, `node`, `groups`, `qos`, `step` and `show_duplicates`, and
`GET job/{job_id}`. The window is that of `sacct`: since midnight, unless said otherwise.

Besides: `GET /openapi/v3` describes all of it, `GET /healthz`, `/livez` and `/readyz` need
nobody's leave, and `GET /events` is the stream below.

### Accounting

These read-only paths under `/slurmdb/v0.0.44/` also accept v0.0.41 through v0.0.46.
Each reads the controller's current records. The names follow the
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
Writing to these paths gets 405. Change the records with `sacctmgr`.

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
- There is no TLS, no YAML, no `-u` or `-g`, and no `util` or accounting writes.
- The documents are those of data parser v0.0.44 under every version of the path.
- The server may run as root or `SlurmUser`.
