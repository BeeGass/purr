"""Replay consecutive Sunday and Monday records, scoring Monday only."""

import argparse
import csv
import hashlib
import json
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

__all__ = ["main"]


def _run(binary, root, label, record):
    source = root / f"{label}.csv"
    content = source.read_bytes()
    if hashlib.sha256(content).hexdigest() != record["sha256"]:
        raise ValueError(f"{label} source digest mismatch")
    times = [int(row[0]) for row in list(csv.reader(content.decode("ascii").splitlines()))[1:]]
    first = record["first_scored"]
    if (not 0 < first < len(times) or record["warmup_jobs"] != first
            or len(times) != record["jobs"] or len(times) - first != record["scored_jobs"]
            or not times[first - 1] < record["score_begin_s"] <= times[first]
            or times[-1] >= record["score_end_s"]):
        raise ValueError(f"{label} invalid warm-up boundary")
    result = subprocess.run(
        [binary, "warm", source, "9856", str(first), label],
        check=True, text=True, stdout=subprocess.PIPE,
    )
    lines = result.stdout.splitlines()
    if len(lines) != 7:
        raise ValueError(f"{label} incomplete policy sweep")
    print(f"Checked {label} with {first} warm-up and {len(times) - first} scored jobs", file=sys.stderr)
    return lines


def main() -> None:
    """Execute each validated window once and preserve calendar order."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("warm", type=Path)
    parser.add_argument("--parallel", type=int, choices=range(1, 9), default=1)
    args = parser.parse_args()
    audit = json.loads((args.warm / "audit.json").read_text(encoding="utf-8"))
    with ThreadPoolExecutor(max_workers=args.parallel) as pool:
        pending = []
        for year in ("2024", "2025"):
            for quarter in range(1, 5):
                name = f"{year}-q{quarter}"
                window = audit["years"][year]["windows"][name]
                pending.append(pool.submit(_run, args.binary.resolve(), args.warm, name, window))
        results = [job.result() for job in pending]
    print(results[0][0])
    for rows in results:
        if results[0][0] != rows[0]:
            raise ValueError("inconsistent trace schema")
        print("\n".join(rows[1:]))


if __name__ == "__main__":
    main()
