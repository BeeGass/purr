"""Prepare eight full-day Frontier replays plus their first 256 valid jobs.

Download frontier-2024.zip and frontier-2025.zip from
https://www.jsspp.org/workload/index.php?page=frontier25 into a private
directory. Run this script with that directory as its only argument.
The output is a new frontier/ directory there. No raw identifiers are copied.

Source: Maheshwari, Klusáček, Suter and Brewer, Workload Traces from the
Frontier Exascale Supercomputer, JSSPP 2026. See each archive's LICENSE.txt
for acknowledgment of ORNL staff, e-INFRA CZ 90254 and UT-Battelle's DOE
contract DE-AC05-00OR22725. Keep the requested attribution with results.
"""

import argparse
import datetime as dt
import hashlib
import json
import os
import re
import tempfile
import zipfile
from collections import Counter
from pathlib import Path

__all__ = ["main"]

# Published machine size (OLCF 2024 operational assessment, Appendix C).
# This is a homogeneous capacity assumption, not observed daily availability.
CAPACITY = 9856
DAY = 86400
WINDOW = 256
ARCHIVES = {
    2024: ("5033623c429a03a305e03f9d742fc8a51844c5ca87c7c6cc5d14dad92bc83e03", 1217397),
    2025: ("b393152f57cabce3220771f21dbfd8679c140a310fdf8029211808eb2a1c1e2f", 977884),
}
SHAPE = re.compile(rb"frontier:excl:([1-9][0-9]*)x112")
HEADER = "submit_s,nodes,limit_s,actual_s,signature,group\n"


def _mondays(year: int) -> dict[int, str]:
    # Midnight at the start of the first Monday strictly after the quarter
    # boundary, to exclude the mass of carry-in jobs at UnixStartTime.
    start = dt.date(year, 1, 1)
    days = {}
    for q, month in enumerate((1, 4, 7, 10), 1):
        first = dt.date(year, month, 1)
        monday = first + dt.timedelta(days=7 - first.weekday())
        days[(monday - start).days] = f"{year}-q{q}"
    return days


def _csv_bytes(rows: list[tuple[int, ...]]) -> bytes:
    start = rows[0][0]
    body = "".join(
        ",".join(map(str, (row[0] - start, *row[1:]))) + "\n" for row in rows
    )
    return (HEADER + body).encode("ascii")


def _window(rows: list[tuple[int, ...]], path: Path) -> dict:
    if len(rows) < WINDOW:
        raise ValueError(f"{path.stem} has fewer than {WINDOW} valid submissions")
    selected = rows[:WINDOW]
    start = selected[0][0]
    span = selected[-1][0] - start
    work = sum(row[1] * row[3] for row in selected)
    day_work = sum(row[1] * row[3] for row in rows)

    def save(records: list[tuple[int, ...]], target: Path) -> str:
        data = _csv_bytes(records)
        target.write_bytes(data)
        return hashlib.sha256(data).hexdigest()

    return {
        "day_valid_jobs": len(rows),
        "day_arrival_span_s": rows[-1][0] - rows[0][0],
        "day_node_seconds": day_work,
        "day_offered_load": day_work / (DAY * CAPACITY),
        "jobs": len(selected),
        "max_nodes": max(row[1] for row in selected),
        "arrival_span_s": span,
        "node_seconds": work,
        "offered_load": work / (span * CAPACITY) if span else None,
        "sha256": save(selected, path),
        "day_sha256": save(rows, path.parent / "days" / path.name),
    }


