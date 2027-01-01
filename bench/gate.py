"""Validate comparable, complete rounds before comparing their paired effects."""

import argparse
import json
import math
import os
import re
import sys
from collections import defaultdict
from pathlib import Path

__all__ = ["main"]

_DEFAULT = "srun_true sbatch_submit burst array_boundary storm footprint deep_queue crash_durability backfill_latency"
# Qualification is a fixed workload. An exploratory run with smaller counts cannot pass it.
_QUALIFICATION = {
    "srun_true": {"n": "100"},
    "sbatch_submit": {"n": "300", "submitters": "8", "per_submitter": "125"},
    "burst": {
        "count": "200",
        "submitters": "8",
        "variants": "separate_idle array_idle separate_drain array_drain",
    },
    "array_boundary": {"sizes": "255 256 257 1000"},
    "storm": {
        "pending": "5000", "askers": "16", "n": "60",
        "backlog": "held", "progress": "active", "deadline_s": "120",
    },
    "footprint": {"pending": "10000", "watch": "30"},
    "deep_queue": {"pending": "10000", "submitters": "16", "observe": "75"},
    "crash_durability": {"n": "100", "plan": "burst burst burst single single single paced wait6s"},
    "backfill_latency": {"n": "12", "idle_n": "8", "timeout": "150"},
}
_MODES = {"purr": "disk", "purr-crash": "crash", "purr-fast": "fast", "reference": "disk"}
_BASELINES = {"slurm", "tuned", "contain", "reference"}
_BURSTS = {"separate_idle", "separate_drain", "array_idle", "array_drain"}


def _require(ok, reason):
    if not ok:
        raise ValueError(reason)


def _count(value, minimum=1):
    _require(type(value) is int and value >= minimum, f"invalid count {value!r}")
    return value


def _number(value, minimum=0):
    _require(
        type(value) in (int, float) and math.isfinite(value) and value >= minimum,
        f"invalid measurement {value!r}",
    )
    return value


def _positive(value):
    _require(_number(value) > 0, "zero duration or rate")
    return value


def _labels(text, allowed):
    names = text.split()
    _require(
        names and len(names) == len(set(names)) and set(names) <= allowed,
        f"missing, duplicate or unknown name in {text!r}",
    )
    return names


