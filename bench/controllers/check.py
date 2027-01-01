"""Cross-check independently simulated starts and saved measurement inventories."""

import argparse
import csv
import json
import math
from itertools import product
from pathlib import Path

from report import _panel, validate_frontier

__all__ = ["main"]


def _read(path: Path) -> list[dict[str, str]]:
    with path.open(encoding="utf-8", newline="") as stream:
        reader = csv.DictReader(stream, strict=True)
        rows = list(reader)
    if not rows or any(None in row or None in row.values() for row in rows):
        raise ValueError(f"{path} is empty or incomplete")
    return rows


def _index(rows: list[dict[str, str]], fields: str) -> dict:
    keys = fields.split()
    result = {tuple(row[k] for k in keys): row for row in rows}
    if len(result) != len(rows):
        raise ValueError(f"duplicate keys for {fields}")
    return result


def _workload(rows: list[dict[str, str]], seeds: int) -> None:
    # Share the report's schema, policy inventory and paired-seed validation.
    panel = _panel(iter([list(rows[0]), *(list(row.values()) for row in rows)]), 101, seeds)
    targets = {"light": 0.5, "knee": 1.0, "overload": 1.2}
    for case, blocks in panel.items():
        for block in blocks:
            row = block["Purr"]
            if row["slots"] != 32 or row["jobs"] != (256 if seeds == 19 else 48):
                raise ValueError(f"wrong workload for {case}/{row['seed']}")
            # The generator rounds the arrival span to whole seconds.
            if row["load"] is None or not math.isclose(
                row["load"], targets.get(case, 0.85), abs_tol=0.001
            ):
                raise ValueError(f"wrong offered load for {case}/{row['seed']}")


def _inventory(records: dict, expected: set, label: str) -> None:
    missing, extra = expected - records.keys(), records.keys() - expected
    if missing or extra:
        raise ValueError(f"{label}: missing {sorted(missing)[:3]}, unexpected {sorted(extra)[:3]}")


def _nonnegative(row: dict, fields: str) -> None:
    for field in fields.split():
        value = float(row[field])
        if not math.isfinite(value) or value < 0:
            raise ValueError(f"invalid {field}")


def _calibration(records: dict, seeds: int) -> None:
    streams = map(str, range(1, 9 if seeds == 19 else 2))
    cases = "cold_5x trained trained_shift trained_gaps trained_contention".split()
    methods = "limit gp linear ekf iekf ieks".split()
    groups = list(product(streams, cases, methods, ("0", "25", "50", "75")))
    bands = ("small", "medium", "wide")
    _inventory(records, {(*key, size) for key in groups for size in ("all", *bands)}, "calibration")
    jobs = 192 if seeds == 19 else 12
    for key in groups:
        seed, case, method, _ = key
        overall = records[(*key, "all")]
        parts = [records[(*key, band)] for band in bands]
        if int(overall["jobs"]) != jobs:
            raise ValueError(f"wrong calibration sample count at {key}")
        for row in [overall, *parts]:
            reference = records[seed, case, "limit", "0", row["size"]]
            count, censored = int(row["jobs"]), int(row["censored"])
            if (
                not 0 <= censored <= count
                or count <= 0
                or any(row[k] != reference[k] for k in ("jobs", "censored"))
            ):
                raise ValueError(f"inconsistent calibration population at {key}")
            if not 0 <= float(row["cover80"]) <= float(row["cover95"]) <= 1:
                raise ValueError(f"invalid coverage at {key}")
            _nonnegative(row, "crps_s log_rmse mae_s")
            filtered = method not in {"limit", "gp"}
            nis = int(row["nis_n"])
            if nis < 0 or int(row["fallbacks"]) < 0 or (not filtered and nis):
                raise ValueError(f"invalid innovation count at {key}")
            for field, observed in (
                ("nees_intrinsic", filtered),
                ("nis_per_dim", nis > 0),
                ("nis_variance", nis > 1),
            ):
                if bool(row[field]) != observed:
                    raise ValueError(f"missing or spurious {field} at {key}")
                if observed:
                    _nonnegative(row, field)
            # The first pair can start in the preceding quartile of the same job.
            if row["nis_lag1"] and (nis < 2 or not -1 <= float(row["nis_lag1"]) <= 1):
                raise ValueError(f"invalid lag correlation at {key}")
        for field in ("jobs", "censored", "nis_n", "fallbacks"):
            if int(overall[field]) != sum(int(row[field]) for row in parts):
                raise ValueError(f"{field} disagrees with size bands at {key}")
        for field in ("mae_s", "crps_s", "cover80", "cover95"):
            average = math.fsum(float(row[field]) * int(row["jobs"]) for row in parts) / jobs
            # Both the per-band and all-job means are written to eight decimal places.
            if abs(average - float(overall[field])) > 1.1e-8:
                raise ValueError(f"{field} disagrees with size bands at {key}")


