#!/usr/bin/env python3
"""Private Slurm 25.11 vs purr differential CLI runner (strict clean-room).

Launches isolated private `slurmctld` + `slurmd` and `purr daemon` directly in
ephemeral temporary directories on free loopback ports without invoking shell
adapter scripts or recursive shell removal commands.
"""

from __future__ import annotations

import argparse
import contextlib
import json
import os
import pwd
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, IO

__all__ = [
    "Instance",
    "evaluate_case",
    "load_cases",
    "main",
    "make_instances",
    "normalize_text",
    "pick_free_port",
    "remove_tree_safe",
]

REPO_ROOT = Path(__file__).resolve().parents[2]
CASES_ROOT = Path(__file__).resolve().parent / "cases"
CLUSTER_NAME = "purrbench"
PARTITION_NAME = "benchq"
NODE_NAME = "bench1"
NODE_CPUS = 4
NODE_MEM_MB = 4096


def pick_free_port() -> int:
    """Bind an ephemeral loopback TCP port and return its number."""
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def remove_tree_safe(path: Path) -> None:
    """Remove a directory tree bottom-up using unlink/rmdir without following symlinks."""
    if path.is_symlink() or path.is_file():
        with contextlib.suppress(FileNotFoundError, OSError):
            path.unlink()
        return
    if not path.exists():
        return
    for dirpath, dirnames, filenames in os.walk(path, topdown=False, followlinks=False):
        parent = Path(dirpath)
        for filename in filenames:
            with contextlib.suppress(FileNotFoundError, OSError):
                (parent / filename).unlink()
        for dirname in dirnames:
            sub = parent / dirname
            with contextlib.suppress(FileNotFoundError, OSError):
                if sub.is_symlink():
                    sub.unlink()
                else:
                    sub.rmdir()
    with contextlib.suppress(FileNotFoundError, OSError):
        path.rmdir()


def _find_binary(name: str, fallback: str) -> str | None:
    found = shutil.which(name)
    if found:
        return found
    candidate = Path(fallback)
    if candidate.is_file() and os.access(candidate, os.X_OK):
        return str(candidate)
    return None


def _short_runtime_parent(tmp: Path) -> Path:
    runtime = Path(f"/run/user/{os.getuid()}")
    if runtime.is_dir() and os.access(runtime, os.W_OK | os.X_OK):
        return runtime
    return tmp


def _terminate_group(proc: subprocess.Popen[bytes], wait_s: float = 10.0) -> None:
    if proc.poll() is not None:
        return
    with contextlib.suppress(ProcessLookupError, PermissionError, OSError):
        os.killpg(proc.pid, signal.SIGTERM)
    deadline = time.monotonic() + wait_s
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            return
        time.sleep(0.05)
    with contextlib.suppress(ProcessLookupError, PermissionError, OSError):
        os.killpg(proc.pid, signal.SIGKILL)
    with contextlib.suppress(subprocess.TimeoutExpired, OSError):
        proc.wait(timeout=2.0)


def normalize_text(text: str, *, tmp_root: str, normalize_job_ids: bool = False) -> str:
    """Normalize ephemeral paths, timestamps, and optional numeric job identifiers."""
    out = text.replace("\r\n", "\n")
    out = out.replace(tmp_root, "<TMP>")
    out = re.sub(r"\b\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\b", "<TS>", out)
    if normalize_job_ids:
        out = re.sub(r"\bSubmitted batch job \d+\b", "Submitted batch job <JOBID>", out)
        out = re.sub(r"\b\d+(?=_\[\d+-\d+\])", "<JOBID>", out)
        out = re.sub(r"\b\d+(?:\.\d+)?\b", "<NUM>", out)
    return out.strip()