def _read_days(
    root: Path, year: int, days: set[int]
) -> tuple[dict, Counter, dict[int, list[tuple[int, ...]]]]:
    digest, total = ARCHIVES[year]
    name = f"frontier-{year}"
    rows: dict[int, list[tuple[int, ...]]] = {day: [] for day in days}
    start = dt.date(year, 1, 1)
    horizon = (dt.date(year + 1, 1, 1) - start).days * DAY
    epoch = (start - dt.date(1970, 1, 1)).days * DAY
    status = Counter()
    reasons = Counter()
    submissions = Counter()
    previous = -1
    seen_epoch = False
    with (root / f"{name}.zip").open("rb") as file:
        if os.fstat(file.fileno()).st_size > 16 * 1024**2:
            raise ValueError(f"{name} exceeds the archive limit")
        if hashlib.file_digest(file, "sha256").hexdigest() != digest:
            raise ValueError(f"{name} SHA-256 mismatch")
        file.seek(0)
        with zipfile.ZipFile(file) as archive:
            member = f"{name}.swf"
            if sorted(archive.namelist()) != ["LICENSE.txt", member]:
                raise ValueError(f"unexpected members in {name}")
            if archive.getinfo(member).file_size > 128 * 1024**2:
                raise ValueError(f"{name} exceeds the stream limit")
            with archive.open(member) as records:
                while line := records.readline(4097):
                    if len(line) > 4096:
                        raise ValueError("oversized SWF record")
                    if line.startswith(b";"):
                        seen_epoch |= line.strip() == f"; UnixStartTime: {epoch}".encode()
                        continue
                    fields = line.split()
                    if not fields:
                        continue
                    if len(fields) != 21:
                        raise ValueError("unexpected SWF field count")
                    submit = int(fields[1])
                    if submit < previous:
                        raise ValueError("trace is out of submission order")
                    previous = submit
                    day = submit // DAY
                    submissions[day] += 1
                    # The header says constant 1, but both logs include 0, -1
                    # and -2. Use the SWF completion code as a proxy.
                    status[int(fields[10])] += 1
                    if fields[10] != b"1":
                        reasons["other_status"] += 1
                        continue
                    if not 0 < submit < horizon or int(fields[2]) < 0:
                        reasons["boundary_or_invalid_time"] += 1
                        continue
                    duration, limit = int(fields[3]), int(fields[8])
                    if not 0 < duration <= limit <= 365 * DAY:
                        reasons["invalid_duration"] += 1
                        continue
                    # Required and allocated units can be CPU counts. The
                    # exclusive resource property encodes the whole nodes.
                    match = SHAPE.fullmatch(fields[20])
                    nodes = int(match[1]) if match else 0
                    allocated, requested = int(fields[4]), int(fields[7])
                    if not (0 < nodes <= CAPACITY and nodes <= requested == allocated <= nodes * 112):
                        reasons["invalid_shape"] += 1
                        continue
                    reasons["valid"] += 1
                    if day in rows:
                        # Use only public request size bands as a signature.
                        # Four pseudonymous group bins are not four real users.
                        signature = 64 * (nodes.bit_length() - 1) + limit.bit_length() - 1
                        group = 0 if fields[12] == b"-1" else hashlib.sha256(fields[12]).digest()[0] % 4
                        rows[day].append((submit, nodes, limit, duration, signature, group))
    if not seen_epoch or sum(reasons.values()) != total:
        raise ValueError(f"incomplete or unexpected {year} trace")
    summary = {
        "archive_sha256": digest,
        "rows": total,
        "status": dict(status),
        "filters": dict(reasons),
    }
    return summary, submissions, rows


def _year(root: Path, output: Path, year: int) -> dict:
    windows = _mondays(year)
    summary, submissions, rows = _read_days(root, year, set(windows))
    start = dt.date(year, 1, 1)
    return {
        **summary,
        "windows": {
            label: {
                "date_utc": (start + dt.timedelta(days=day)).isoformat(),
                "day_submitted": submissions[day],
                **_window(rows[day], output / f"{label}.csv"),
            }
            for day, label in windows.items()
        },
    }


def main() -> None:
    """Publish only a complete set of validated inputs to a fresh directory."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path, help="private directory containing both ZIPs")
    root = parser.parse_args().directory
    os.umask(0o077)
    target = root / "frontier"
    if target.exists():
        parser.error(f"choose a fresh directory, {target} already exists")
    with tempfile.TemporaryDirectory(dir=root) as tmp:
        stage = Path(tmp)
        (stage / "days").mkdir()
        audit = {
            "capacity": CAPACITY,
            "selection": "First Monday strictly after each quarter starts, full day and first 256 valid arrivals",
            "years": {year: _year(root, stage, year) for year in ARCHIVES},
        }
        (stage / "audit.json").write_text(json.dumps(audit, indent=2) + "\n", encoding="utf-8")
        stage.rename(target)
    print(f"{target}: {len(ARCHIVES) * 4} days and {WINDOW}-job prefixes, {CAPACITY} nominal nodes")


if __name__ == "__main__":
    main()
