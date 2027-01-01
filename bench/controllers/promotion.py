"""Evaluate the fixed controller follow-up, never select a threshold from its results.

The inferential family consists of 24 directional hypotheses, 12 per
candidate. Each block is one independent workload seed. Within a block,
use a paired difference, including candidate - 1.05 * GP for the trained
MAE gate. For an absolute limit use the candidate's per-seed value.
The null includes the boundary even for non-inferiority. A one-sided
Student test is exact for independent normal block contrasts and an
approximation otherwise. No normality or independence is assumed across
the *different* endpoints when applying Holm's correction.

Holm adjusted p-values determine the 5% familywise decision. The rank
cutoff column is descriptive: crossing it alone cannot bypass an earlier
failure. The simultaneous 95% two-sided intervals use the more conservative
Bonferroni t critical value at 1 - 0.05/(2*24). They are not inverted Holm
tests. Missing pairs or zero variance provide no affirmative t evidence.
The single historical day and the unobserved live-telemetry requirement
are separate conditions with no invented confidence intervals.
"""

import argparse
import csv
import math
import re
import statistics
import sys
import tempfile
from itertools import product
from pathlib import Path

__all__ = ["main"]

_SEEDS = range(1001, 1051)
_CASES = "mixed burst capacity restart stale corrupt".split()
_METHODS = {"GuardedEkf": "guarded_ekf", "GuardedIekf": "guarded_iekf"}
_POLICIES = ["Purr", "Easy", "WidthTiered", "GpSde", *_METHODS]
_STREAMS = "cold_5x trained trained_contention trained_gaps trained_shift".split()
_ESTIMATORS = ["gp", *_METHODS.values()]
_WINDOWS = [f"{year}-q{q}" for year in (2024, 2025) for q in range(1, 5)]
_ALPHA = 0.05
_FAMILY = 24
_DF = len(_SEEDS) - 1
_QUEUE = (
    "case seed slots jobs policy load mean_wait_s p50_s p95_s p99_s bsld awf_s util_pct "
    "productive_pct steady_pct idle_pending_slot_h small_p95_s medium_p95_s wide_p95_s "
    "worst_group_bsld promises late slip_p99_s peak_excess settle_s recovery_s retries "
    "wasted_slot_s fallback_s rejected ticks risk_ticks iterations action_tv overtakes "
    "controller_us placement_us passes wall_us checksum"
).split()
_CAL = (
    "seed scenario estimator elapsed_pct size jobs censored log_rmse mae_s cover80 "
    "cover95 crps_s nees_intrinsic nis_per_dim nis_variance nis_lag1 nis_n fallbacks"
).split()
_WARM = "window policy score_jobs mean_wait_s p95_s wide_p95_s checksum".split()
_TEXT = {"case", "policy", "scenario", "estimator", "size", "window", "checksum"}
_INT = set(
    "seed slots jobs promises late retries peak_excess risk_ticks ticks rejected passes iterations "
    "overtakes wasted_slot_s fallback_s settle_s recovery_s slip_p99_s wall_us elapsed_pct "
    "censored nis_n fallbacks score_jobs p50_s p95_s p99_s small_p95_s medium_p95_s wide_p95_s".split()
)
_EMPTY = set(
    "steady_pct small_p95_s medium_p95_s wide_p95_s slip_p99_s settle_s recovery_s "
    "nees_intrinsic nis_per_dim nis_variance nis_lag1".split()
)
_OUTPUT = (
    "policy case metric baseline scale rule margin n mean baseline_mean contrast se "
    "sim95_low sim95_high p_one_sided holm_rank holm_step_alpha holm_p status note"
).split()


def _check(ok, reason):
    if not ok:
        raise ValueError(reason)


