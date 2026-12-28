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
hooks, node plugins, rank shells and exact debugging, HCA binding,
broadcast, multi-program steps, staged inputs, managed hardware, GRES,
tenants, pools, services, federated, scoped, grouped and checkpointing
jobs are outside this profile. A rejected OCI task never falls back to
running the requested command on the host. The supervisor records the
runtime's exit status and includes runtime overhead in cgroup accounting.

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

`tests/vm/run-oci.sh` copies the runtime, its library and a static guest
program into a disposable x86-64 VM. Only guest jobs under an ordinary
user execute the runtime. Tests check identity maps, zero effective
capabilities, no-new-privileges, actual job and step cgroups, isolation,
batch and parallel steps, exit propagation, cancellation and rejection of
unsafe input. `proof/tla/Oci.tla` checks an abstract single launch,
including six faulty variants and their controls. Kernel enforcement and
runtime behavior are covered by the guest test.