def _latency(row, n):
    raw = row["samples_us"]
    _require(
        row["unit"] == "ms" and _count(row["n"]) == n and isinstance(raw, list) and len(raw) == n,
        "wrong latency sample count",
    )
    samples = sorted(_count(value) for value in raw)
    for key, pct in (("min", 0), ("p50", 50), ("p90", 90), ("p99", 99), ("max", 100)):
        rank = max(1, (pct * n + 99) // 100)
        value = samples[rank - 1] / 1000
        _require(_number(row[key]) == value, f"{key} differs from raw samples")
    _require(abs(_number(row["mean"]) - sum(samples) / n / 1000) <= 0.000501, "wrong mean")
    return samples


def _check_metrics(scenario, workload, rows, system):
    """Match the complete scenario inventory and return one result per distinct axis."""
    axes = {}
    by_name = defaultdict(list)
    for row in rows:
        by_name[row["metric"]].append(row)
        if "failures" in row:
            _require(_count(row["failures"], 0) == 0, f"{row['metric']} has failed calls")

    def row(name):
        matches = by_name.pop(name, [])
        _require(len(matches) == 1, f"expected one {name} record, found {len(matches)}")
        return matches[0]

    def count(name):
        return _count(int(workload[name]))

    def latency(name, n):
        data = row(name)
        _require(_count(data["failures"], 0) == 0, "latency has failed calls")
        samples = _latency(data, n)
        if name == "exec_true_baseline":
            return data  # Direct exec is a host control. Neither scheduler is involved.
        for key in ("min", "p50", "p90", "p99", "max"):
            axes[name, key + "_ms"] = data[key]
        axes[name, "mean_ms"] = sum(samples) / n / 1000
        axes[name, "ranks_us"] = samples
        return data

    def cycles():
        stats = row("sched_stats")
        _count(stats["main_total_cycles"])
        for key in ("main_last_cycle", "main_mean_cycle", "main_max_cycle"):
            axes["sched_stats", key + "_us"] = _count(stats[key], 0)
        return stats

    def rate(name, data, amount, duration, key):
        observed = _positive(data[key])
        calculated = amount / _positive(data[duration])
        if name == "queue_fill":
            expected = math.floor(calculated + 1e-9)
            _require(observed == expected, f"{name} rate disagrees with duration")
        else:
            precision = 1 if name == "storm_queries" else 0.1 if name.startswith("burst_") else 0.001
            _require(
                abs(observed - calculated) <= precision / 2 + 1e-9,
                f"{name} rate disagrees with duration",
            )
        _require(_count(data["failures"], 0) == 0, f"{name} has failed calls")
        axes[name, key] = calculated
        if name != "storm_queries":
            axes[name, duration] = data[duration]

    if scenario == "srun_true":
        for m in ("exec_true_baseline", "squeue_empty_latency", "srun_true_latency"):
            latency(m, count("n"))
    elif scenario == "sbatch_submit":
        total = count("submitters") * count("per_submitter")
        sequential = count("n")
        for kind in ("held", "live"):
            seq = latency("sbatch_sequential_latency_" + kind, sequential)
            axes["sbatch_sequential_latency_" + kind, "total_s"] = _positive(seq["total_s"])
            _require(seq["total_s"] * 1e6 + 1e-6 >= sum(seq["samples_us"]), "impossible sequential duration")
            _require(_count(seq["observed_jobs"]) == sequential, "incomplete sequential submission")
            m = "sbatch_parallel_total_" + kind
            data = row(m)
            prior = sequential if kind == "held" else 0
            _require(
                _count(data["jobs"]) == total
                and _count(data["submitters"]) == count("submitters")
                and _count(data["observed_jobs"]) == total + prior,
                "bad parallel workload",
            )
            rate(m, data, total, "total_s", "jobs_per_s")
    elif scenario == "deep_queue":
        data = row("queue_fill")
        pending = count("pending")
        _require(
            _count(data["pending_after"]) == _count(data["jobs"]) == pending
            and _count(data["submitters"]) == count("submitters"),
            "incomplete queue fill",
        )
        rate("queue_fill", data, pending, "total_s", "jobs_per_s")
        for m, n in (
            ("squeue_all", 20),
            ("squeue_one_job", 50),
            ("scontrol_show_job", 50),
            ("sinfo", 20),
            ("sbatch_deep_queue", 100),
            ("scancel_pending", min(50, pending)),
        ):
            latency(m, n)
        _require(
            _number(cycles()["window_s"]) >= int(workload["observe"]) >= 0,
            "short scheduler observation",
        )
    elif scenario == "burst":
        variants = _labels(workload["variants"], _BURSTS)
        _require(set(variants) == _BURSTS, "burst requires all four variants")
        for variant in variants:
            m = "burst_" + variant
            data = row(m)
            jobs = count("count")
            _require(_count(data["completed"]) == _count(data["jobs"]) == jobs, f"incomplete {m}")
            workers = 1 if variant.startswith("array") else count("submitters")
            _require(_count(data["submitters"]) == workers, f"wrong submitter count for {m}")
            rate(m, data, jobs, "makespan_s", "jobs_per_s")
            axes[m, "submit_ms"] = _positive(data["submit_s"]) * 1000
    elif scenario == "array_boundary":
        sizes = [_count(int(x)) for x in workload["sizes"].split()]
        entries = by_name.pop("array_timing", [])
        _require(
            sizes and len(sizes) == len(set(sizes)) and len(entries) == len(sizes),
            "invalid array size inventory",
        )
        for size, data in zip(sizes, entries, strict=True):
            _require(
                _count(data["completed"]) == _count(data["jobs"]) == size
                and _count(data["failures"], 0) == 0,
                "incomplete array",
            )
            _require(
                max(data["ack_us"], data["first_task_us"]) <= data["makespan_us"],
                "inconsistent array timings",
            )
            for key in ("ack_us", "first_task_us", "sinfo_after_ack_us", "makespan_us"):
                axes[f"array_{size}", key[:-3] + "_ms"] = _count(data[key]) / 1000
    elif scenario == "storm":
        for name in ("calm_sbatch", "calm_srun", "storm_sbatch", "storm_srun"):
            latency(name, count("n"))
        data = row("storm_queries")
        _require(
            _count(data["jobs_listed"]) == count("pending") and _count(data["askers"]) == count("askers"),
            "wrong query workload",
        )
        workers = data["worker_queries"]
        _require(
            isinstance(workers, list)
            and len(workers) == count("askers")
            and sum(_count(q) for q in workers) == _count(data["queries"])
            and _count(data["pending_after"]) == count("pending")
            and _count(data["elapsed_us"]) / 1e6 == _positive(data["total_s"]),
            "incomplete storm or mismatched query counters",
        )
        rate("storm_queries", data, data["queries"], "total_s", "queries_per_s")
        _require(workload["backlog"] == "held" and workload["progress"] == "active", "wrong backlog")
        deadline = 1_000_000 * count("deadline_s")
        for metric, readers in (("blocked_calm", 0), ("blocked_storm", count("askers"))):
            probe = row(metric)
            queries = probe["worker_queries"]
            _require(
                _count(probe["pending_after"]) == count("pending")
                and _count(probe["askers"], 0) == readers
                and isinstance(queries, list)
                and len(queries) == readers
                and all(_count(x) for x in queries),
                "incomplete blocked-queue probe",
            )
            pending = probe["outcome"] == "pending"
            if pending:
                duration = _count(probe["waited_us"])
                _require(
                    duration >= deadline and "elapsed_us" not in probe
                    and _count(probe["job_id"]) and isinstance(probe["reason"], str)
                    and probe["reason"].strip(),
                    "unconfirmed pending job at the deadline",
                )
            else:
                duration = _count(probe["elapsed_us"])
                _require(
                    probe["outcome"] == "completed" and duration <= deadline
                    and "waited_us" not in probe,
                    "invalid blocked-queue completion",
                )
            axes[metric, "progress_us"] = (pending, duration)
    elif scenario == "backfill_latency":
        for name in ("idle_quiet", "idle_back_to_back", "behind_blocked_job"):
            latency("submit_to_start_" + name, count("idle_n" if name.startswith("idle") else "n"))
        cycles()
    elif scenario == "footprint":
        count("watch")
        for m, n in (("footprint_empty", 0), ("footprint_queue", count("pending"))):
            data = row(m)
            _require(_count(data["jobs"], 0) == n, "wrong footprint queue")
            axes[m, "processes"] = _count(data["processes"])
            elapsed = _count(data["elapsed_us"]) / 1e6
            _require(elapsed >= count("watch"), "short footprint observation")
            pss = _count(data["pss_kib"]) / 1024
            cpu = _count(data["cpu_ticks"], 0) * 100 / _count(data["clock_ticks_per_s"]) / elapsed
            switches = _count(data["voluntary_switches"], 0) / elapsed
            _require(
                abs(pss - _number(data["memory_mb"])) <= 0.050001
                and abs(cpu - _number(data["cpu_percent"])) <= 0.005001
                and abs(switches - _number(data["wakeups_per_s"])) <= 0.050001,
                "footprint disagrees with raw counters",
            )
            axes[m, "memory_mib"] = pss
            axes[m, "cpu_percent"] = cpu
            axes[m, "voluntary_switches_per_s"] = switches
    elif scenario == "crash_durability":
        plan = workload["plan"].split()
        entries = by_name.pop("crash_trial", [])
        _require(
            set(plan) == {"burst", "single", "paced", "wait6s"} and len(plan) == len(entries),
            "incomplete crash plan",
        )
        for i, (variant, trial) in enumerate(zip(plan, entries, strict=True), 1):
            expected = {"single": 1, "paced": 120}.get(variant, count("n"))
            _require(
                _count(trial["trial"]) == i
                and trial["variant"] == variant
                and _count(trial["acknowledged"]) == expected,
                f"invalid crash trial {i}",
            )
            axes[f"{variant}_{i}", "recovery_us"] = _count(trial["recovery_us"])
            missing = _count(trial["missing"], 0)
            reused = _count(trial["next_id_after_restart"]) <= _count(trial["highest_acked_id"])
            _require(missing <= expected and trial["job_id_reused"] is reused, "inconsistent crash record")
            _require(
                system not in _MODES or (not missing and not reused),
                f"crash trial {i} lost {missing} jobs, ID reuse {reused}",
            )
            for name, value in (("missing", missing), ("reused", int(reused))):
                key = (variant, name)
                axes[key] = axes.get(key, 0) + value
    _require(not by_name and axes, f"unexpected metrics {list(by_name)}")
    return axes


def _unique_fields(pairs):
    fields = dict(pairs)
    _require(len(fields) == len(pairs), "duplicate JSON field")
    return fields


def _read(path, scenario, system, i, rounds, candidate):
    rows = [
        json.loads(line, object_pairs_hook=_unique_fields)
        for line in path.read_text(encoding="utf-8").splitlines()
    ]
    _require(rows and rows[0]["metric"] == "conditions", "missing run conditions")
    meta = rows[0]
    profile = system if system in ("tuned", "contain") else "default"
    for row in rows:
        _require(
            row["scenario"] == scenario
            and row["system"] == system
            and row["profile"] == profile
            and _count(row["round"]) == i,
            "wrong scenario, system, profile or round",
        )
    _require(
        meta["adapter"] == ("purr" if system in _MODES else "slurm")
        and meta["mode"] == _MODES.get(system, "slurm"),
        "wrong adapter or commit mode",
    )
    _require(
        meta["run_id"]
        and meta["run_id"] != "standalone"
        and path.with_suffix(".ok").read_text().strip() == meta["run_id"],
        "missing completion receipt",
    )
    members = meta["systems"]
    slot = _count(meta["slot"], 0)
    seed = _count(meta["seed"], 0)
    _require(
        isinstance(members, list)
        and len(members) == len(set(members))
        and slot < len(members)
        and members[(seed + i - 1 + slot) % len(members)] == system
        and _count(meta["rounds"]) == rounds,
        "invalid order or planned rounds",
    )
    _require(candidate in members, "candidate not in the planned run")
    for k in ("cpu_count", "nodes", "node_cpus", "node_mem_mb"):
        _count(meta[k])
    for k in ("kernel", "filesystem", "cpus_allowed", "revision", "version"):
        _require(isinstance(meta[k], str) and meta[k], f"missing {k}")
    for k in ("client_sha256", "controller_sha256", "node_sha256"):
        _require(re.fullmatch("[0-9a-f]{64}", meta[k]), f"invalid {k}")
    return meta, _check_metrics(scenario, meta["workload"], rows[1:], system)


def _collect(folder, scenarios, systems, rounds, *, qualify=False):
    series = defaultdict(list)
    machines = {}
    binaries = {}
    batches = {}
    for scenario in scenarios:
        for system in systems:
            prefix = f"{scenario}-{system}-"
            present = {p.name for p in folder.glob(prefix + "[0-9]*.jsonl")}
            wanted = {f"{prefix}{i}.jsonl" for i in range(1, rounds + 1)}
            _require(present == wanted, f"{prefix}round inventory mismatch: {sorted(present ^ wanted)}")
            for i in range(1, rounds + 1):
                path = folder / f"{prefix}{i}.jsonl"
                try:
                    m, values = _read(path, scenario, system, i, rounds, systems[0])
                    if qualify:
                        _qualified(m, scenario, system)
                    signature = tuple(
                        m[k]
                        for k in (
                            "mode",
                            "client_sha256",
                            "controller_sha256",
                            "node_sha256",
                            "version",
                            "scheduler_parameters",
                            "extra_conf",
                        )
                    )
                    machine = tuple(
                        m[k]
                        for k in (
                            "kernel",
                            "filesystem",
                            "cpus_allowed",
                            "cpu_count",
                            "nodes",
                            "node_cpus",
                            "node_mem_mb",
                            "revision",
                        )
                    )
                    batch = tuple(m[k] for k in ("run_id", "systems", "seed", "workload"))
                    _require(
                        binaries.setdefault(system, signature) == signature, "build or options changed"
                    )
                    _require(
                        machines.setdefault("all" if qualify else scenario, machine) == machine,
                        "machine conditions changed",
                    )
                    _require(batches.setdefault(scenario, batch) == batch, "mixed runs or workloads")
                except (KeyError, TypeError, ValueError, OverflowError, OSError) as exc:
                    raise ValueError(f"{path.name}: {exc}") from exc
                for (metric, field), value in values.items():
                    series[system, scenario, metric, field].append(value)
    if qualify:
        _require(binaries["slurm"][:5] == binaries["tuned"][:5], "Slurm builds differ")
        _require(binaries["purr"][1] != binaries["slurm"][1], "candidate is the comparator")
    return series


def _report(series, systems, rounds):
    """One loss against one baseline in one round is sufficient to fail."""
    candidate = systems[0]
    losses = 0
    checked = 0
    print("verdict\tbaseline\tscenario\tmetric\tfield\tround\tcandidate\tbaseline_value\tdelta")
    for (system, scenario, metric, field), mine in sorted(series.items()):
        if system != candidate:
            continue
        for baseline in systems[1:]:
            theirs = series[baseline, scenario, metric, field]
            _require(len(mine) == len(theirs) == rounds, "incomplete paired measurements")
            for i, (a, b) in enumerate(zip(mine, theirs, strict=True), 1):
                label = field
                if field == "progress_us":
                    a_pending, a = a
                    b_pending, b = b
                    _require(not (a_pending and b_pending), "both foreground jobs still pending")
                    if a_pending or b_pending:
                        # A verified pending job gives a lower bound, never a completion time.
                        result = "BEHIND" if a_pending else "ahead"
                        left = f">={a}" if a_pending else str(a)
                        right = f">={b}" if b_pending else str(b)
                        checked += 1
                        losses += int(a_pending)
                        print(f"{result}\t{baseline}\t{scenario}\t{metric}\t{label}\t{i}\t{left}\t{right}\t-")
                        continue
                if field == "ranks_us":
                    # Match the entire empirical distribution, not two unrelated wall-clock orders.
                    # Report the largest gap, breaking ties at the earliest rank.
                    _require(len(a) == len(b) > 0, "rank count mismatch")
                    rank = max(range(len(a)), key=lambda j: a[j] - b[j])
                    label = f"rank_{rank + 1}_of_{len(a)}_us"
                    checked += len(a) - 1
                    a, b = a[rank], b[rank]
                checked += 1
                worse = a < b if field in ("jobs_per_s", "queries_per_s") else a > b
                result = "BEHIND" if worse else "equal" if a == b else "ahead"
                losses += int(worse)
                print(f"{result}\t{baseline}\t{scenario}\t{metric}\t{label}\t{i}\t{a}\t{b}\t{a - b}")
    _require(checked > 0, "no comparisons")
    print(f"{candidate}: {checked} comparisons, {losses} losing rows, {len(systems) - 1} baselines")
    return int(losses > 0)


def _qualified(meta, scenario, system):
    """Reject trimmed workloads, substituted profiles and unbalanced ordering."""
    _require(meta["workload"] == _QUALIFICATION[scenario], "workload differs from qualification plan")
    _require(meta["systems"] == ["slurm", "tuned", "purr"], "wrong qualification systems")
    _require(meta["seed"] == 0 and meta["rounds"] == 3, "wrong qualification rotation")
    _require(meta["nodes"] == 1 and meta["node_cpus"] == meta["cpu_count"] >= 2, "wrong topology")
    _require(meta["node_mem_mb"] == 4096, "wrong node memory")
    _require(meta["revision"] != "unknown", "unidentified source revision")
    tuned = system == "tuned"
    expected = ("Epilog=/usr/bin/true\n" if tuned else "") + "MinJobAge=10800"
    params = "bf_interval=1,batch_sched_delay=0" if tuned else ""
    _require(
        meta["extra_conf"] == expected and meta["scheduler_parameters"] == params,
        "qualification profile changed",
    )


def main() -> int:
    """Return 2 for incomplete evidence, 1 for any slower result, 0 otherwise."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("system", nargs="?", default="purr", choices=("purr", "purr-crash", "purr-fast"))
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument(
        "--validate-only",
        action="store_true",
        help="check completeness and correctness without judging performance",
    )
    mode.add_argument(
        "--qualify",
        choices=["full", *_QUALIFICATION],
        help="require the fixed disk-mode Slurm plan for all workloads or a named CI shard",
    )
    args = parser.parse_args()
    try:
        if args.qualify:
            _require(args.system == "purr", "only disk mode qualifies")
            scenarios = list(_QUALIFICATION) if args.qualify == "full" else [args.qualify]
            baselines = ["slurm", "tuned"]
            rounds = 3
        else:
            scenarios = _labels(os.environ.get("GATE_SCENARIOS", _DEFAULT), set(_QUALIFICATION))
            baselines = _labels(os.environ.get("GATE_BASELINES", "slurm tuned"), _BASELINES)
            rounds = _count(int(os.environ.get("GATE_ROUNDS", "3")))
        print(f"candidate={args.system} baselines={baselines} scenarios={scenarios}")
        systems = [args.system, *baselines]
        series = _collect(args.directory, scenarios, systems, rounds, qualify=bool(args.qualify))
        if args.validate_only:
            print("Validated all selected rounds and outcomes. No speed verdict requested.")
            return 0
        _require(
            rounds >= 3, "only diagnostic evidence: use --validate-only or collect three or more rounds"
        )
        return _report(series, systems, rounds)
    except (ValueError, TypeError, KeyError, OSError, OverflowError) as error:
        print(f"INVALID: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
