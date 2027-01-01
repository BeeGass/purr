"""Validate controller replay panels and bootstrap paired differences by seed.

Each seed is one block. A controller and its comparator share the same
observed blocks for both means, wins and the interval. Empty values are
unobserved. An empty interval means fewer than two pairs. Report individual
95% percentile intervals, with no correction for multiple comparisons.
Change is policy minus baseline in the original units. A positive percentage
means a larger measurement, including on lower-is-better metrics.
"""

import argparse
import csv
import math
import random
import re
import sys
import tempfile
from functools import lru_cache
from operator import itemgetter
from pathlib import Path

__all__ = ["main", "validate_frontier"]

_HEADER = (
    "case seed slots jobs policy load mean_wait_s p50_s p95_s p99_s bsld awf_s util_pct "
    "productive_pct steady_pct idle_pending_slot_h small_p95_s medium_p95_s wide_p95_s "
    "worst_group_bsld promises late slip_p99_s peak_excess settle_s recovery_s retries "
    "wasted_slot_s fallback_s rejected ticks risk_ticks iterations action_tv overtakes "
    "controller_us placement_us passes wall_us checksum"
).split()
_POLICIES = (
    "Purr Easy Oracle Short Gp Linear Ekf Iekf Ieks Intrinsic Sde Pid Mpc Full "
    "FullEkf FullIekf Guarded Full100 Guarded100"
).split()
_CASES = "light mixed knee overload accurate burst drift restart capacity stale corrupt".split()
_TRACE = ["trace", "restart", "capacity"]
_OPTIONAL = set(
    "load small_p95_s medium_p95_s wide_p95_s steady_pct slip_p99_s settle_s recovery_s".split()
)
_INTEGER = set(
    "seed slots jobs p50_s p95_s p99_s small_p95_s medium_p95_s wide_p95_s "
    "promises late slip_p99_s peak_excess settle_s recovery_s retries wasted_slot_s "
    "fallback_s rejected ticks risk_ticks iterations overtakes passes wall_us".split()
)
_HIGHER = {"util_pct", "productive_pct", "steady_pct"}
# The benchmark also records machine time and control diagnostics. Those
# depend on the execution environment or have no common direction of benefit.
_METRICS = (
    "mean_wait_s p50_s p95_s p99_s bsld awf_s util_pct productive_pct steady_pct "
    "idle_pending_slot_h small_p95_s medium_p95_s wide_p95_s worst_group_bsld late "
    "late_pct slip_p99_s peak_excess settle_s recovery_s retries wasted_slot_s action_tv"
).split()
_OUTPUT = (
    "case policy baseline metric better seeds n missing_policy missing_baseline mean "
    "baseline_mean delta delta_pct ci95_low ci95_high wins ties losses"
).split()
_DRAWS = 2000


def _check(condition, reason):
    if not condition:
        raise ValueError(reason)


def _parse(values):
    _check(len(values) == len(_HEADER), "incorrect field count")
    row = dict(zip(_HEADER, values, strict=True))
    _check(row["policy"] in _POLICIES, "unknown policy")
    _check(row["case"] in _CASES or row["case"] == "trace", "unknown scenario")
    _check(re.fullmatch("[0-9a-f]{16}", row["checksum"]), "invalid launch checksum")
    for name in _HEADER:
        if name in ("case", "policy", "checksum"):
            continue
        text = row[name]
        if not text and name in _OPTIONAL:
            row[name] = None
            continue
        if name in _INTEGER:
            _check(text.isascii() and text.isdigit(), f"invalid count {name}")
            number = int(text)
        else:
            number = float(text)
        _check(0 <= number < 2**64 and math.isfinite(number), f"invalid {name}")
        row[name] = number

    _check(1 <= row["slots"] <= 65_536 and 1 <= row["jobs"] <= 100_000, "invalid capacity")
    _check(row["load"] is None or row["load"] > 0, "invalid offered load")
    _check(row["p50_s"] <= row["p95_s"] <= row["p99_s"], "unordered percentiles")
    _check(1 <= row["bsld"] <= row["worst_group_bsld"], "invalid slowdown")
    _check(row["awf_s"] >= 1, "invalid weighted flow")
    _check(row["productive_pct"] <= row["util_pct"] <= 100, "impossible work")
    _check(row["steady_pct"] is None or row["steady_pct"] <= 100, "impossible steady work")
    _check(row["passes"] > 0 and row["risk_ticks"] <= row["ticks"], "impossible tick count")
    _check(row["retries"] <= row["jobs"] and row["peak_excess"] <= row["jobs"], "bad queue count")
    _check(row["retries"] <= row["wasted_slot_s"], "missing interrupted work")
    if not row["retries"]:
        _check(not row["wasted_slot_s"] and row["util_pct"] == row["productive_pct"], "extra work")
    promises = row["promises"]
    _check(row["late"] <= promises <= row["jobs"] + row["retries"], "bad promise count")
    _check((row["slip_p99_s"] is None) == (promises == 0), "missing or spurious slip")
    _check(row["late"] or not row["slip_p99_s"], "slip without a late start")
    row["late_pct"] = 100 * row["late"] / promises if promises else None
    return row