def _timing(row: dict, samples: int) -> None:
    p50, p99, maximum = (int(row[field]) for field in ("p50_ns", "p99_ns", "max_ns"))
    mean = float(row["mean_ns"])
    if (
        int(row["samples"]) != samples
        or not 0 <= p50 <= p99 <= maximum
        or not 0 <= mean <= maximum
        or (samples == 1 and not p50 == mean == maximum)
    ):
        raise ValueError("invalid timing samples")


def _actor(records: dict) -> None:
    outcomes = {
        "startup_to_publish": (1, "true"),
        "try_send": (128, ""),
        "submit_to_read": (128, "true"),
        "expired_lookup": (1, "false"),
        "full_mailbox_to_fallback": (1, "false"),
        "new_epoch_to_publish": (1, "true"),
        "sequence_gap_to_fallback": (1, "false"),
        "fresh_worker_to_publish": (1, "true"),
    }
    _inventory(records, {(name,) for name in outcomes}, "actor")
    for event, (samples, available) in outcomes.items():
        row = records[(event,)]
        _timing(row, samples)
        if row["advice_available"] != available:
            raise ValueError(f"unexpected advice availability at {event}")
    # The same 128 frames are timed from submission to enqueue and then to delivery.
    for field in ("p50_ns", "p99_ns", "max_ns", "mean_ns"):
        if float(records[("try_send",)][field]) > float(records[("submit_to_read",)][field]):
            raise ValueError(f"delivery precedes enqueue for {field}")


def _cost_plan(quick: bool) -> dict:
    n = 1024 if quick else 16_384
    plan = {(name, "1", "1"): n for name in ("clock_pair", "Pid_step", "Mpc_step")}
    for size, readers in product(("100", "1000", "16384"), ("1", "4")):
        plan["snapshot_lookup", size, readers] = n * int(readers)
    for size, op in product(("16", "32", "64"), ("gp_cached_predict", "gp_observe_refit_predict")):
        plan[op, size, "1"] = 128 if quick else 2048
    for method in ("Linear", "Ekf", "Iekf", "Ieks"):
        for lag in (("16", "32", "64") if method == "Ieks" else ("1",)):
            plan[f"{method}_append", lag, "1"] = 128 if quick else 1024
            plan[f"{method}_cold_replay", lag, "1"] = 8 if quick else (1024 if lag == "1" else 100)
    plan["full_tick_active_and_pending_each", "10000", "1"] = 3 if quick else 20
    return plan


def _costs(records: dict, seeds: int) -> None:
    plan = _cost_plan(quick=seeds == 1)
    _inventory(records, set(plan), "cost")
    for key, samples in plan.items():
        row = records[key]
        _timing(row, samples)
        _nonnegative(row, "mean_iterations p99_iterations fallbacks")
        tail = row["p999_ns"]
        if bool(tail) != (samples >= 1000) or (
            tail and not int(row["p99_ns"]) <= int(tail) <= int(row["max_ns"])
        ):
            raise ValueError(f"missing or invalid p99.9 at {key}")


