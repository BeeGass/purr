# Test VM

A throwaway Ubuntu 26.04 virtual machine in which tests can be root: QEMU with
KVM inside an ordinary, unprivileged Docker container.

## Use

Run from the root of the repository:

```bash
# Build once, and again after changing the Dockerfile, init, entry.sh, kernel.sh, mkdisk.sh or probe.c.
docker build -t purr-vmtest tests/vm

# Run the main suites, up to four guests at a time. The default Cargo
# profile is test, with workspace optimizations and debug assertions.
tests/vm/run-tests.sh

# Check managed GPU leases and the real MPS broker with fixture commands.
bash tests/vm/run-gpu-mode.sh

# Check per-package CPU masks and simulated GPU groups in two fresh guests.
bash tests/vm/run-sockets.sh

# Exercise exclusive physical-core and logical-thread reservations.
bash tests/vm/run-specialization.sh

# Run a CPU bundle with a real unprivileged runtime inside the VM.
bash tests/vm/run-oci.sh

# Run INPUT_DIR/SCRIPT as root in a fresh VM.
tests/vm/run.sh [--cpus N] [--sockets N] [--mem MB] [--timeout SECONDS] [--out DIR] [--systemd] [--console] INPUT_DIR SCRIPT

# Check the environment.
tests/vm/selftest.sh
```

Defaults: 4 CPUs, 2048 MB, 300 s. The container gets the same CPU count and the
guest memory plus 512 MB.

`--sockets` divides the guest CPUs into equal packages with one thread
per core. The socket suite uses four CPUs in two packages and runs a
direct job and an inherited step. The device test uses a synthetic PCI
tree with reversed render-device order and guest null/zero devices.

The tenant tests use the guest's OpenSSL executable. For an existing
guest image that includes compatible shared libraries but lacks the
executable, set `PURR_VM_OPENSSL` to the absolute path of a trusted
matching executable. The harness copies it to the disposable guest only.
New images built from the Dockerfile include the command.

`usage.sh` exercises accounting against real cgroup v2 counters in the
disposable guest. A private step receives a CPU quota, another job hits its
memory limit and the controller restarts before the final comparison.
No GPU is passed through. Synthetic meter tests exercise measured energy and
step attribution separately.

`gpu-cleanup.sh` enrolls an isolated guest with a simulated whole device,
separate erase and readback programs and a 4 KiB memory file. Two
`purr pool --sandbox` clients run under different UIDs. The suite checks
failed entry and exit verification, stale receipts, attempted administrative
resume, an interrupted erase, replacement of both host and device identities
and recovery with a surviving site process. It requires no GPU driver.

`rank-shell.sh` checks owner-only rank selection, terminal-independent
command execution, a shared mount namespace, a live throwaway overlay,
inherited CPU affinity, distinct cleanup cgroups and rank exit while a sibling
continues. It also checks the job's ranks in one `purr stacks --json` result.
Exact mode additionally checks a pseudo-terminal and compares all eight namespace IDs, root and cwd
identities, CPU and memory masks, UID and GID sets, umask, capabilities,
open-file limits and the literal cgroup of a rank and its debugger inside
a live rootless container. A directory change invalidates the session.
An owner mapped to container root is refused. The guest node test
`exact_debug_rechecks_the_live_runtime_before_launch` races a stale
observation against a real directory change and drops a live client.
For the separate cluster upgrade test, set `PURR_V4_VERSION` to an
older binary supporting `sdebug` without `--exact`.

`nic-affinity.sh` mounts a synthetic PCIe, RDMA and DRM tree in the guest.
CPU placement and job cgroups still use the guest kernel. Two fake render
nodes are backed by null and zero devices. The test checks discovery, a
one-switch versus two-switch placement, per-task port selection, masks,
nested batch steps and link loss. Set `PURR_V3_VERSION` to an existing v3
binary to add an upgrade with an active old shepherd. No physical GPU, HCA
or network throughput is exercised.

Exit status is the script's. 124 means the timeout expired. 125 means the guest
panicked, powered off early, or the harness failed; the end of the guest console
is printed. A success is only reported when the guest has written an exit status
and QEMU has ended without a kernel panic.

## Inside the guest

- `/in` is INPUT_DIR (read-only, and the script's working directory). Host file
  permissions apply, so make it world-readable if unprivileged users need it.
- `/out` is the output directory. Writes reach the host at once, so they survive
  a hang or panic. Only root can write there unless the host directory allows
  more, and it does not support shared writable `mmap`; use `/tmp` for that.
- The script runs directly if executable, otherwise with bash. `PURR_VM=1`
  is set. The script has no terminal and an empty stdin.
- With `--systemd` the guest boots with systemd, and the script is one of its
  services. Otherwise nothing else runs in the guest.
- cgroup v2 at `/sys/fs/cgroup` (cpuset, cpu, memory, pids, io, none enabled for
  children yet), users `alice` 1001, `bob` 1002, `carol` 1003, `ip`, `tc`,
  `nft`, `ping`, the OpenSSH client and server (not running), `pam_systemd` and the D-Bus of user
  sessions. No network beyond loopback and whatever you create.
- The root filesystem is writable and discarded when the VM stops.
- Extra packages: `docker build --build-arg EXTRA_PACKAGES="strace jq" ...`.
  Extra kernel modules: the list in `kernel.sh`.

## Requirements for the extended suites

Rebuild the image after changing `kernel.sh` or `Dockerfile`. The gateway
test uses OpenSSL, nftables, veth and the kernel TCP diagnostic modules.
For a cached guest lacking these files, `PURR_VM_OPENSSL` can name an
ABI-compatible test executable and `PURR_VM_MODULES` a directory named for
the **guest** release containing its `kernel/net/ipv4/{inet,tcp}_diag.ko.zst`.
Only the guest loads these modules. The MIG fixture requires a C compiler
on the build machine. No host GPU library is loaded.

The x86-64 OCI runner copies a static BusyBox, runc and libseccomp into
the VM. Set `PURR_VM_OCI_ROOT` to a directory containing extracted packages
if these files are unavailable locally. The workflow downloads packages
and extracts them into the runner's temporary directory. Only the
unprivileged guest workload invokes runc. The mail and reboot programs
write local test records. They never contact a provider or request power
changes.

## Limits

`hybrid.sh` gives one synthetic NVIDIA device and one synthetic AMD render
device different character-device numbers. It checks masks for two
remapped tasks as well as actual cgroup access when a single-device job
removes its visibility variables. It also checks the exact debugger with
conflicting caller masks and kernel-enforced access to the selected device.
No vendor driver participates.

- CPUs appear as one socket with `--cpus` single-thread cores, one NUMA node, so
  SMT and multi-socket placement cannot be exercised. No GPU or other device
  pass-through.
- No file may exceed 4 GiB (the output streams, anything in `/out`, the root disk
  overlay); the run then fails with 125. Nothing caps the total written to `/out`.

## Why no host root is involved

- The container runs as your uid with every capability dropped,
  `no-new-privileges`, no network, `--rm`, and CPU, memory and process limits. It
  is not privileged. The only device is `/dev/kvm`, which your user can already
  open. The only mounts are INPUT_DIR (read-only) and the output directory.
- Root exists only inside the VM, under its own kernel.
- The root disk is filled with `mke2fs -d`, so nothing is ever mounted on the
  host, and the kernel comes from the Ubuntu archive rather than `/boot`.

Being able to talk to the Docker daemon is itself powerful; the harness only ever
asks it for an unprivileged container. Containers live in Docker's cgroups: if a
scheduler runs the tests as a job, its limits do not hold for the VM, and those of
the container do.