@dataclass
class Instance:
    """Isolated standalone scheduler instance managed directly in Python."""

    name: str
    root: Path
    short_dir: Path
    run_dir: Path
    bin_dir: Path
    ctld_port: int
    node_port: int
    user: str
    env: dict[str, str]
    purr_bin: Path | None = None
    slurmctld_bin: str | None = None
    slurmd_bin: str | None = None
    owns_run_dir: bool = False
    procs: list[subprocess.Popen[bytes]] = field(default_factory=list)
    log_files: list[IO[bytes]] = field(default_factory=list)

    @property
    def conf_path(self) -> Path:
        """Path to this instance's isolated `slurm.conf`."""
        return self.root / "etc" / "slurm.conf"

    def _prepare_dirs(self) -> None:
        for sub in ("etc", "state", "spool", "log", "run"):
            target = self.root / sub
            target.mkdir(parents=True, exist_ok=True)
        os.chmod(self.root / "state", 0o700)

    def _write_slurm_conf(self) -> None:
        host = socket.gethostname().split(".")[0] or "localhost"
        lines = [
            f"ClusterName={CLUSTER_NAME}",
            f"SlurmctldHost={host}(127.0.0.1)",
            f"SlurmctldPort={self.ctld_port}",
            f"SlurmdPort={self.node_port}",
            f"SlurmUser={self.user}",
            f"SlurmdUser={self.user}",
            "AuthType=auth/munge",
            "CredType=cred/munge",
            f"StateSaveLocation={self.root / 'state'}",
            f"SlurmdSpoolDir={self.short_dir / 'spool' / '%n'}",
            f"SlurmctldPidFile={self.root / 'run' / 'slurmctld.pid'}",
            f"SlurmdPidFile={self.root / 'run' / 'slurmd.%n.pid'}",
            f"SlurmctldLogFile={self.root / 'log' / 'slurmctld.log'}",
            f"SlurmdLogFile={self.root / 'log' / 'slurmd.%n.log'}",
            "SlurmctldDebug=info",
            "SlurmdDebug=info",
            "ProctrackType=proctrack/linuxproc",
            "TaskPlugin=task/none",
            "JobAcctGatherType=jobacct_gather/none",
            "SchedulerType=sched/backfill",
            "SelectType=select/cons_tres",
            "SelectTypeParameters=CR_Core_Memory",
            "SlurmdParameters=config_overrides",
            "MpiDefault=none",
            "ReturnToService=2",
            "MaxJobCount=50000",
            "SchedulerParameters=bf_interval=1,batch_sched_delay=0",
            "Epilog=/usr/bin/true",
            (
                f"NodeName={NODE_NAME} NodeHostname={host} NodeAddr=127.0.0.1 "
                f"Port={self.node_port} CPUs={NODE_CPUS} Sockets=1 CoresPerSocket={NODE_CPUS} ThreadsPerCore=1 "
                f"RealMemory={NODE_MEM_MB} State=UNKNOWN"
            ),
            (
                f"PartitionName={PARTITION_NAME} Nodes=ALL Default=YES DefMemPerCPU=1536 "
                "DefaultTime=01:00:00 MaxTime=3-00:00:00 State=UP"
            ),
        ]
        self.conf_path.write_text("\n".join(lines) + "\n", encoding="utf-8")
        (self.root / "etc" / "cgroup.conf").write_text("CgroupPlugin=disabled\n", encoding="utf-8")

    def _write_purr_conf(self) -> None:
        lines = [
            f"ClusterName={CLUSTER_NAME}",
            "SlurmctldHost=localhost",
            f"SlurmctldPort={self.ctld_port}",
            f"SlurmdPort={self.node_port}",
            f"SlurmUser={self.user}",
            f"StateSaveLocation={self.root / 'state'}",
            f"SlurmdSpoolDir={self.root / 'spool' / '%n'}",
            "SelectType=select/cons_tres",
            "SelectTypeParameters=CR_Core_Memory",
            "ReturnToService=2",
            "MaxJobCount=50000",
            (
                f"NodeName={NODE_NAME} NodeAddr=127.0.0.1 "
                f"CPUs={NODE_CPUS} Sockets=1 CoresPerSocket={NODE_CPUS} ThreadsPerCore=1 "
                f"RealMemory={NODE_MEM_MB} State=UNKNOWN"
            ),
            (
                f"PartitionName={PARTITION_NAME} Nodes=ALL Default=YES DefMemPerCPU=1536 "
                "DefaultTime=01:00:00 MaxTime=3-00:00:00 State=UP"
            ),
        ]
        self.conf_path.write_text("\n".join(lines) + "\n", encoding="utf-8")

    def _daemon_env(self) -> dict[str, str]:
        env = {
            "HOME": self.env["HOME"],
            "USER": self.user,
            "LOGNAME": self.user,
            "PATH": "/usr/bin:/bin",
            "LC_ALL": "C",
            "SLURM_CONF": str(self.conf_path),
        }
        xdg = self.env.get("XDG_RUNTIME_DIR")
        if xdg:
            env["XDG_RUNTIME_DIR"] = xdg
        return env

    def _spawn(self, argv: list[str], log_path: Path) -> subprocess.Popen[bytes]:
        handle = log_path.open("ab")
        self.log_files.append(handle)
        proc = subprocess.Popen(
            argv,
            stdin=subprocess.DEVNULL,
            stdout=handle,
            stderr=subprocess.STDOUT,
            cwd=str(self.root),
            env=self._daemon_env(),
            start_new_session=True,
        )
        self.procs.append(proc)
        return proc

    def _wait_slurm_ready(self) -> None:
        deadline = time.monotonic() + 30.0
        while time.monotonic() < deadline:
            if self.procs and self.procs[0].poll() is not None:
                raise RuntimeError(f"slurmctld exited early, see {self.root / 'log'}")
            ping = self.run_cmd(["scontrol", "ping"], timeout=5)
            if ping["returncode"] == 0 and "is UP" in ping["stdout"]:
                break
            time.sleep(0.1)
        else:
            raise RuntimeError(f"slurmctld did not answer, see {self.root / 'log' / 'slurmctld.log'}")

        if not self.slurmd_bin:
            raise RuntimeError("slurmd binary path missing")
        self._spawn(
            [self.slurmd_bin, "-D", "-f", str(self.conf_path), "-N", NODE_NAME],
            self.root / "log" / f"slurmd.{NODE_NAME}.out",
        )
        deadline = time.monotonic() + 30.0
        while time.monotonic() < deadline:
            if len(self.procs) > 1 and self.procs[1].poll() is not None:
                raise RuntimeError(f"slurmd exited early, see {self.root / 'log'}")
            sinfo = self.run_cmd(["sinfo", "-h", "-N", "-o", "%T"], timeout=5)
            if sinfo["returncode"] == 0 and sinfo["stdout"].strip() == "idle":
                return
            time.sleep(0.1)
        detail = self.run_cmd(["sinfo", "-h", "-N", "-o", "%N %T %E"], timeout=5)
        raise RuntimeError(f"slurm nodes not idle: {detail['stdout']} {detail['stderr']}")

    def _wait_purr_ready(self) -> None:
        deadline = time.monotonic() + 15.0
        while time.monotonic() < deadline:
            if self.procs and self.procs[0].poll() is not None:
                raise RuntimeError(f"purr daemon exited early, see {self.root / 'log' / 'daemon.log'}")
            sinfo = self.run_cmd(["sinfo", "-h", "-N", "-o", "%T"], timeout=5)
            state = sinfo["stdout"].strip() if sinfo["returncode"] == 0 else ""
            if state == "idle":
                return
            if state.startswith("drain"):
                reason = self.run_cmd(["sinfo", "-h", "-N", "-o", "%E"], timeout=5)
                raise RuntimeError(f"purr node drained: {reason['stdout']} {reason['stderr']}")
            time.sleep(0.05)
        raise RuntimeError(f"purr daemon did not answer, see {self.root / 'log' / 'daemon.log'}")

    def up(self) -> None:
        """Create isolated config/state directories and launch the daemon(s)."""
        self._prepare_dirs()
        self.env["SLURM_CONF"] = str(self.conf_path)
        self.env["BENCH_PARTITION"] = PARTITION_NAME
        self.env["BENCH_ROOT"] = str(self.root)
        self.env["BENCH_NODES"] = "1"
        self.env["BENCH_NODE_CPUS"] = str(NODE_CPUS)

        if self.name == "slurm":
            if self.short_dir.exists() and not self.short_dir.is_symlink():
                raise RuntimeError(f"{self.short_dir} exists and is not a symlink")
            if self.short_dir.is_symlink():
                self.short_dir.unlink()
            self.short_dir.symlink_to(self.root)
            self._write_slurm_conf()
            if not self.slurmctld_bin:
                raise RuntimeError("slurmctld binary path missing")
            self._spawn(
                [self.slurmctld_bin, "-D", "-f", str(self.conf_path)],
                self.root / "log" / "slurmctld.out",
            )
            self._wait_slurm_ready()
        elif self.name == "purr":
            self.run_dir.mkdir(parents=True, exist_ok=True)
            self.env["PURR_RUN_DIR"] = str(self.run_dir)
            self._write_purr_conf()
            if self.purr_bin is None:
                raise RuntimeError("purr binary path missing")
            self._spawn(
                [
                    str(self.purr_bin),
                    "daemon",
                    f"--config={self.conf_path}",
                    f"--run-dir={self.run_dir}",
                    f"--name={NODE_NAME}",
                ],
                self.root / "log" / "daemon.log",
            )
            self._wait_purr_ready()
        else:
            raise RuntimeError(f"unknown instance kind: {self.name}")

    def down(self) -> None:
        """Cancel running jobs cleanly, stop owned daemons, and unlink ephemeral state."""
        if self.conf_path.is_file() and any(proc.poll() is None for proc in self.procs):
            with contextlib.suppress(subprocess.TimeoutExpired, OSError):
                self.run_cmd(
                    ["scancel", "-p", PARTITION_NAME, "--state=RUNNING"],
                    timeout=10,
                )
        for proc in reversed(self.procs):
            _terminate_group(proc)
        self.procs.clear()
        for handle in self.log_files:
            with contextlib.suppress(OSError):
                handle.close()
        self.log_files.clear()
        if self.name == "slurm" and self.short_dir.is_symlink():
            with contextlib.suppress(FileNotFoundError, OSError):
                self.short_dir.unlink()
        if self.owns_run_dir:
            remove_tree_safe(self.run_dir)

    def run_cmd(self, argv: list[str], stdin: str = "", timeout: int = 20) -> dict[str, Any]:
        """Run a client CLI command against this instance and capture its outputs."""
        cmd = [str(self.bin_dir / argv[0]), *argv[1:]]
        run_env = dict(self.env)
        run_env["PATH"] = f"{self.bin_dir}:/usr/bin:/bin"
        res = subprocess.run(
            cmd,
            input=stdin,
            env=run_env,
            capture_output=True,
            text=True,
            timeout=timeout,
            check=False,
        )
        return {
            "returncode": res.returncode,
            "stdout": res.stdout,
            "stderr": res.stderr,
        }


