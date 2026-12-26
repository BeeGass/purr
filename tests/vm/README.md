# Test VM

A throwaway Ubuntu 26.04 virtual machine in which tests can be root: QEMU with
KVM inside an ordinary, unprivileged Docker container.

## Use

Run from the root of the repository:

```bash
# Build once, and again after changing the Dockerfile, init, entry.sh, kernel.sh, mkdisk.sh or probe.c.
docker build -t purr-vmtest tests/vm

# Run all tests that need root, two machines at a time: 8 CPUs, 8 GB.
tests/vm/run-tests.sh

# Run INPUT_DIR/SCRIPT as root in a fresh VM.
tests/vm/run.sh [--cpus N] [--mem MB] [--timeout SECONDS] [--out DIR] [--systemd] [--console] INPUT_DIR SCRIPT

# Check the environment.
tests/vm/selftest.sh
```

Defaults: 4 CPUs, 2048 MB, 300 s. The container gets the same CPU count and the
guest memory plus 512 MB.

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
  `nft`, `ping`. No network beyond loopback and whatever you create.
- The root filesystem is writable and discarded when the VM stops.
- Extra packages: `docker build --build-arg EXTRA_PACKAGES="strace jq" ...`.
  Extra kernel modules: the list in `kernel.sh`.

## Limits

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
