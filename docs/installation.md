# Installation

purr is one binary. A single machine runs one service and needs no database, no munge and no
configuration file. More machines need a `slurm.conf` and a shared key.

- [Get it](#get-it): packages for Linux, macOS and Windows, a container, or from source
- [Check a host and prepare configuration](#check-a-host-and-prepare-configuration)
- [One machine](#one-machine)
- [Side-by-side trials and automated cutover](#side-by-side-trials-and-automated-cutover)
- [Replacing Slurm](#replacing-slurm), and [going back](#going-back)
- [Several machines](#several-machines)
- [A laptop](#a-laptop)
- [Several clusters](#several-clusters)
- [Windows](#windows)
- [Upgrades](#upgrades)

Jobs run on Linux. The service examples use systemd and cgroup v2. The NVIDIA
meter uses the driver library and works without a CUDA toolkit.

## Get it

Download the file for your architecture from [v0.2.2](https://github.com/BeeGass/purr/releases/tag/v0.2.2).
The examples below use x86-64 filenames. Check the selected file against
[the release checksums](https://github.com/BeeGass/purr/releases/download/v0.2.2/SHA256SUMS) before installing.
Package manager recipes can lag a release. Use the versioned files below when you need an exact build.

| System | Installation example |
|---|---|
| Debian, Ubuntu (`amd64`, `arm64`, `ppc64el`, `riscv64`) | `sudo apt install ./purr_0.2.2_amd64.deb` |
| Fedora, RHEL, Rocky, Alma (`x86_64`, `aarch64`, `ppc64le`, `riscv64`) | `sudo dnf install ./purr-0.2.2-1.x86_64.rpm` (RPM spec: [`packaging/rpm/purr.spec`](../packaging/rpm/purr.spec)) |
| openSUSE | `sudo zypper install --allow-unsigned-rpm ./purr-0.2.2-1.x86_64.rpm` |
| Arch Linux (`x86_64`, `aarch64`) | `sudo pacman -U purr-0.2.2-1-x86_64.pkg.tar.zst` ([source](../packaging/arch/PKGBUILD) and [binary](../packaging/arch/PKGBUILD.bin) PKGBUILDs) |
| Alpine Linux (`x86_64`, `aarch64`, static `musl`) | `sudo apk add --allow-untrusted ./purr_0.2.2_x86_64.apk` (APKBUILD: [`packaging/alpine/APKBUILD`](../packaging/alpine/APKBUILD)) |
| Nix / NixOS (`x86_64-linux`, `aarch64-linux`, `aarch64-darwin`, `x86_64-darwin`) | `nix profile install "github:BeeGass/purr?dir=packaging/nix"` ([`packaging/nix/flake.nix`](../packaging/nix/flake.nix)) |
| Any other Linux (`glibc` or static `musl`) | Unpack `purr-0.2.2-linux-x86_64.tar.gz` (or `-musl.tar.gz`), or run `VERSION=0.2.2 sh install.sh` with the [release installer](https://github.com/BeeGass/purr/releases/download/v0.2.2/install.sh) |
| macOS, as a client (Universal2, `arm64`, `x86_64`) | `brew tap beegass/purr https://github.com/BeeGass/purr && brew install beegass/purr/purr-bin` (prebuilt) or `brew install beegass/purr/purr` (from source), or `purr-0.2.2-macos.tar.gz` |
| Windows, through WSL 2 (`x86_64`, `arm64`) | `scoop install https://raw.githubusercontent.com/BeeGass/purr/main/packaging/scoop/purr.json`, `winget install --manifest packaging/winget`, or unpack `purr-0.2.2-windows-x86_64.zip` and run `install.ps1` |
| Python 3 REST client SDK | `pip install ./purr_client-0.2.2-py3-none-any.whl` |
| Container sandbox | `docker run -it --rm ghcr.io/beegass/purr:0.2.2`, or one controller and two compute nodes with `docker compose -f packaging/container/compose.yaml up -d` |

The Debian, RPM and Arch packages include `purr-daemon`, systemd units and
`/usr/lib/purr/libpmi{,2}.so`. The [Alpine package](../packaging/linux/nfpm-apk.yaml)
omits the units and PMI libraries. These packages include Bash, Zsh and Fish
completions. Run `purr completions powershell` to print the PowerShell script.
The packages leave Slurm command names alone until you run `purr links`.

**From source:**

```bash
cargo build --release -p purr                        # rustup fetches the right compiler
sudo install -m 755 target/release/purr /usr/local/bin/purr
sudo install -m 644 packaging/systemd/purr{,-ctld,-node,-login}.service /etc/systemd/system/
```

## Check a host and prepare configuration

Run `purr doctor` to inspect command links, cgroups, systemd, configuration,
GPU and PMI support and controller reachability. A missing controller produces
a note. `purr doctor --strict` exits with status 1 on warnings. Check the
controller result separately when testing reachability. Use `purr --json doctor` for a
[versioned stream](command-json.md).

`purr init` prints files for review. Use `--write` to save them to a directory.
The following example prepares a four-node configuration without starting a service.

```bash
purr init --mode=cluster --controller=ctl1 --nodes='node[1-4]' --write=trial
purr check --config trial/slurm.conf
```

Replace the sample CPU and memory values with the output of `purr hardware -C`
on each node. [Distribute the shared key](#several-machines) before startup.
For a single host, use `purr init --mode=single`. For a submit-only host, use
`purr init --mode=client --cluster=lab --controller=ctl1:6817`.

## One machine

```bash
sudo purr links /usr/local/bin        # sbatch, srun, squeue, ...
sudo systemctl enable --now purr
purr doctor
sinfo
```

Without an `/etc/slurm/slurm.conf` this machine becomes a cluster with one node and one partition.
[Configuration](configuration.md) has examples for more than that.

Without root, `systemctl --user enable --now purr` starts a cluster of your own. From source, put
`packaging/systemd/purr-user.service` into `~/.config/systemd/user/purr.service` first, with the full path
of the program in `ExecStart`; and `purr links ~/.local/bin` makes the commands. Memory and
CPU time are limited then as well, but cores are only pinned and GPUs are not fenced off, because
users are not given those controls. `scontrol show node` says what is not enforced.

## Side-by-side trials and automated cutover

The [0.2.2 release](https://github.com/BeeGass/purr/releases/tag/v0.2.2) includes
[`install-coexist.sh`](../install-coexist.sh) and [`install-transition.sh`](../install-transition.sh).
Use the scripts from the tagged source tree or download them into an empty directory
on Linux. Check that both scripts report `OK` before running either one.

```sh
release=https://github.com/BeeGass/purr/releases/download/v0.2.2
curl -fSLO "$release/install-coexist.sh"
curl -fSLO "$release/install-transition.sh"
curl -fSLO "$release/SHA256SUMS"
sha256sum --check --ignore-missing SHA256SUMS
```

| Goal | Start here | Effect |
|---|---|---|
| Try the released CLI | [Private cluster](getting-started.md) | Uses a dedicated runtime directory, state directory and command path. |
| Run both schedulers | `sh install-coexist.sh --version 0.2.2 --user --cpus 8 --mem 16G --gpus 0 --dry-run` | Previews a per-user installation with separate links and a `purr-coexist` service. |
| Move a controller | `sh install-transition.sh --version 0.2.2 --dry-run` | Inspects the local Slurm installation and previews the switch. Review the [transfer checklist](migration-from-slurm.md#transfer-a-slurm-site) before proceeding. |

With the coexistence installer, omit `--dry-run` to install. Plain `squeue`
continues to use the system Slurm. Run `with-purr squeue` or
`with-purr sbatch train.sh` for the trial. To opt in for one shell, source
`~/.local/share/purr/activate` with the default user installation, then use
`purr_deactivate` to switch back. A system installation uses `--system` and
`/etc/purr/activate`. The CPU, memory and GPU limits constrain the capacity
offered by purr. Slurm still makes independent placement decisions.

Both scripts default to the latest published package. `--version` selects a
release, and `--package` selects an existing local artifact. Downloads are
checked against the release's `SHA256SUMS`. Verify a local package yourself.
Use a Linux tarball for a per-user installation. For a history transfer, confirm
that `purr import-slurm --help` works with the Linux binary you plan to use.
The 0.2.0 binary lacks this command.

## Replacing Slurm

These are the manual steps for the released packages. The
[automated path](migration-from-slurm.md#transfer-a-slurm-site) has additional
export and verification steps.

1. **Choose where job ids start.** Old logs are named after job ids, so go on above the last one:
   set `FirstJobId=` in `slurm.conf` to more than what
   `sacct -a -X -n -S now-365days -o JobIDRaw | sort -n | tail -1` prints. It is read at every start and
   only ever raises the next id.

2. **Check the configuration.** `purr check --config /etc/slurm/slurm.conf` lists every setting
   that is not honoured and what follows from that. It ends with 1 if one of them was there to keep
   jobs or the machine from harm. [Compatibility](compatibility.md) has the whole list of
   differences.

3. **Install** the package, without `purr links` and without starting the service. Nothing changes yet.

4. **Switch,** once running jobs are over:

   ```bash
   sudo systemctl disable --now slurmd slurmctld slurmdbd
   sudo purr links /usr/local/bin
   sudo systemctl enable --now purr
   ```

   `/usr/local/bin` comes before `/usr/bin` in the usual `PATH`, so the new commands are found first.
   Scripts that call `/usr/bin/sbatch` by its full path still look for Slurm. Waiting jobs do not move
   over: `scontrol write batch_script JOBID` saves the script of one before the switch, to submit it
   again. purr does not use munge and MariaDB.

5. **Look** at `sinfo`, `scontrol show node` and `journalctl -u purr`.

### Going back

Jobs run on when purr stops, and Slurm would give their cores and GPUs to others. So let them end, or
cancel them, first.

```bash
sudo purr off                                  # or: sudo purr off --drain, and wait
sudo systemctl disable --now purr
for cmd in sbatch srun salloc sattach sbcast squeue scancel sinfo scontrol scrontab strigger \
           sacct sacctmgr sdiag sprio sreport sshare sstat sdebug slurmd slurmrestd; do
    link=/usr/local/bin/$cmd
    if [[ -L "$link" && "$link" -ef "$(command -v purr)" ]]; then
        sudo unlink "$link"
    fi
done
sudo systemctl enable --now slurmctld slurmd slurmdbd
```

purr keeps its state in a directory of its own, `<StateSaveLocation>/purr`, and never writes to
Slurm's files, so Slurm goes on where it stopped.

## Several machines

1. **One key.** On the controller, `purr keygen /etc/purr/cluster.key`. Copy the file to every
   host, owned by root and with mode 0600. Whoever has it can act as any user, like a munge key.

2. **One configuration.** The same `slurm.conf` everywhere, and beside it a `purr.conf` with
   `KeyFile=/etc/purr/cluster.key`.

3. **One service on each host:**

   | Host | Service |
   |---|---|
   | Controller that also runs jobs | `purr.service` |
   | Controller only (standalone or HA) | `purr-ctld.service` |
   | Compute node | `purr-node.service` |
   | Login node, or a workstation that only submits | `purr-login.service` |

Ordinary cluster traffic uses `SlurmctldPort` on the controller and `SlurmdPort`
on the nodes. All hosts connect to the controller. Hosts running `srun` also
connect to the nodes. These connections use Noise tunnels. Plan separately for
[standby replication](design/format-7.md) and [REST listeners](rest.md).

User and group ids have to be the same on all hosts, as with Slurm.

## A laptop

A laptop, or any host that belongs to no cluster, can use a cluster elsewhere with one small file.
Your jobs run there as the user who has your name there, with that user's rights. A Mac is only a
client: it submits and watches jobs, and they run on Linux.

**Only give a peer key to a trusted host.** Anyone who can read it can act as any ordinary
user on the cluster. For individual access, use an account on a cluster login node.

1. **One key** for the two: `purr keygen ~/.config/purr/lab.key`, and a copy of it for the cluster,
   say as `/etc/purr/peers/laptop.key`, owned by root and with mode 0600.

2. **Two files.** On the laptop `~/.config/purr/purr.conf`, where `lab` is the `ClusterName` of the
   cluster and a relative `KeyFile` lies beside this file:

   ```
   PeerCluster=lab Controller=lab.example.org KeyFile=lab.key
   ```

   On the cluster, in its `purr.conf`, a line without `Controller`:

   ```
   PeerCluster=laptop KeyFile=/etc/purr/peers/laptop.key
   ```

   Then restart the daemons of the cluster; they read keys only when they start. Jobs go on
   meanwhile.

3. **Start it:** `purr login &`, or on a Mac with Homebrew `brew services start beegass/purr/purr`.
   Make the commands of Slurm with `purr links DIRECTORY`, and put that directory into your `PATH`.

The laptop has to reach the controller's port (6817), not the nodes. Commands mean the first cluster
of the file that has a `Controller`; further ones are reached with `-M`. Keep in mind:

- A job starts in the directory of the same name on the cluster. Where there is none, say which with
  `--chdir`: the job would start in `/tmp`, and a batch job may fail because its output file cannot
  be made.
- A job gets the environment of your shell, as with Slurm. From a Mac that includes a `HOME` that
  means nothing there, so give your own with `--export=ALL,HOME=/srv/users/you`.
- From a Mac the limits of your shell (`ulimit`) are not passed on unless `--propagate` asks for it.
- You are who you are on the cluster, also if you have another number there: `squeue --me` and `sacct`
  show your jobs. To ask for those of somebody whom your laptop does not know, give their number
  there: `squeue -u 1234`.

## Several clusters

With `-M name`, `-M all` or `SLURM_CLUSTERS` a command turns to other clusters. Every cluster stays
complete by itself. Two that should know each other share a key made for the two of them, and
neither needs the other's cluster key.

1. `purr keygen /etc/purr/peers/west.key`, and copy the file to the hosts of both clusters.
2. In `purr.conf` of the one cluster

   ```
   PeerCluster=west Controller=west-ctl.example.org:6817 KeyFile=/etc/purr/peers/west.key
   ```

   and in that of `west` the same for the other. Without `Controller` the other cluster may use
   this one, but not the other way round.
3. Restart the daemons of both clusters; they read keys only when they start. Jobs go on meanwhile.

Users are matched by name. A user of another cluster has the rights of the local user of that name
and no more, and is never an operator. `root` and the other users of the system, those with an id below
1000, are never let in. Whoever holds the shared key can speak for every other user, in both clusters.

## Windows

purr runs in the Windows Subsystem for Linux (WSL 2), and `purr.exe`, `sbatch.exe`, `squeue.exe` and the
others hand over to it, so that they work in PowerShell and in every other window. In the unpacked
archive:

```powershell
powershell -ExecutionPolicy Bypass -File install.ps1 -Service
```

Open a new PowerShell window to pick up the updated user `PATH`, then try a job.

```powershell
sbatch --wrap "echo hello" --output C:\work\hello.txt
squeue
```

`-Service` runs a cluster of one machine in WSL. Without it only the commands are there, for example
to use a cluster elsewhere. Paths like `C:\work\job.sh` are translated, and variables such as
`SBATCH_PARTITION` are handed on. `PURR_DISTRO` names the Linux distribution if it is not the
default one. If there is no WSL yet, `wsl --install` sets it up.

## Upgrades

Jobs keep running while daemons are replaced, and so do sessions of `srun`.

- **One machine:** install the new package, which restarts the daemon; or replace the program and
  say `systemctl restart purr`.
- **Several machines:** the controller first, then the others in any order. A node that has not been
  upgraded gets no new jobs, but those it has go on, and they are not given up as long as its
  daemon keeps calling. The same holds if a node is upgraded first.
- Sessions of `srun` and `salloc` that were started before the change go on.
  The protocol 6 controller also accepts a [limited set of local requests](#older-local-clients)
  from earlier clients.

When the client has been upgraded but some workers or running job shepherds
still use 0.2.1 or earlier, send files directly with `sbcast --treewidth=off`.
The new tree relay is a separate operation from the controller greeting.
Switch back to the default fan-out of 16 once every forwarder supports it.

Version 0.2.2 reads store formats 1–6 and writes format 7. Take a
[consistent backup](operations.md#disks-and-backups) before the first start.
See [Format 7](design/format-7.md) for rollback and standby replication.

### Older local clients

The 0.2.2 controller accepts the local client greeting for
protocols 1, 2, 3, 4 and 5. Its [compatibility checks](../crates/ctld/src/previous.rs)
are limited to ordinary untied batch submissions, job and accounting
history reads, script reads, cluster and configuration reads, ping,
cancellation, hold and release. The accounting-enabled query is also
available from protocol 2. Requests still go through the current identity,
authorization, site policy and durability checks. New fields do not change
the layout returned to an old client. Before version 3 there is no separate
channel for advisory plugin notes.

Use the current client for other operations, including interactive launch,
subscriptions, job updates, authentication tokens and administration.
A command may use several RPCs. In particular, an older client that submits
a batch and then asks to watch it can receive a version error after a
successful submission. Check the job ID before retrying. A decoded but
unsupported request or an unrepresentable result such as a new scheduling
reason returns a version error. An unrecognized tag or invalid frame can
close the connection before a reply can be encoded. The node protocol, peer
gate and token path still require the current version for new work.

[Process tests](../crates/purr/tests/cluster/upgrades.rs) use the released
executable and four historical development clients against the current
controller. They cover submission, ordinary and filtered listings, node
queries, a held array, cancellation and release. These versions do not
identify arbitrary intermediate builds that used different layouts.