def make_instances(purr_bin: Path, tmp: Path) -> tuple[Instance, Instance]:
    """Allocate distinct ephemeral ports and build isolated Slurm and purr instances."""
    slurm_port = pick_free_port()
    slurmd_port = pick_free_port()
    purr_port = pick_free_port()
    purr_node_port = pick_free_port()
    while len({slurm_port, slurmd_port, purr_port, purr_node_port, 6817, 6818, 6819}) < 7:
        slurm_port = pick_free_port()
        slurmd_port = pick_free_port()
        purr_port = pick_free_port()
        purr_node_port = pick_free_port()

    links = tmp / "purr-links"
    links.mkdir(parents=True, exist_ok=True)
    subprocess.run([str(purr_bin), "links", str(links)], check=True, timeout=15)

    slurmctld_bin = _find_binary("slurmctld", "/usr/sbin/slurmctld")
    slurmd_bin = _find_binary("slurmd", "/usr/sbin/slurmd")
    if not slurmctld_bin or not slurmd_bin:
        raise RuntimeError("Slurm 25.11 binaries (slurmctld/slurmd) not found on this host")

    user = pwd.getpwuid(os.getuid()).pw_name
    slurm_root = tmp / "slurm-private"
    purr_root = tmp / "purr-private"
    short_parent = _short_runtime_parent(tmp)
    tag = f"{os.getpid()}"
    slurm_short = short_parent / f"purr-ds-{tag}"
    purr_run = short_parent / f"purr-dp-{tag}" if short_parent != tmp else tmp / "pr"

    base_env = {
        "HOME": str(tmp),
        "USER": user,
        "LOGNAME": user,
        "PATH": "/usr/bin:/bin",
        "LC_ALL": "C",
        "XDG_RUNTIME_DIR": os.environ.get("XDG_RUNTIME_DIR", str(tmp)),
    }
    slurm_inst = Instance(
        name="slurm",
        root=slurm_root,
        short_dir=slurm_short,
        run_dir=slurm_root,
        bin_dir=Path("/usr/bin"),
        ctld_port=slurm_port,
        node_port=slurmd_port,
        user=user,
        env=dict(base_env),
        slurmctld_bin=slurmctld_bin,
        slurmd_bin=slurmd_bin,
        owns_run_dir=False,
    )
    purr_inst = Instance(
        name="purr",
        root=purr_root,
        short_dir=purr_run,
        run_dir=purr_run,
        bin_dir=links,
        ctld_port=purr_port,
        node_port=purr_node_port,
        user=user,
        env=dict(base_env),
        purr_bin=purr_bin,
        owns_run_dir=short_parent != tmp,
    )
    return slurm_inst, purr_inst


