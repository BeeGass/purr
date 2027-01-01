# Access

Three ways into a cluster besides its commands: the REST interface, tokens, and ssh into the
nodes of a job. Each is off until it is set up: without it no port is open and no process runs.

## Who is believed

| How somebody comes | Who says who they are |
|---|---|
| A command on a host of the cluster | The kernel (`SO_PEERCRED` of the Unix socket) |
| A command or the REST server with a token | The signature of the token, which the controller checks |
| A local process of the REST server's Unix socket | The kernel, passed on by the server, which the controller believes from root and its own user only |
| `purr adopt` at an ssh login | The kernel: only root is told anything or gets anything done |

The controller authorizes requests and holds the JWT signing key. An HTTPS server also
needs its own TLS private key. Protect it separately from the JWT key. A REST server that
takes only tokens can run under a dedicated service account. A local server that acts
for all Unix socket users runs as root or as the controller's user. The controller trusts
it to report the caller's identity, so keep that service off the network. Where both
are wanted, run one of each, as [the REST page](../rest.md) shows.

## Tokens

The tokens of Slurm's `auth/jwt`: a JSON Web Token signed with HS256, with the claims `exp`,
`iat` and `sun` (the user's name). `scontrol token` makes them, and so can anything else that
holds the key, for instance a single sign-on proxy. `SLURM_JWT` makes the commands show one.

The key is a file of 32 to 4096 bytes that belongs to root or `SlurmUser` and that others may not
read. It is read when the controller starts and at `scontrol reconfigure`; with a key that cannot
be used, the configuration stays as it was.

A token speaks for its user: whatever the user may do, whoever holds it may do, and if the user
is `SlurmUser`, that includes the rights of an operator. With three exceptions:

- **No token speaks for root.** A token of root's, or of `SlurmUser`, serves to speak for others
  (`X-SLURM-USER-NAME`), as an authenticating proxy needs.
- **A token makes no other token.** Otherwise a short lifespan would mean nothing: its holder
  would make a longer one before it ends.
- **A token is shown before anything else** on a connection, and a refused one gets nothing done
  for what was sent with it.

A token's end reaches the connections that showed it. Once it has expired, or the key has
changed, nothing more is taken from them and followers are told nothing more; a connection is
checked at each message and before it is told anything.

A token lasts 30 minutes unless `lifespan=` says otherwise. `AuthAltParameters` limits what users
who are not operators can make (`max_token_lifespan`), or forbids them to make any
(`disable_token_creation`). There is no way to take back one token: change the key, which takes
back all of them.

### Narrow tokens

`scontrol token scope=NAME` makes a token for one [scope](agent-mode.md). Its holder is in that
scope as `PURR_SCOPE` would put it there, except that it cannot leave: what it submits belongs to
the scope, it sees and cancels only the jobs of the scope and below, it can make no token and
change nothing about the cluster, and when the scope ends the token is worth nothing. The limits
of the scope, its budget and its lease, hold for it. A program without an account on the cluster
can use it over TCP.

A narrow token cannot use a key to see, watch or reuse another scope's job, even for the
same user. If only the key remains in memory, the controller refuses a retry with that token
because it cannot establish the job's scope. Local scopes keep their usual key sharing.

The controller refuses accounting catalog and usage report queries with a narrow token,
even one belonging to an operator. This also covers the REST fair-share tree. Cluster-wide
licence counts remain visible and contain no attribution to users or jobs.

A scope opened after token issuance is a separate lifetime, even under the same
name. Tokens cannot cross that boundary. A new narrow token cannot retrieve the old
lifetime's jobs, watches, history or journal entries. Because issue times have
second precision, a closed scope cannot be reused within the same second, even
when job retention is zero.

**Execution rights.** By default a submitted command runs with the Unix user's rights,
including access to that user's files, credentials and sockets. Only give ordinary
access to trusted programs. Opting into [tenant isolation](../tenant-isolation.md)
confines scoped controller tokens to protected partitions and runs the workload with
a fresh non-login identity in separate namespaces.

## The REST server

`slurmrestd` (or `purr rest`) is one thread for each connection, without an async runtime. It may
be run as root or as `SlurmUser`, to serve local users as themselves, or as an ordinary user, who
is served alone without a token.

**Strangers on the network** need a token for everything but the health checks, and the
controller judges it before the server reads the body of a request. Everything is bounded: the
connections of one source (half of all there may be, 512 by default) and of all together, the
head of a request (16 KiB), its body (16 MiB), the bodies held at once (128 MiB, half of that for one source), and the time to
receive a request (30 s), to take an answer (60 s) and to stay idle (60 s). The parsers of HTTP,
JSON and tokens are fuzzed, with tests for floods (`crates/net/tests/hostile.rs`).

Node names are counted before they are written out, all of a request together, since a few
bytes can stand for millions. Until a token is believed, the controller bounds its connection like
one user, all such together, so that bad tokens get no more than one user would. The server notes
a refused one with where it came from, and `/readyz` asks the controller at most once a second.

**Browsers** cannot be turned against it: every request from the network carries its token in a
header, which a browser does not add on its own for another site, and no cookie means anything.

**A proxy on the Unix socket** is a local process like any other: without a token in the request,
the server would take the proxy's own user for the one asking. Behind a proxy, use
`-a rest_auth/jwt`, which believes tokens only.

**Off the controller's host** the server serves only who shows a token. The kernel's word for a
local user does not get past the tunnel that goes to the controller from there.

### Accounting readers

The controller tells the REST server the effective login and whether it may act as an
operator or coordinator. This includes requests made for a local Unix socket user. A
guest from a peer has neither privilege, even with the name of a local operator or
coordinator. The [accounting paths](../rest.md#accounting) use those rights to select
records, including the nested associations, parent names and QOS references. An
inaccessible single record has the same answer as an absent one.

### Transport and request identity

An [HTTPS listener](../rest.md#https-and-client-certificates) uses TLS 1.3 and can
require a client certificate with `--tls-client-ca`. That check takes place during
the handshake. The controller then authenticates the user token and applies its
ordinary permissions to the request. Even health checks on a listener requiring
client certificates must complete the handshake.

A bare TCP address or an `http://` listener serves plaintext. The server warns when
such an address is reachable beyond loopback. Use HTTPS or a local reverse proxy
with TLS termination for network clients.

## Logging in over ssh

`purr adopt` does what `pam_slurm_adopt` does, and is run by `pam_exec` rather than being a PAM
module of our own: a module is a shared library inside sshd, the most exposed program of a node,
and would take unsafe code; a program that sshd runs takes neither.

It asks the node daemon which jobs of the user run here. Without one, the login is refused
(`action_no_jobs`). With one, it asks the daemon to take the process that called PAM, which the
whole session is forked from, into a group `extern` beside the steps of the job. The limits of
the job hold for it, its cores, its memory and its devices, and the end of the job ends it, ssh
connection and all.

**Which of several jobs.** The one whose process holds the other end of the connection: the node
daemon where the login comes from looks up the connection in `/proc/net/tcp` among the processes
of its jobs, as `pam_slurm_adopt` asks with its "callerid" request. Failing that, the only job
with a node there. Failing that, `action_unknown` says: the newest, by default.

**Threats.**

- Only root is told about jobs or takes a process into one; the daemon asks the kernel, not the
  message. A request through the gate from another node is good only for asking which job holds a
  connection, which root of that node may ask anyway.
- A process joins only a job of the user who logs in, decided by `PAM_USER`. The environment of
  `pam_exec` also holds whatever else is in PAM's, so a name that is there twice with two values
  is refused, and where the daemons are is said by the arguments in the PAM configuration and
  never by the environment.
- A job that is ending or suspended takes nobody in.
- `pam_systemd` moves a login into a scope of its own, out of the job, and starts a systemd
  manager for the user that runs outside of every job. The guide takes it out of sshd's stack,
  as Slurm does. Where it stays, a required session line takes the login back into the job, or
  refuses it if the job has ended by then; what the user's manager runs stays outside. The
  virtual machine test checks both.

An adopted SSH session does not inherit the job's environment or start X11 forwarding.
Use [`srun --x11`](slurm-bridge-adr.md#x11-forwarding) to forward an application's display
over a job step.

## Differences from Slurm

- No token speaks for root and a token makes no token; Slurm allows both.
- The REST interface uses the v0.0.44 document layout under paths v0.0.40 through v0.0.46.
  Clients can request JSON or YAML.
- `error_number` is -1: Slurm's numbers are not part of what it documents.
- A local user can be served by a REST server that runs as root or `SlurmUser`; `slurmrestd`
  refuses to run as either by default.
- The extern group has no step of its own in the accounting; what a session uses counts for the
  job.