def _panel(reader, first_seed, seeds):
    _check(next(reader, None) == _HEADER, "unexpected queue.csv header")
    panels = {}
    dims = None
    for line, values in enumerate(reader, 2):
        try:
            row = _parse(values)
            pair = (row["slots"], row["jobs"])
            if dims is None:
                dims = pair
            _check(pair == dims, "cluster size or job count changed")
            block = panels.setdefault(row["case"], {}).setdefault(row["seed"], {})
            _check(row["policy"] not in block, "duplicate case, seed and policy")
            if block:
                _check(row["load"] == next(iter(block.values()))["load"], "unmatched offered load")
            block[row["policy"]] = row
        except ValueError as exc:
            raise ValueError(f"queue.csv line {line}: {exc}") from exc
    trace = "trace" in panels
    cases = _TRACE if trace else _CASES
    _check(set(panels) == set(cases), "incomplete or mixed scenario inventory")
    first = (0 if trace else 101) if first_seed is None else first_seed
    count = len(panels[cases[0]]) if seeds is None else seeds
    _check(1 <= count <= 512, "invalid seed count")
    if trace:
        _check(first == 0 and count == 1, "a trace must be one seed-zero block")
    else:
        _check(1 <= first <= 1_000_000, "invalid first synthetic seed")
    expected = range(first, first + count)
    for case in cases:
        _check(set(panels[case]) == set(expected), f"{case}: incomplete seed inventory")
        for seed in expected:
            _check(set(panels[case][seed]) == set(_POLICIES), f"{case}/{seed}: missing policy")
    return {case: [panels[case][seed] for seed in expected] for case in cases}


def validate_frontier(rows: list[dict[str, str]], audit: dict) -> None:
    """Check all 16 trace panels using the same outcome contract as synthetic runs."""
    timings = {"controller_us", "placement_us", "wall_us"}
    expected = ["window", "date", "span", "input_sha256", *[k for k in _HEADER if k not in timings]]
    _check(len(rows) == 16 * 3 * len(_POLICIES), "incomplete trace archive")
    for year in ("2024", "2025"):
        for quarter in range(1, 5):
            label = f"{year}-q{quarter}"
            info = audit["years"][year]["windows"][label]
            for span, prefix, size in (("prefix", "", 256), ("day", "day_", info["day_valid_jobs"])):
                load = info[prefix + "node_seconds"] / (9856 * info[prefix + "arrival_span_s"])
                block = [_HEADER]
                for row in rows:
                    if (row["window"], row["span"]) != (label, span):
                        continue
                    _check(list(row) == expected, "unexpected Frontier columns")
                    _check(
                        row["input_sha256"] == info[prefix + "sha256"]
                        and row["date"] == info["date_utc"] and int(row["jobs"]) == size
                        and int(row["slots"]) == 9856 and int(row["iterations"]) == 0
                        and abs(float(row["load"]) - load) <= 5.01e-7,
                        f"{label}: inputs and replay do not agree",
                    )
                    # Per-process wall time is intentionally absent from this deterministic export.
                    block.append(["0" if k in timings else row[k] for k in _HEADER])
                panels = _panel(iter(block), 0, 1)
                for case in _TRACE:
                    policies = panels[case][0]
                    checksums = {policies[p]["checksum"] for p in ("FullEkf", "FullIekf", "Full")}
                    _check(len(checksums) == 1, "filter differences with no observations")


@lru_cache(maxsize=8)
def _resamples(n):
    # One deterministic set of index vectors per paired sample size. Draw
    # the same blocks for both methods by resampling their differences.
    rng = random.Random(20270101 + n)
    return tuple(itemgetter(*(rng.randrange(n) for _ in range(n))) for _ in range(_DRAWS))


def _interval(deltas):
    n = len(deltas)
    if n < 2:
        return None, None
    if min(deltas) == max(deltas):
        return deltas[0], deltas[0]
    sums = sorted(sum(draw(deltas)) for draw in _resamples(n))
    # Empirical quantiles by nearest rank, matching the queue measurements.
    return sums[49] / n, sums[1949] / n


def _format(number):
    if number is None:
        return ""
    _check(math.isfinite(number), "non-finite summary")
    return format(number, ".6g")


def _comparison(blocks, policy, baseline, metric):
    higher = metric in _HIGHER
    samples = [(b[policy][metric], b[baseline][metric]) for b in blocks]
    pairs = [(a, b) for a, b in samples if a is not None and b is not None]
    n = len(pairs)
    prefix = [
        "higher" if higher else "lower", len(blocks), n,
        sum(a is None for a, _ in samples), sum(b is None for _, b in samples),
    ]
    if not pairs:
        return [*prefix, *[""] * 6, 0, 0, 0]
    deltas = [a - b for a, b in pairs]
    avg = math.fsum(a for a, _ in pairs) / n
    base = math.fsum(b for _, b in pairs) / n
    delta = math.fsum(deltas) / n
    relative = 100 * delta / base if base else None
    wins = sum(d > 0 if higher else d < 0 for d in deltas)
    ties = deltas.count(0)
    summary = [avg, base, delta, relative, *_interval(deltas)]
    return [*prefix, *map(_format, summary), wins, ties, n - wins - ties]


