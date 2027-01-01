"""Collect deterministic Frontier outcomes. Never include per-job history or user labels."""

import argparse
import csv
import hashlib
import json
import sys
from pathlib import Path

__all__ = ["main"]


def main() -> None:
    """Join validated prefix and day results in archive order."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("audit", type=Path)
    parser.add_argument("prefix", type=Path)
    parser.add_argument("day", type=Path)
    args = parser.parse_args()
    audit = json.loads(args.audit.read_text(encoding="utf-8"))
    panels = audit["years"]
    if set(panels) != {"2024", "2025"} or audit["capacity"] != 9856:
        raise ValueError("unexpected Frontier audit")
    out = []
    schema = None
    for year in sorted(panels):
        for quarter in range(1, 5):
            key = f"{year}-q{quarter}"
            window = panels[year]["windows"][key]
            for span, folder, expected in (
                ("prefix", args.prefix, window["jobs"]),
                ("day", args.day, window["day_valid_jobs"]),
            ):
                source = args.audit.parent / ("days" if span == "day" else "") / f"{key}.csv"
                digest = hashlib.sha256(source.read_bytes()).hexdigest()
                prefix = "day_" if span == "day" else ""
                if digest != window[prefix + "sha256"]:
                    raise ValueError(f"{key} {span}: trace changed since extraction")
                load = window[prefix + "node_seconds"] / (9856 * window[prefix + "arrival_span_s"])
                with (folder / f"{key}.csv").open(encoding="utf-8", newline="") as f:
                    rows = list(csv.DictReader(f, strict=True))
                keys = {(r["case"], r["policy"]) for r in rows}
                if len(rows) != 57 or len(keys) != 57 or {k[0] for k in keys} != {"trace", "restart", "capacity"}:
                    raise ValueError(f"{key} {span}: incomplete cases")
                for row in rows:
                    if not abs(float(row["load"]) - load) <= 5.01e-7:
                        raise ValueError(f"{key} {span}: observed demand does not match input")
                    if int(row["slots"]) != audit["capacity"] or int(row["jobs"]) != expected or row["seed"] != "0":
                        raise ValueError(f"{key} {span}: incorrect workload")
                    for field in ("controller_us", "placement_us", "wall_us"):
                        del row[field]
                    if schema is None:
                        schema = list(row)
                    if list(row) != schema:
                        raise ValueError("inconsistent fields")
                    out.append([key, window["date_utc"], span, digest, *row.values()])
    writer = csv.writer(sys.stdout, lineterminator="\n")
    writer.writerow(["window", "date", "span", "input_sha256", *schema])
    writer.writerows(out)


if __name__ == "__main__":
    main()
