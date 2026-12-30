#!/usr/bin/env python3
"""Private Slurm 25.11 vs purr differential CLI runner (strict clean-room).

Reuses bench/adapter-slurm.sh and bench/adapter-purr.sh on ephemeral free ports
and isolated temporary directories so live host Slurm services are never touched.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parents[2]
CASES_ROOT = Path(__file__).resolve().parent / "cases"
ADAPTER_SLURM = REPO_ROOT / "bench" / "adapter-slurm.sh"
ADAPTER_PURR = REPO_ROOT / "bench" / "adapter-purr.sh"


def pick_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return int(sock.getsockname()[1])


def normalize_text(text: str, *, tmp_root: str, normalize_job_ids: bool = False) -> str:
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
    name: str
    adapter: Path
    root: Path
    short_dir: Path
    run_dir: Path
    bin_dir: Path
    env: dict[str, str]

    def up(self) -> None:
        res = subprocess.run(
            ["bash", str(self.adapter), "up"],
            env=self.env,
            capture_output=True,
            text=True,
            timeout=60,
            check=False,
        )
        if res.returncode != 0:
            raise RuntimeError(f"{self.name} adapter up failed:\n{res.stdout}\n{res.stderr}")
        env_res = subprocess.run(
            ["bash", str(self.adapter), "client-env"],
            env=self.env,
            capture_output=True,
            text=True,
            timeout=15,
            check=True,
        )
        for line in env_res.stdout.splitlines():
            if line.startswith("export ") and "=" in line:
                key, val = line[len("export ") :].split("=", 1)
                self.env[key] = val.strip("'\"")
        if self.name == "purr":
            self.env["PURR_RUN_DIR"] = str(self.run_dir)

    def down(self) -> None:
        subprocess.run(
            ["bash", str(self.adapter), "down"],
            env=self.env,
            capture_output=True,
            text=True,
            timeout=30,
            check=False,
        )

    def run_cmd(self, argv: list[str], stdin: str = "", timeout: int = 20) -> dict[str, Any]:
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

    slurm_root = tmp / "slurm-private"
    purr_root = tmp / "purr-private"
    slurm_short = tmp / "ps"
    purr_run = tmp / "pr"

    base_env = {
        "HOME": str(tmp),
        "USER": os.environ.get("USER", "nobody"),
        "LOGNAME": os.environ.get("LOGNAME", os.environ.get("USER", "nobody")),
        "PATH": "/usr/bin:/bin",
        "LC_ALL": "C",
        "XDG_RUNTIME_DIR": os.environ.get("XDG_RUNTIME_DIR", str(tmp)),
    }
    slurm_env = {
        **base_env,
        "BENCH_ROOT": str(slurm_root),
        "BENCH_SHORT": str(slurm_short),
        "BENCH_CTLD_PORT": str(slurm_port),
        "BENCH_SLURMD_PORT_BASE": str(slurmd_port - 1),
        "BENCH_NODE_CPUS": "4",
        "BENCH_NODE_MEM": "4096",
        "BENCH_PROFILE": "tuned",
    }
    purr_env = {
        **base_env,
        "BENCH_ROOT": str(purr_root),
        "BENCH_LINKS": str(links),
        "BENCH_CTLD_PORT": str(purr_port),
        "BENCH_SLURMD_PORT_BASE": str(purr_node_port - 1),
        "BENCH_NODE_CPUS": "4",
        "BENCH_NODE_MEM": "4096",
    }
    slurm_inst = Instance("slurm", ADAPTER_SLURM, slurm_root, slurm_short, slurm_root, Path("/usr/bin"), slurm_env)
    purr_inst = Instance("purr", ADAPTER_PURR, purr_root, purr_run, Path(f"/run/user/{os.getuid()}/purr-bench"), links, purr_env)
    return slurm_inst, purr_inst


def load_cases(selected: list[str] | None, smoke: bool) -> list[dict[str, Any]]:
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
        print("ERROR: purr release binary not found; build with cargo build --release -p purr or pass --purr", file=sys.stderr)
        return 2
    if shutil.which("slurmctld") is None and not Path("/usr/sbin/slurmctld").is_file():
        print("ERROR: Slurm 25.11 binaries (/usr/sbin/slurmctld) not found on this host", file=sys.stderr)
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
        shutil.rmtree(tmp, ignore_errors=True)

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
            print(f"  UNCLASSIFIED {row['id']}: slurm={row['slurm']} purr={row['purr']}", file=sys.stderr)
    if args.verify_zero_unclassified or args.smoke:
        return 0 if counts.get("unclassified_diff", 0) == 0 else 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