def _records(reader, header):
    _check(next(reader, None) == header, "wrong CSV header")
    for line, values in enumerate(reader, 2):
        _check(len(values) == len(header), f"wrong column count at row {line}")
        row = dict(zip(header, values, strict=True))
        for key, text in row.items():
            if key in _TEXT:
                continue
            if text == "" and key in _EMPTY:
                row[key] = None
                continue
            if key in _INT:
                _check(text.isascii() and text.isdigit(), f"invalid {key} at row {line}")
                x = int(text)
            else:
                x = float(text)
            lower = -1 if key == "nis_lag1" else 0
            _check(lower <= x < 2**64 and math.isfinite(x), f"invalid {key} at row {line}")
            row[key] = x
        if "checksum" in row:
            _check(re.fullmatch("[0-9a-f]{16}", row["checksum"]), f"invalid checksum at row {line}")
        yield row


def _complete(rows, fields, expected):
    result = {}
    for row in rows:
        key = tuple(row[k] for k in fields)
        _check(key in expected, f"unexpected block {key}")
        _check(key not in result, f"duplicate block {key}")
        result[key] = row
    _check(len(result) == len(expected), f"missing {len(expected) - len(result)} blocks")
    return result


def _queue(reader):
    keys = set(product(_CASES, _SEEDS, _POLICIES))
    data = _complete(_records(reader, _QUEUE), ("case", "seed", "policy"), keys)
    for (case, seed, _), r in data.items():
        _check((r["slots"], r["jobs"]) == (32, 256), "wrong follow-up workload size")
        _check(abs(r["load"] - 0.85) < 0.001 and r["load"] == data[case, seed, "Purr"]["load"],
               "mismatched offered load")
        _check(r["p50_s"] <= r["p95_s"] <= r["p99_s"], "invalid wait percentiles")
        _check(1 <= r["bsld"] <= r["worst_group_bsld"] and r["awf_s"] >= 1, "invalid flow or slowdown")
        _check(r["productive_pct"] <= r["util_pct"] <= 100, "work exceeds capacity")
        _check(r["steady_pct"] is None or r["steady_pct"] <= 100, "steady work exceeds capacity")
        _check(r["risk_ticks"] <= r["ticks"] and r["passes"] > 0, "impossible tick count")
        _check(r["retries"] <= min(r["wasted_slot_s"], 256) and r["peak_excess"] <= 256, "bad retries")
        _check(r["retries"] or not r["wasted_slot_s"], "lost work without retry")
        _check(r["late"] <= r["promises"] <= 256 + r["retries"], "impossible reservation count")
        _check((r["slip_p99_s"] is None) == (r["promises"] == 0), "inconsistent reservation sample")
        _check(r["late"] or not r["slip_p99_s"], "slip without late reservations")
        r["late_rate"] = r["late"] / r["promises"] if r["promises"] else None
    return data


def _calibration(reader):
    seen = set()
    scored = []
    for r in _records(reader, _CAL):
        key = tuple(r[k] for k in ("scenario", "seed", "estimator", "elapsed_pct", "size"))
        case, seed, method, elapsed, size = key
        _check(key not in seen, f"duplicate calibration row {key}")
        seen.add(key)
        _check(case in _STREAMS and seed in _SEEDS and method in _ESTIMATORS, "bad calibration identity")
        _check(elapsed in (0, 25, 50, 75) and size in ("all", "small", "medium", "wide"),
               "bad calibration slice")
        _check(0 < r["jobs"] <= 192 and r["censored"] <= r["jobs"], "invalid calibration counts")
        _check(r["cover80"] <= r["cover95"] <= 1, "invalid predictive coverage")
        _check(r["nis_lag1"] is None or (r["nis_n"] >= 2 and r["nis_lag1"] <= 1), "bad lag statistic")
        _check((r["nis_per_dim"] is not None) == (r["nis_n"] > 0), "missing or spurious innovation")
        _check((r["nis_variance"] is not None) == (r["nis_n"] > 1), "missing or spurious variance")
        _check((r["nees_intrinsic"] is not None) == (method != "gp"), "missing or spurious NEES")
        if elapsed == 50 and size == "all":
            _check(r["jobs"] == 192, "wrong scored calibration job count")
            scored.append(r)
    data = _complete(scored, ("scenario", "seed", "estimator"), set(product(_STREAMS, _SEEDS, _ESTIMATORS)))
    for (case, seed, _), r in data.items():
        _check(r["censored"] == data[case, seed, "gp"]["censored"], "different censoring across estimators")
    return data