def _report(panels, out):
    writer = csv.writer(out, lineterminator="\n")
    writer.writerow(_OUTPUT)
    for case, blocks in panels.items():
        for baseline in ("Purr", "Easy"):
            for policy in _POLICIES:
                if policy == baseline:
                    continue
                for metric in _METRICS:
                    writer.writerow([case, policy, baseline, metric, *_comparison(blocks, policy, baseline, metric)])


def _self_test():
    """An independent small panel exercises failure cases without any input files."""
    sample = dict.fromkeys(_HEADER, "0")
    sample.update(
        slots="8", jobs="3", load="0.5", bsld="1", awf_s="2", worst_group_bsld="1",
        promises="1", passes="1", checksum="0" * 16, settle_s="", recovery_s="",
        wide_p95_s="", steady_pct="", util_pct="60", productive_pct="60",
    )

    def dataset(cases, seed):
        return [
            [dict(sample, case=case, seed=str(seed), policy=p)[field] for field in _HEADER]
            for case in cases for p in _POLICIES
        ]

    def parse(rows, first=None, count=None):
        return _panel(iter([_HEADER, *rows]), first, count)

    def reject(rows, **options):
        try:
            parse(rows, **options)
        except ValueError:
            return
        raise AssertionError("invalid panel accepted")

    single = dataset(_CASES, 101)
    trace = dataset(_TRACE, 0)
    parse(trace)
    reject(trace, count=19)
    reject(single, count=2)
    reject(single[1:])
    reject(single + [single[0]])
    reject(single[len(_POLICIES):])
    reject(single + dataset(_CASES, 103))
    for field, value in (
        ("policy", "Other"), ("slots", "0"), ("jobs", "0"), ("load", "0.3"),
        ("bsld", "nan"), ("controller_us", "inf"), ("late", "2"),
        ("productive_pct", "61"), ("steady_pct", "101"), ("promises", "0"),
        ("retries", "1"), ("risk_ticks", "1"), ("checksum", "no"),
    ):
        altered = single[0].copy()
        altered[_HEADER.index(field)] = value
        reject([altered, *single[1:]])
    panels = parse(single)
    one = _comparison(panels["light"], "Gp", "Purr", "bsld")
    _check(one[8:11] == ["0", "", ""], "smoke run has a confidence interval")
    empty = _comparison(panels["light"], "Gp", "Easy", "recovery_s")
    _check(empty[2:5] == [0, 1, 1] and empty[5:11] == [""] * 6, "absent observations")
    blocks = parse(single + dataset(_CASES, 102))["light"]
    blocks[0]["Gp"]["mean_wait_s"] = 2
    blocks[1]["Purr"]["mean_wait_s"] = 4
    paired = _comparison(blocks, "Gp", "Purr", "mean_wait_s")
    _check(paired[5:] == ["1", "2", "-1", "-50", "-4", "2", 1, 0, 1], "paired differences")
    blocks[0]["Gp"]["recovery_s"] = 0
    blocks[0]["Purr"]["recovery_s"] = 2
    blocks[1]["Purr"]["recovery_s"] = 50
    missing = _comparison(blocks, "Gp", "Purr", "recovery_s")
    _check(missing[2:9] == [1, 1, 0, "0", "2", "-2", "-100"], "unpaired observation")
    blocks[0]["Gp"]["util_pct"] = 70
    _check(_comparison(blocks, "Gp", "Purr", "util_pct")[-3:] == [1, 1, 0], "direction")
    print("Controller pairing, completeness, missing data and bootstrap self-tests passed.")


def main() -> int:
    """Generate paired.csv from the validated replay CSV, or exercise the guards."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", nargs="?", type=Path)
    parser.add_argument("--first-seed", type=int, help="default 101 in suites and 0 for a trace")
    parser.add_argument("--seeds", type=int, help="require this many complete blocks per case")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        _self_test()
        return 0
    if args.directory is None:
        parser.error("specify a directory containing queue.csv")
    try:
        with (args.directory / "queue.csv").open(encoding="utf-8", newline="") as source:
            panels = _panel(csv.reader(source, strict=True), args.first_seed, args.seeds)
        with tempfile.TemporaryDirectory(dir=args.directory) as scratch:
            temporary = Path(scratch) / "paired.csv"
            with temporary.open("w", encoding="utf-8", newline="") as out:
                _report(panels, out)
            temporary.replace(args.directory / "paired.csv")
    except (csv.Error, OSError, ValueError) as exc:
        print(f"controller results rejected: {exc}", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
