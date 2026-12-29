# Tests beyond `cargo test`

`cargo test --workspace` runs everything that needs neither root nor a GPU: the tests of each
crate, whole clusters of real daemons (`crates/purr/tests`), and short runs of the simulator. What
needs more is here.

## Rolling upgrades

On Linux with a systemd user session, point the cluster tests at an older purr binary.
The tests start private daemons and replace them while jobs run. They check a running
session, jobs on nodes at different versions and a new step in an existing allocation.
The protocol 6 controller also accepts a restricted set of local requests.
The upgrade test checks both IDs with the original client, verifies that an
unsupported rename leaves the session intact, then finishes both jobs with
the new controller. Set `PURR_V2_VERSION`, `PURR_V3_VERSION`, `PURR_V4_VERSION`
and `PURR_V5_VERSION` to exercise the four other historical local clients as well.

```bash
PURR_PREVIOUS_VERSION=/absolute/path/to/old/purr cargo test -p purr --test cluster upgrades::
```

Without a second binary these tests skip the upgrade. For a forward test of a newer
binary against this checkout, set `PURR_OTHER_VERSION` instead.

## Virtual machines

```bash
docker build -t purr-vmtest tests/vm      # once
just vm                                   # main suites and the five optional suites below
```

runs the tests that need root in throwaway virtual machines, so that they cannot hurt the machine
they run on:

| Test | What it does |
|---|---|
| `node` | The node daemon's own tests: limits, users, devices, bindings, on a real kernel |
| `system.sh` | The whole program with several users on one machine: who may do what, limits, the ways a job ends |
| `service.sh` | One machine installed as the [guide](../docs/installation.md) says, with the packaged unit under systemd |
| `ssh.sh` | A real sshd with its PAM stack: who logs in to a node joins their job, or is kept out |
| `hosts.sh` | Five machines, each a systemd container with a name, an address and a firewall of its own: a controller, two nodes, a login host and a second cluster. They restart, lose their network and their power |
| `pool.sh` | Disposable jobs across two user IDs, cleanup and worker death |
| `usage.sh` | Real cgroup quotas, throttling, memory, OOM and restart |
| `rank-shell.sh` | Owner checks, overlay, allocation masks, stacks and independent rank shell cleanup |
| `nic-affinity.sh` | Synthetic PCI switches and active RDMA ports, lost links and older supervisors |
| `hybrid.sh` | Separate CUDA and ROCm masks with kernel-enforced access to stand-in devices |
| `cxl.sh` | Pool charges, larger enforced cgroup grant, a failed restore and one execution of a batch script |
| `mig-layout.sh` | Dynamic layout, ownership, interruption and rollback with fixture NVML and synthetic devices |
| `gpu-cleanup.sh` | Independent clearance receipts, failed post-execution cleanup, supervisor death and swapped inventory |
| `tenant-fabric.sh` | Two trust domains, cgroup eBPF, timed packet rules, live withdrawal, expired access and disposable pools |
| `delegated.sh` | Local root batch identity, groups, environment, authorization and protected configuration export |
| `reboot.sh` | A recording site program and synthetic boot identities, durable dispatch, expiry and recovery |
| `mail.sh` | A recording mail provider, stable identities, deadlines, retries and service restart |

Five additional suites exercise optional facilities. Run
`bash tests/vm/run-policy.sh` for the separate Wasm worker, socket
checks and protected cross-user reads. Run
`bash tests/vm/run-gpu-mode.sh` for managed GPU access and the
MPS broker with synthetic driver control programs. Run
`bash tests/vm/run-sockets.sh` for direct and nested steps with two
virtual CPU packages and reversed device ordinals. These tests create
their device fixtures in the guest. Use `bash tests/vm/run-specialization.sh`
for two NUMA package configurations with different SMT widths, and
`bash tests/vm/run-oci.sh` for real rootless bundle execution in a guest.

[vm/README.md](vm/README.md) describes the machine and how to run a script of your own in it.

## GPUs

```bash
tests/gpu/spare.sh target/release/purr    # a minute and a half on an NVIDIA card
```

starts a cluster of its own on a real card, and checks that guests compute only while owners do
not, that memory is lent and given back, and that a job does not sit on an idle GPU. It needs
`nvcc` and a card with nothing else to do.

An additional [shard enforcement test](../crates/purr/tests/cluster/service_lending.rs)
checks the sampled memory threshold separately. Its ordinary regression uses
a scripted 98,303 MiB device and real process IDs. It gives each of two jobs
four of 96 shards, restarts the daemon and moves one job from 4,095 to 4,096
MiB. Only that job must end. The other job's 3,000 MiB peak stays intact.

The ignored physical test requires an authorized, reserved single NVIDIA
card, an otherwise idle workstation, an available systemd user session,
working telemetry and a compiled copy of `tests/gpu/burn.cu`. It accepts
a total between 48,000 and 131,072 MiB with over 8 GiB free. Only run it
inside the site's approved GPU allocation. It creates temporary daemon
instances and does not switch the host scheduler.

```bash
nvcc -std=c++17 -O2 -arch=native -o "$TMPDIR/purr-burn" tests/gpu/burn.cu
PURR_GPU_TESTS=1 PURR_CUDA_BURN="$TMPDIR/purr-burn" \
  cargo test --release --locked -p purr --test cluster -- \
  service_lending::physical_shard_enforcement --ignored --nocapture
```

Check that `TMPDIR` is a private writable build directory first. Retain the
executable digest, card identity and output. The control should finish while
exceeding one share. The enforced case should observe the excess, report
`OUT_OF_MEMORY` with exit `0:125`, and leave the neighboring job running.
A CUDA allocation error, missing measurement or a host RAM limit is a failed
trial. This checks sampling and termination. It provides no per-allocation
hardware limit or guarantee about a spike between samples.

## MPI libraries

```bash
packaging/linux/build.sh            # a purr that runs on every distribution, in dist/
tests/mpi/run.sh dist/purr          # needs docker
PURR_MPI_LOCAL=1 tests/mpi/run.sh dist/purr ubuntu:26.04  # use a cached image
```

builds images of Debian 12, Ubuntu 26.04 and Rocky 9 with their MPICH, Open MPI, MVAPICH2 and
libpmix, starts a controller and three nodes as containers on a network of their own, and runs
a small MPI program with each library under `srun`: several nodes, uneven tasks, aborts, crashes,
several steps at once, a cancelled job, and nothing left behind. It also starts the program with
each library's own `mpiexec` in an allocation. Nothing runs privileged.

Two things it cannot try: MVAPICH2 needs InfiniBand, without which only its talking PMI is
checked, and Intel MPI may not be given to images.