def load_cases(selected: list[str] | None, smoke: bool) -> list[dict[str, Any]]:
    """Load differential CLI case definitions from the requested corpora."""
    if smoke:
        return [
            {
                "id": "smoke-sinfo-idle",
                "corpus": "smoke",
                "argv": ["sinfo", "-Nh", "-o", "%N %T"],
                "expected": "exact_match",
            },
            {
                "id": "smoke-srun-true",
                "corpus": "smoke",
                "argv": ["srun", "true"],
                "expected": "exact_match",
            },
            {
                "id": "smoke-sbatch-wrap",
                "corpus": "smoke",
                "argv": ["sbatch", "--wrap=/bin/true"],
                "normalize_job_ids": True,
                "expected": "exact_match",
            },
        ]
    corpora = selected or sorted(p.name for p in CASES_ROOT.iterdir() if p.is_dir())
    cases: list[dict[str, Any]] = []
    for name in corpora:
        case_file = CASES_ROOT / name / "cases.json"
        if not case_file.is_file():
            raise FileNotFoundError(f"missing corpus file: {case_file}")
        loaded = json.loads(case_file.read_text(encoding="utf-8"))
        for entry in loaded:
            entry.setdefault("corpus", name)
            cases.append(entry)
    return cases


def evaluate_case(
    case: dict[str, Any],
    slurm: Instance,
    purr: Instance,
    tmp_root: str,
) -> dict[str, Any]:
    """Execute one case against both Slurm and purr and classify the result."""
    argv = list(case["argv"])
    stdin = case.get("stdin", "")
    norm_ids = bool(case.get("normalize_job_ids", False))
    s_res = slurm.run_cmd(argv, stdin=stdin)
    p_res = purr.run_cmd(argv, stdin=stdin)

    if case.get("check_exit_only"):
        matched = s_res["returncode"] == p_res["returncode"]
    else:
        s_out = normalize_text(s_res["stdout"], tmp_root=tmp_root, normalize_job_ids=norm_ids)
        p_out = normalize_text(p_res["stdout"], tmp_root=tmp_root, normalize_job_ids=norm_ids)
        if case.get("compare_stderr", False):
            s_err = normalize_text(s_res["stderr"], tmp_root=tmp_root, normalize_job_ids=norm_ids)
            p_err = normalize_text(p_res["stderr"], tmp_root=tmp_root, normalize_job_ids=norm_ids)
        else:
            s_err = p_err = ""
        matched = (s_res["returncode"] == p_res["returncode"]) and (s_out == p_out) and (s_err == p_err)

    declared = case.get("expected", "exact_match")
    if matched:
        status = "exact_match"
    elif declared == "deliberate_diff" and case.get("rationale_ref"):
        status = "deliberate_diff"
    elif declared == "known_gap" and case.get("owner"):
        status = "known_gap"
    else:
        status = "unclassified_diff"

    return {
        "id": case["id"],
        "corpus": case["corpus"],
        "argv": argv,
        "status": status,
        "expected": declared,
        "rationale_ref": case.get("rationale_ref"),
        "owner": case.get("owner"),
        "slurm": s_res,
        "purr": p_res,
    }


