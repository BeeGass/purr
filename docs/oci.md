# Rootless OCI bundles

Purr can start CPU tasks from an existing OCI bundle on Linux. Each task
gets its own rootless runtime instance. The execution nodes need the same
absolute bundle path. The scheduler does not download images, copy the
root filesystem or resolve a user's bundle on the controller.

## Site configuration

The default is disabled. A site that supplies a trusted rootless
[runc](https://github.com/opencontainers/runc/blob/main/man/runc.8.md)
executable can name it in `purr.conf` or the unified `[purr]` section.

```text
OciRuntime=/usr/bin/runc
```

Use `OciRuntime=None` to disable new OCI submissions. The setting is a
single absolute executable path. Neither shell commands nor callers'
runtime paths are accepted. Its path, parents and resolved target must
pass the root ownership and write checks for site programs. Set-ID
executables are rejected. The administrator supplies the runtime and
its dependencies and is responsible for their provenance and updates.

A system node daemon, Linux user namespaces and an enforced cgroup v2
CPU set and finite memory limit are required. Set `ConstrainCores=yes`
and `ConstrainRAMSpace=yes` in `cgroup.conf` and configure a positive
memory grant. The kernel must permit user namespace creation by the job
owner. Missing facilities cause an explicit failure. This feature never
changes host policy. A job already running keeps its original policy.
Explicit new OCI step requests are also checked against the node daemon's
current enablement. Drain old allocations before replacing a runtime.

The root filesystem at a bundle path can change between submissions.
Automatic memory sizing therefore keeps the full requested memory for
OCI jobs. Advisory sizing hints use separate histories for each bundle
path and container ID, distinct from ordinary host workloads.

## Bundle profile

The bundle contains a regular `config.json` of at most 256 KiB and a
readable directory tree for `root.path`. A minimal document looks like

```json
{
  "ociVersion": "1.0.2",
  "root": { "path": "rootfs", "readonly": true },
  "process": {
    "cwd": "/",
    "terminal": false,
    "user": { "uid": 0, "gid": 0 },
    "args": ["/bin/sh"],
    "env": ["APPLICATION_MODE=report"],
    "noNewPrivileges": true
  },
  "linux": {}
}
```

A bundle supplies the filesystem, working directory and environment
defaults. The submitted command and its arguments replace `process.args`.
Exported task variables take precedence over bundle defaults. Include
the command, its interpreter and all libraries in the root filesystem.
Batch jobs also need the interpreter named by the script. The guest test
uses a static shell, directories `/dev`, `/proc`, `/tmp`, `/run` and an
empty file `/run/purr-batch` as a batch mount point.

The helper accepts a restricted subset of OCI version 1 documents and
writes a fresh 1.0.2 document. Supported version spellings are 1.0.0,
1.0.1, 1.0.2, 1.1.0, 1.2.0 and 1.3.0. Unknown and duplicate fields fail.
Use a relative root path beneath the bundle, an absolute `process.cwd`,
and no dot or empty path components. Optional namespace declarations
may name each of user, mount, PID, IPC, UTS and network once, by type
only. The helper creates all six privately. UID and GID mappings, if
supplied, must map only namespace ID zero to the actual job owner and
group. The owner, primary group and supplementary groups cannot be
host root. Container ID zero has no host root identity.

Explicit hooks, annotations, nonempty mounts, delegated resources,
cgroup paths, namespace joins, nonempty capabilities and requests to
change privileges are refused. A general-purpose runtime's generated
sample spec may contain unsupported directives. The helper supplies the
read-only root, a proc mount, private temporary filesystems for `/dev`
and `/tmp`, and only for batch jobs a read-only mount for the script.
Container networking is isolated. No host working directory or output
directory is mounted automatically. Standard streams are opened with
ordinary job permissions on the host, so use those for output.

## Commands and compatibility

```sh
srun --container=/shared/images/report --container-id=trial -n2 /bin/report
sbatch --container=/shared/images/report --wrap='/bin/report --daily'
salloc --container=/shared/images/report srun /bin/report
salloc srun --container=/shared/images/report /bin/report
```

`--container=PATH` requires the equals sign. An optional
`--container-id=NAME` supplies the runtime name within each task's private
state directory. Use one to 64 ASCII letters, digits, dots, hyphens and
underscores, starting with a letter or digit. With no name the helper
generates one. A name alone never joins an existing container.
`SBATCH_CONTAINER`, `SALLOC_CONTAINER`, `SRUN_CONTAINER` and their
`_ID` counterparts are also supported. The REST submission fields are
`container` and `container_id`. Tasks receive `SLURM_CONTAINER` and
the requested `SLURM_CONTAINER_ID` if supplied. `scontrol show job`,
job JSON and `sacct -o Container` expose the job's request.

An explicit command passed to `salloc` runs on the submitting host.
Use `srun` to run a command in the bundle. The ordinary implicit
`salloc` shell is refused with a bundle because Purr has no interactive
allocation step. An OCI allocation requires its nested steps to keep
the same bundle and ID. An ordinary allocation can request an OCI step
of its own. These rules are more restrictive than parts of the public
[container guide](https://slurm.schedmd.com/containers.html) and
[salloc interface](https://slurm.schedmd.com/salloc.html#OPT_container).
New OCI step and join messages prevent an older shepherd from silently
running those requests outside the bundle. Prior job records have no
OCI field. The legacy direct step grant remains unchanged.

Use `--mpi=none` where a different MPI mode is configured. PTYs, task
hooks, node plugins, non-exact rank shells (`purr shell --rank` and
`sdebug` without `--exact`), HCA binding, broadcast, multi-program
steps, staged inputs, managed hardware, GRES, tenants, pools, services,
federated, scoped, grouped and checkpointing jobs are outside this
profile. A rejected OCI task never falls back to running the requested
command on the host. The supervisor records the runtime's exit status
and includes runtime overhead in cgroup accounting.

`sdebug --exact` supports rootless OCI steps matching this profile
through the existing `DebugPin`, `DebugRank` and `JoinDebugRank` live
RPC messages (older shepherds filter OCI tasks out of rank selection
and fail closed without downgrading to legacy rank shells or host
execution). The supervisor never reads `work/state/<name>/state.json`,
never invokes `runc state` and never runs `runc exec`. Instead it
discovers the single unambiguous container init child exclusively via
`/proc/<runc_pid>/task/*/children`, pins both `runc` and container init
with `pidfd_open`, and verifies:

- both processes belong to the non-delegated step `cgroup.procs` and
  container init is a live thread-group leader whose `PPid` is the
  pinned `runc` PID and whose `NSpid` ends in `1` at depth `runc + 1`;
- host-view `Uid`, `Gid`, sorted `Groups` (no root group), zero host
  capabilities and `NoNewPrivs=1` on both processes;
- a direct owner-created user namespace (`NS_GET_OWNER_UID == who.uid`,
  `NS_GET_PARENT == host_userns`) with `uid_map == [0, who.uid, 1]` and
  `gid_map == [0, who.gid, 1]`;
- changed `mount`, `pid`, `ipc`, `uts` and `network` namespaces owned by
  that container user namespace, and an unchanged `time` namespace (with
  any changed `cgroup` namespace also owned by that user namespace);
- exact SHA-256 pinning of both processes' `Seccomp`, `Seccomp_filters`,
  `CapBnd`, `NoNewPrivs`, `root`, `cwd`, `exe`, all eight namespace
  descriptors, CPU affinity and `cgroup`, plus container init's rlimits,
  priority and umask.

The shepherd rechecks every 250 ms and kills the debug guard if either
`runc` or container init exits or mutates. After entering the container
namespaces and dropping all capabilities, the debug launcher calls
`clone` after `setns(CLONE_NEWPID)` so the debug command is born inside
the container PID namespace with matching `/proc`.

Layouts outside this profile remain refused without fallback:
multi-candidate or zero-child runtimes, nested user namespaces (depth
greater than 1), changed time namespaces, non-root daemons, root owners,
scoped or tenant jobs, task hooks, stdio file redirections, more than 8
concurrent exact debug sessions per node, non-exact shells, arbitrary
runtimes that do not follow this single-child rootless layout, and
non-OCI wrappers such as `bundle-exec` (which still debug the wrapper
process).

## Trust boundary and checks

The privileged shepherd creates a handoff descriptor and an empty private
directory under the protected job spool. The existing task launcher sets
the cgroup, credentials, CPU and NUMA bindings, limits and standard
streams. Its private helper starts with a fixed environment. Before
reading task data the helper sets no-new-privileges, verifies real,
effective, saved and filesystem identities, checks host capabilities and
verifies the exact non-delegated step cgroup. Only this unprivileged
process opens the bundle. It validates the document, clears the handoff
contents and executes the site program with a fresh environment,
`--rootless=true`, a separate runtime state directory and no systemd
scope or caller-supplied resource controls. The step removes generated
config files on exit. Normal spool cleanup handles leftover state after a
failed or killed runtime.

The user controls the bundle and its contents at execution time. Two
processes of one Unix account share that account's authority. This
profile provides neither immutable image provenance nor a separate
tenant identity. Do not use a mutable bundle for a trusted site service.
For `sdebug --exact` inside a container PID namespace, Linux never
reparents orphans across a PID namespace boundary to an outer subreaper.
A container-PID-namespace subreaper catches ordinary descendants and
`setsid()` orphans and terminates the command process group and tracked
direct children via pidfds before exit, but if that unprivileged
subreaper is killed externally (for example by the same UID inside the
container or after the 200 ms hard-stop grace period), surviving
descendants reparent to container PID 1 until the container exits or is
cancelled.

`tests/vm/run-oci.sh` copies the runtime, its library and a static guest
program into a disposable x86-64 VM. Only guest jobs under an ordinary
user execute the runtime. Tests check identity maps, zero effective
capabilities, no-new-privileges, actual job and step cgroups, isolation,
batch and parallel steps, exit propagation, cancellation and rejection of
unsafe input. `proof/tla/Oci.tla` checks an abstract single launch,
including six faulty variants and their controls. Kernel enforcement and
runtime behavior are covered by the guest test.

### Residual hardware limits

Rootless user/PID/mount/IPC/UTS/network namespaces and cgroup v2 controls do
not protect against physical hardware or shared-kernel side-channel attacks:
device DMA (without IOMMU/VFIO isolation), DRAM disturbance (Rowhammer),
cold-boot or physical memory remanence, CPU microarchitectural side channels
(Spectre/MDS/cache timing), and unpatched Linux kernel vulnerabilities remain
outside this isolation boundary. Multi-tenant adversarial workloads require
dedicated hosts, hardware virtualization, or explicit site isolation controls.
