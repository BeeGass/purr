"""Build eight paired two-day Frontier inputs without publishing job records.

Run python3 -B bench/controllers/warm.py DIRECTORY with the original two
JSSPP archives (see frontier.py). Optionally pass --reference DIRECTORY/frontier
to require exact agreement with the earlier Monday and prefix extractions.
Replay each CSV once from the start. Score only jobs at or after the zero-based
first_scored index. Keep running and pending warm-up jobs at midnight.
"""

import argparse
import datetime as dt
import hashlib
import json
import os
import tempfile
from pathlib import Path

import frontier

__all__ = ["main"]


def _year(root: Path, output: Path, year: int, reference: Path | None) -> dict:
    mondays = frontier._mondays(year)
    days = set(mondays) | {day - 1 for day in mondays}
    summary, submissions, rows = frontier._read_days(root, year, days)
    original = None
    if reference is not None:
        audit = json.loads((reference / "audit.json").read_text(encoding="utf-8"))
        original = audit["years"][str(year)]
        if original["archive_sha256"] != summary["archive_sha256"] or audit["capacity"] != frontier.CAPACITY:
            raise ValueError(f"reference source mismatch for {year}")

    windows = {}
    for day, label in mondays.items():
        sunday, monday = rows[day - 1], rows[day]
        if not sunday or len(monday) < frontier.WINDOW:
            raise ValueError(f"insufficient warm-up or scored jobs in {label}")
        # Rebase the pair once. Rebasing each day independently would erase
        # the submission gap across midnight and reorder the replay.
        start = sunday[0][0]
        midnight = day * frontier.DAY - start
        data = frontier._csv_bytes(sunday + monday)
        measured = frontier._csv_bytes(monday)
        prefix = frontier._csv_bytes(monday[:frontier.WINDOW])
        day_digest = hashlib.sha256(measured).hexdigest()
        prefix_digest = hashlib.sha256(prefix).hexdigest()
        date = dt.date(year, 1, 1) + dt.timedelta(days=day)
        name = f"{label}.csv"
        if reference is not None and original is not None:
            expected = original["windows"][label]
            if (
                expected["date_utc"] != date.isoformat()
                or expected["day_valid_jobs"] != len(monday)
                or expected["day_submitted"] != submissions[day]
                or expected["day_sha256"] != day_digest
                or expected["sha256"] != prefix_digest
                or (reference / "days" / name).read_bytes() != measured
                or (reference / name).read_bytes() != prefix
            ):
                raise ValueError(f"reference workload mismatch for {label}")

        (output / name).write_bytes(data)
        windows[label] = {
            "warmup_date_utc": (date - dt.timedelta(days=1)).isoformat(),
            "date_utc": date.isoformat(),
            "warmup_submitted": submissions[day - 1],
            "day_submitted": submissions[day],
            "warmup_jobs": len(sunday),
            "first_scored": len(sunday),
            "scored_jobs": len(monday),
            "jobs": len(sunday) + len(monday),
            "score_begin_s": midnight,
            "score_end_s": midnight + frontier.DAY,
            "day_node_seconds": sum(r[1] * r[3] for r in monday),
            "sha256": hashlib.sha256(data).hexdigest(),
            "day_sha256": day_digest,
            "prefix_sha256": prefix_digest,
        }
    return {**summary, "windows": windows}


def main() -> None:
    """Create the full set atomically in a new warm/ directory."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path, help="private directory containing both ZIPs")
    parser.add_argument("--reference", type=Path, help="prior frontier/ extraction to compare")
    args = parser.parse_args()
    root = args.directory
    os.umask(0o077)
    target = root / "warm"
    if target.exists():
        parser.error(f"choose a fresh directory, {target} already exists")
    with tempfile.TemporaryDirectory(dir=root) as tmp:
        stage = Path(tmp)
        audit = {
            "capacity": frontier.CAPACITY,
            "selection": "Sunday warm-up, then all valid Monday submissions on the original eight UTC dates",
            "first_scored": "Zero-based job index. Times use the first valid Sunday submission as zero.",
            "reference_checked": args.reference is not None,
            "years": {year: _year(root, stage, year, args.reference) for year in frontier.ARCHIVES},
        }
        (stage / "audit.json").write_text(json.dumps(audit, indent=2) + "\n", encoding="utf-8")
        stage.rename(target)
    print(f"{target}: {len(frontier.ARCHIVES) * 4} two-day windows, {frontier.CAPACITY} nominal nodes")


if __name__ == "__main__":
    main()