def main() -> int:
    """CLI entrypoint for the standalone differential test harness."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--purr", type=Path, default=None, help="Path to purr release binary")
    parser.add_argument("--corpus", action="append", help="Corpus directory under tests/slurm-diff/cases")
    parser.add_argument("--smoke", action="store_true", help="Run minimal smoke cases")
    parser.add_argument("--verify-zero-unclassified", action="store_true")
    parser.add_argument("--out", type=Path, default=None, help="Write JSON report here")
    args = parser.parse_args()

    purr_bin = args.purr
    if purr_bin is None:
        cargo_target = os.environ.get("CARGO_TARGET_DIR")
        candidates = []
        if cargo_target:
            candidates.append(Path(cargo_target) / "release" / "purr")
        candidates.append(REPO_ROOT / "target" / "release" / "purr")
        purr_bin = next((c for c in candidates if c.is_file() and os.access(c, os.X_OK)), None)
    if purr_bin is None or not purr_bin.is_file():
        print(
            "ERROR: purr release binary not found; build with cargo build --release -p purr or pass --purr",
            file=sys.stderr,
        )
        return 2
    purr_bin = purr_bin.resolve()
    if _find_binary("slurmctld", "/usr/sbin/slurmctld") is None:
        print(
            "ERROR: Slurm 25.11 binaries (/usr/sbin/slurmctld) not found on this host",
            file=sys.stderr,
        )
        return 3

    cases = load_cases(args.corpus, args.smoke)
    tmp = Path(tempfile.mkdtemp(prefix="purr-slurm-diff."))
    slurm, purr = make_instances(purr_bin, tmp)
    results: list[dict[str, Any]] = []
    started = time.time()
    try:
        slurm.up()
        purr.up()
        for case in cases:
            results.append(evaluate_case(case, slurm, purr, str(tmp)))
    finally:
        purr.down()
        slurm.down()
        remove_tree_safe(tmp)

    counts: dict[str, int] = {}
    for row in results:
        counts[row["status"]] = counts.get(row["status"], 0) + 1
    report = {
        "purr_binary": str(purr_bin),
        "elapsed_s": round(time.time() - started, 3),
        "counts": counts,
        "cases": results,
    }
    text = json.dumps(report, indent=2)
    if args.out is not None:
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(text + "\n", encoding="utf-8")
    print(f"SLURM_DIFF: total={len(results)} counts={counts}")
    for row in results:
        if row["status"] == "unclassified_diff":
            print(
                f"  UNCLASSIFIED {row['id']}: slurm={row['slurm']} purr={row['purr']}",
                file=sys.stderr,
            )
    if args.verify_zero_unclassified or args.smoke:
        return 0 if counts.get("unclassified_diff", 0) == 0 else 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