def _check(root: Path, seeds: int) -> None:
    keys = "case seed policy"
    rows = _read(root / "queue.csv")
    _workload(rows, seeds)
    replay = _index(rows, keys)
    if (root / "frontier.csv").exists():
        audit = json.loads((root / "frontier-audit.json").read_text(encoding="utf-8"))
        validate_frontier(_read(root / "frontier.csv"), audit)
    if (root / "confirmation").exists():
        follow = root / "confirmation"
        _actor(_index(_read(follow / "actor.csv"), "event"))
        warm = _index(_read(follow / "warm.csv"), "window policy")
        history = json.loads((follow / "warm-audit.json").read_text(encoding="utf-8"))
        for year in ("2024", "2025"):
            for quarter in range(1, 5):
                name = f"{year}-q{quarter}"
                window = history["years"][year]["windows"][name]
                cold = audit["years"][year]["windows"][name]
                if (window["day_sha256"] != cold["day_sha256"] or window["warmup_jobs"] <= 0
                        or window["scored_jobs"] != cold["day_valid_jobs"]):
                    raise ValueError("unpaired historical cohort")
                for policy in ("Purr", "Easy", "WidthTiered", "GpSde", "GuardedEkf", "GuardedIekf"):
                    row = warm.pop((name, policy))
                    if int(row["score_jobs"]) != window["scored_jobs"]:
                        raise ValueError("warm-up included in reported statistics")
        if warm:
            raise ValueError("extra warm panel")
        diag = _index(_read(follow / "diagnostics.csv"), "seed scenario estimator")
        for seed in range(1001, 1051):
            for scenario in ("cold_5x", "trained", "trained_contention", "trained_gaps", "trained_shift"):
                for estimator in ("guarded_ekf", "guarded_iekf"):
                    record = diag.pop((str(seed), scenario, estimator))
                    used, excluded = int(record["updates"]), int(record["excluded"])
                    if (min(used, excluded) < 0 or used + excluded > 192
                            or not 0.55 <= float(record["final_upper_level"]) <= 0.99):
                        raise ValueError("invalid conformal history")
        if diag:
            raise ValueError("extra calibration history")
    reference = _index(_read(root / "reference.csv"), keys)
    cases = "light mixed knee overload accurate burst drift".split()
    for case in cases:
        for seed in range(101, 101 + seeds):
            for policy in ("Purr", "Easy", "SlurmModel", "SlurmNoTimers"):
                key = case, str(seed), policy
                point = reference.pop(key)
                for field in ("mean_wait_s", "p95_s", "bsld"):
                    if not math.isfinite(float(point[field])) or float(point[field]) < 0:
                        raise ValueError(f"bad model result at {key}")
                    if policy in {"Purr", "Easy"} and replay[key][field] != point[field]:
                        raise ValueError(f"native schedulers disagree at {key} {field}")
    if reference:
        raise ValueError("extra reference rows")
    cal = _index(_read(root / "calibration.csv"), "seed scenario estimator elapsed_pct size")
    _calibration(cal, seeds)
    _actor(_index(_read(root / "actor.csv"), "event"))
    costs = _index(_read(root / "cost.csv"), "operation size readers")
    _costs(costs, seeds)
    print(f"Checked {len(replay)} runs, {seeds * len(cases) * 2} native reference pairs, "
          f"{len(cal)} calibration rows and {len(costs)} cost series.")


def main() -> None:
    """Validate one campaign. Missing fields or cases cause a nonzero exit."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("folder", type=Path)
    parser.add_argument("--seeds", type=int, choices=(1, 19), default=19)
    args = parser.parse_args()
    _check(args.folder, args.seeds)


if __name__ == "__main__":
    main()