def _warm(reader):
    keys = set(product(_WINDOWS, _POLICIES))
    data = _complete(_records(reader, _WARM), ("window", "policy"), keys)
    for (window, _), r in data.items():
        reference = data[window, "Purr"]
        _check(r["score_jobs"] == reference["score_jobs"] > 0, "different scored populations")
        _check((r["wide_p95_s"] is None) == (reference["wide_p95_s"] is None), "different wide populations")
    return data


def _beta(x, a, b):
    """Regularized incomplete beta by Euler's positive series for 0 <= x < 1."""
    if x == 0:
        return 0.0
    log_factor = (
        a * math.log(x) + b * math.log1p(-x) + math.lgamma(a + b)
        - math.lgamma(a + 1) - math.lgamma(b)
    )
    total = term = 1.0
    for j in range(1, 4097):
        term *= x * (a + b + j - 1) / (a + j)
        total += term
        if term <= total * 1e-16:
            return math.exp(log_factor) * total
    raise ValueError("Student tail series failed to converge")


def _tail(t):
    """P(T >= t) under Student's t with 49 degrees of freedom."""
    t2 = t * t
    if t2 < 4:
        right = 0.5 * (1 - _beta(t2 / (_DF + t2), 0.5, _DF / 2))
    else:
        right = 0.5 * _beta(_DF / (_DF + t2), _DF / 2, 0.5)
    return right if t >= 0 else 1 - right


def _critical():
    target = _ALPHA / (2 * _FAMILY)
    low, high = 0.0, 16.0
    for _ in range(56):
        mid = (low + high) / 2
        if _tail(mid) > target:
            low = mid
        else:
            high = mid
    return high


def _contrast(policy, case, metric, baseline, scale, rule, margin, samples):
    paired = [(a, b) for a, b in samples if a is not None and b is not None]
    n = len(paired)
    result = dict(policy=policy, case=case, metric=metric, baseline=baseline, scale=scale,
                  rule=rule, margin=margin, n=n, status="insufficient")
    if not n:
        result["note"] = "no observed pairs"
        return result
    differences = [a - scale * b for a, b in paired]
    estimate = statistics.fmean(differences)
    result.update(mean=statistics.fmean(a for a, _ in paired), contrast=estimate)
    if baseline:
        result["baseline_mean"] = statistics.fmean(b for _, b in paired)
    if case == "2025-q2":
        result.update(status="observed_pass" if estimate <= margin else "observed_loss",
                      note="one prespecified day, no population inference")
        return result
    if n != len(_SEEDS):
        result["note"] = "missing paired observations"
        return result
    se = statistics.stdev(differences) / math.sqrt(n)
    result["se"] = se
    direction = 1 if rule == ">=" else -1
    distance = direction * (estimate - margin)
    if distance < 0 or (rule == "<" and distance == 0):
        result["status"] = "loss"
    if not se:
        result["note"] = "zero variance, no t evidence"
        return result
    result["p_one_sided"] = _tail(distance / se)
    result["note"] = "paired seeds" if baseline else "one value per seed"
    return result


def _holm(tests):
    # A missing or undefined test keeps its place in the family with p=1
    # for multiplicity control, but its output contains no invented p-value.
    m = len(tests)
    adjusted = 0.0
    for i, test in enumerate(sorted(tests, key=lambda r: r.get("p_one_sided", 1.0))):
        p = test.get("p_one_sided")
        if p is None:
            continue
        adjusted = max(adjusted, min(1.0, (m - i) * p))
        test.update(holm_rank=i + 1, holm_step_alpha=_ALPHA / (m - i), holm_p=adjusted)
        if adjusted <= _ALPHA:
            test["status"] = "pass"


