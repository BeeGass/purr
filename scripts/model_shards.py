"""Partition the full TLC suite and verify the exact set of named verdicts."""

import argparse
import json
import os
import re
import subprocess
import tempfile
from pathlib import Path

__all__ = ["main", "plan", "verify", "verify_report"]

TLA = Path(__file__).resolve().parents[1] / "proof/tla"
# Scheduling hints from CI run 53074670657. Unknown configs always run.
# Each slow configuration gets a runner to itself, regardless of these weights.
SECONDS = {
    "Purr_live_node": 416,
    "Purr_random": 350,
    "Purr_live_srun": 339,
    "Purr_guest": 287,
    "Purr_cutoff": 277,
    "Purr_guest_reboot": 230,
    "Purr_reboot": 147,
    "Purr_live_guest": 119,
    "Purr_tied": 93,
    "Purr_client": 81,
    "Purr_live_suspend": 48,
    "Purr_reboot_client": 32,
    "Purr_wide_two": 24,
}
VERDICT = re.compile(
    r"(\w+)\s+expected\s+(.+?)\s+got\s+(.+?)\s+([\d,]+|-)\s+states\s+(\d+)s"
    r"\s+(?:(without: pass)\s+)?ok"
)


def plan() -> dict[str, dict[str, str]]:
    """Map every configuration and trace to one shard and its required verdict."""
    batches: dict[str, dict[str, str]] = {}
    regular = []
    for cfg in sorted(TLA.glob("*.cfg")):
        if not re.fullmatch(r"[A-Za-z][A-Za-z0-9_]*", cfg.stem):
            raise ValueError(f"invalid TLC configuration name {cfg}")
        lines = cfg.read_text(encoding="utf-8").splitlines()
        if not lines or not lines[0].startswith("\\* expect: "):
            raise ValueError(f"missing expected verdict in {cfg}")
        expected = lines[0].removeprefix("\\* expect: ")
        if not re.fullmatch(r"pass|deadlock|violates \w+", expected):
            raise ValueError(f"unknown verdict in {cfg}")
        if lines[1:2] == [r"\* slow"]:
            batches["slow-" + cfg.stem] = {cfg.stem: expected}
        else:
            regular.append((cfg.stem, expected))
    if not regular:
        raise ValueError("empty configuration inventory")

    # Place the longest searches first, keeping each mutant with its control.
    loads = [0] * 4
    for name, expected in sorted(regular, key=lambda item: -SECONDS.get(item[0], 3)):
        i = loads.index(min(loads))
        batches.setdefault(f"batch-{i}", {})[name] = expected
        loads[i] += SECONDS.get(name, 3)

    traces = {}
    for line in (TLA / "tools/trace.sh").read_text(encoding="utf-8").splitlines():
        if line.strip().startswith("queue_trace "):
            _, mode, name, *_ = line.split()
            if mode == "broken":
                name = "Trace_broken_" + name
            elif mode != "real":
                raise ValueError(f"unrecognized trace request {line}")
            if name in traces:
                raise ValueError(f"duplicate trace {name}")
            traces[name] = "accepted" if mode == "real" else "rejected"
    if len(traces) != 15 or list(traces.values()).count("accepted") != 3:
        raise ValueError("expected 3 real and 12 broken trace checks")
    batches["traces"] = traces
    names = [name for checks in batches.values() for name in checks]
    if len(names) != len(set(names)):
        raise ValueError("a case occurs more than once in the plan")
    return batches


def verify_report(checks: dict[str, str], text: str) -> None:
    """Require one matching result per case and a passing control per mutant."""
    missing = set(checks)
    for line in text.splitlines():
        if not line or line == f"{len(checks)} checks, 0 not as expected":
            continue
        result = VERDICT.fullmatch(line)
        if not result:
            raise ValueError(f"failed or malformed verdict: {line}")
        name, expected, observed, states, _, control = result.groups()
        if name not in missing:
            raise ValueError(f"unexpected or duplicate verdict for {name}")
        if expected != checks[name] or observed != expected:
            raise ValueError(f"wrong verdict for {name}: {line}")
        if expected in {"pass", "accepted"} and (
            states == "-" or int(states.replace(",", "")) < 1
        ):
            raise ValueError(f"missing state count for {name}")
        if ("_mutant_" in name) != bool(control):
            raise ValueError(f"wrong control for {name}: {line}")
        missing.remove(name)
    if missing:
        raise ValueError(f"missing verdicts: {sorted(missing)}")


def verify(directory: Path) -> None:
    """Rebuild the plan from this checkout and audit every shard's output."""
    batches = plan()
    files = {p.name for p in directory.iterdir()}
    wanted = {f"{key}.txt" for key in batches}
    if files != wanted:
        raise ValueError(
            f"missing {sorted(wanted - files)}, extra {sorted(files - wanted)}"
        )
    for key, cases in batches.items():
        verify_report(cases, (directory / f"{key}.txt").read_text(encoding="utf-8"))
    count = sum(map(len, batches.values()))
    controls = sum("_mutant_" in name for cases in batches.values() for name in cases)
    print(
        f"Full suite passed: {count - 15} configurations, {controls} controls, 15 traces."
    )


def _run(key: str, path: Path) -> None:
    cases = plan()[key]
    with tempfile.TemporaryDirectory() as work:
        args = (
            [TLA / "tools/trace.sh", work]
            if key == "traces"
            else [TLA / "check.sh", *cases]
        )
        # The full gate reruns all TLC checks. Only Cargo build products may be reused.
        env = dict(
            os.environ,
            TLA_CACHE_DIR="",
            TLA_NO_CACHE="1",
            TRACES="300",
            TLC_WORKERS="4" if key.startswith("slow-") else "1",
        )
        with path.open("w", encoding="utf-8") as output:
            result = subprocess.run(args, env=env, stdout=output, check=False)
        text = path.read_text(encoding="utf-8")
        print(text, end="")
        result.check_returncode()
        verify_report(cases, text)


def main() -> None:
    """Emit the Actions matrix, run one shard, or audit all downloaded verdicts."""
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("matrix")
    run = commands.add_parser("run")
    run.add_argument("shard")
    run.add_argument("output", type=Path)
    commands.add_parser("verify").add_argument("reports", type=Path)
    args = parser.parse_args()
    if args.command == "matrix":
        print(json.dumps(list(plan())))
    elif args.command == "run":
        _run(args.shard, args.output)
    else:
        verify(args.reports)


if __name__ == "__main__":
    main()