def _evaluate(queue, calibration, warm):
    tests = []
    observed = []
    for policy, estimator in _METHODS.items():
        def gate(case, metric, baseline="", *, scale=1.0, rule="<=", margin=0.0):
            data, method = (queue, policy) if case in _CASES else (calibration, estimator)
            samples = [
                (data[case, seed, method][metric], data[case, seed, baseline][metric] if baseline else 0)
                for seed in _SEEDS
            ]
            tests.append(_contrast(policy, case, metric, baseline, scale, rule, margin, samples))

        gate("burst", "wide_p95_s", "Purr", margin=60.0)
        gate("mixed", "mean_wait_s", "WidthTiered", rule="<")
        for reference in ("Purr", "Easy"):
            gate("capacity", "recovery_s", reference)
            gate("capacity", "late_rate", reference)
        gate("trained", "mae_s", "gp", scale=1.05)
        gate("cold_5x", "mae_s", margin=200.0)
        for metric, lo, hi in (("nees_intrinsic", 0.7, 1.5), ("cover80", 0.76, 0.84)):
            gate("trained_shift", metric, rule=">=", margin=lo)
            gate("trained_shift", metric, margin=hi)
        for metric in ("mean_wait_s", "wide_p95_s"):
            pair = warm["2025-q2", policy][metric], warm["2025-q2", "Purr"][metric]
            observed.append(_contrast(policy, "2025-q2", metric, "Purr", 1.0, "<=", 0.0, [pair]))
        observed.append(dict(policy=policy, case="operational", metric="real_telemetry", n=0,
                             status="open", note="no prior live progress or throughput telemetry"))
    _check(len(tests) == _FAMILY, "unexpected multiple-testing family size")
    critical = _critical()
    for test in tests:
        if test.get("se"):
            width = critical * test["se"]
            test.update(sim95_low=test["contrast"] - width, sim95_high=test["contrast"] + width)
    _holm(tests)
    return tests + observed


def _self_test():
    """Positive and negative tests with small in-memory values and the full inventory."""
    _check(abs(_tail(0) - 0.5) < 1e-14, "center of t distribution")
    _check(abs(_tail(2.009575237129) - 0.025) < 1e-8, "reference t(49) probability")
    _check(abs(_tail(-1.676550892) - 0.95) < 1e-8, "reference lower tail")
    _check(abs(_tail(_critical()) * (2 * _FAMILY) - _ALPHA) < 1e-12, "Bonferroni bound")
    trial = [dict(p_one_sided=p, status="insufficient") for p in (0.027, 0.01, 0.026)]
    _holm(trial)
    _check([r["status"] for r in trial] == ["insufficient", "pass", "insufficient"], "Holm stop")
    _check(abs(trial[0]["holm_p"] - 0.052) < 1e-14, "Holm monotonicity")

    def make(header, **kw):
        return [str(kw.get(field, "" if field in _EMPTY else 0)) for field in header]

    def invalid(parse, header, rows):
        try:
            parse(iter([header, *rows]))
        except ValueError:
            return
        raise AssertionError("invalid input accepted")

    def exercise(parse, header, rows, changes):
        invalid(parse, header, rows[:-1])
        invalid(parse, header, rows + [rows[0]])
        for field, value in changes.items():
            changed = rows[0].copy()
            changed[header.index(field)] = value
            invalid(parse, header, [changed, *rows[1:]])
        return parse(iter([header, *rows]))

    queue = exercise(
        _queue, _QUEUE,
        [
            make(_QUEUE, case=c, seed=s, policy=p, slots=32, jobs=256, load=0.85,
                 bsld=1, worst_group_bsld=1, awf_s=1, passes=1, promises=8, slip_p99_s=0,
                 mean_wait_s=100 if p not in _METHODS else 50 + s % 3,
                 wide_p95_s=50 + (s % 3 if p in _METHODS else 0), recovery_s=10,
                 checksum="0" * 16)
            for c, s, p in product(_CASES, _SEEDS, _POLICIES)
        ],
        {"case": "test", "seed": "1000", "policy": "Oracle", "jobs": "255", "slots": "31",
         "load": "0.8501", "late": "9", "mean_wait_s": "nan", "util_pct": "101"},
    )
    cal = exercise(
        _calibration, _CAL,
        [
            make(_CAL, scenario=c, seed=s, estimator=m, size="all", elapsed_pct=50, jobs=192,
                 mae_s=100 if m == "gp" else 90 + s % 3, nees_intrinsic="" if m == "gp" else 2,
                 cover80="0.80208333", cover95="0.93750000")
            for c, s, m in product(_STREAMS, _SEEDS, _ESTIMATORS)
        ],
        {"seed": "1051", "jobs": "191", "censored": "1", "estimator": "ekf", "mae_s": "inf",
         "elapsed_pct": "25", "cover95": "0.6", "nees_intrinsic": "1"},
    )
    warm = exercise(
        _warm, _WARM,
        [
            make(_WARM, window=w, policy=p, score_jobs=512, mean_wait_s=int(p in _METHODS),
                 p95_s=5, wide_p95_s=5, checksum="0" * 16)
            for w, p in product(_WINDOWS, _POLICIES)
        ],
        {"window": "2026-q1", "score_jobs": "0", "mean_wait_s": "nan", "wide_p95_s": ""},
    )
    gates = _evaluate(queue, cal, warm)
    _check(len(gates) == _FAMILY + 6, "incomplete gate set")
    for test in gates:
        if test["case"] in ("capacity", "operational", "2025-q2"):
            _check("sim95_low" not in test, "invented interval")
        if test["case"] == "capacity":
            _check(test["status"] == "insufficient" and test["margin"] == 0, "zero variance tie")
        if test["case"] in ("mixed", "burst", "trained"):
            _check(test["status"] == "pass", "strong matched effect")
            _check(test["sim95_high"] < test["margin"], "upper confidence bound")
        if test["case"] == "2025-q2" and test["metric"] == "mean_wait_s":
            _check(test["status"] == "observed_loss", "prespecified day")
    _check(sum(t["status"] == "open" for t in gates) == 2, "operational evidence required")
    _check(_exit(gates) == 1, "insufficient evidence allowed promotion")
    print("Promotion gate inventory, paired t, Holm, simultaneous bounds and refusal tests passed.")


def _exit(gates):
    return int(any(row["status"] not in ("pass", "observed_pass") for row in gates))


def _read(directory, name, read):
    with (directory / name).open(encoding="utf-8", newline="") as source:
        try:
            return read(csv.reader(source, strict=True))
        except (csv.Error, ValueError) as exc:
            raise ValueError(f"{name}: {exc}") from exc


def main() -> int:
    """Write gates.csv atomically. Return 0 for pass, 1 for no promotion, or 2 for invalid evidence."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", nargs="?", type=Path)
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        _self_test()
        return 0
    if args.directory is None:
        parser.error("expected directory containing followup.csv, followcal.csv and warm.csv")
    try:
        gates = _evaluate(
            _read(args.directory, "followup.csv", _queue),
            _read(args.directory, "followcal.csv", _calibration),
            _read(args.directory, "warm.csv", _warm),
        )
        with tempfile.TemporaryDirectory(dir=args.directory) as scratch:
            tmp = Path(scratch) / "gates.csv"
            with tmp.open("w", encoding="utf-8", newline="") as out:
                writer = csv.DictWriter(out, fieldnames=_OUTPUT, lineterminator="\n")
                writer.writeheader()
                for gate in gates:
                    writer.writerow({
                        k: format(v, ".12g") if isinstance(v, float) else v for k, v in gate.items()
                    })
            tmp.replace(args.directory / "gates.csv")
    except (OSError, ValueError, OverflowError) as exc:
        print(f"Invalid promotion inputs: {exc}", file=sys.stderr)
        return 2

    for policy in _METHODS:
        results = [r for r in gates if r["policy"] == policy]
        summary = {status: sum(r["status"] == status for r in results)
                   for status in sorted({r["status"] for r in results})}
        print(policy, summary)
    return _exit(gates)


if __name__ == "__main__":
    sys.exit(main())
