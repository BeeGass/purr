"""Offline contract tests for the paired comparison and its shell launcher."""

import contextlib
import io
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import gate

__all__ = []

_HERE = Path(__file__).resolve().parent

# Independent of gate.py. Removing a shard or shrinking the campaign must break a test.
_SCENARIOS = (
    "srun_true",
    "sbatch_submit",
    "burst",
    "array_boundary",
    "storm",
    "footprint",
    "deep_queue",
    "crash_durability",
    "backfill_latency",
)


def _latency(key, n=100, samples=None):
    values = [1000] * n if samples is None else sorted(samples)
    n = len(values)
    return {
        "metric": key,
        "n": n,
        "unit": "ms",
        "min": values[0] / 1000,
        "p50": values[(50 * n - 1) // 100] / 1000,
        "p90": values[(90 * n - 1) // 100] / 1000,
        "p99": values[(99 * n - 1) // 100] / 1000,
        "max": values[-1] / 1000,
        "mean": sum(values) / n / 1000,
        "samples_us": values,
        "failures": 0,
    }


def _cycles():
    return {
        "metric": "sched_stats",
        "main_total_cycles": 100,
        "main_last_cycle": 10,
        "main_mean_cycle": 11,
        "main_max_cycle": 15,
    }


def _records(scenario):
    if scenario == "srun_true":
        return {"n": "100"}, [
            _latency(m) for m in ("exec_true_baseline", "squeue_empty_latency", "srun_true_latency")
        ]
    if scenario == "deep_queue":
        return {"pending": "10000", "submitters": "16", "observe": "75"}, [
            {
                "metric": "queue_fill",
                "jobs": 10000,
                "submitters": 16,
                "pending_after": 10000,
                "failures": 0,
                "total_s": 2,
                "jobs_per_s": 5000,
            },
            *[
                _latency(m, n)
                for m, n in (
                    ("squeue_all", 20),
                    ("squeue_one_job", 50),
                    ("scontrol_show_job", 50),
                    ("sinfo", 20),
                    ("sbatch_deep_queue", 100),
                    ("scancel_pending", 50),
                )
            ],
            dict(_cycles(), window_s=76),
        ]
    if scenario == "burst":
        variants = "separate_idle array_idle separate_drain array_drain"
        return {"count": "200", "submitters": "8", "variants": variants}, [
            {
                "metric": "burst_" + v,
                "jobs": 200,
                "completed": 200,
                "submitters": 1 if v.startswith("array") else 8,
                "failures": 0,
                "makespan_s": 2,
                "submit_s": 0.1,
                "jobs_per_s": 100,
            }
            for v in variants.split()
        ]
    if scenario == "array_boundary":
        return {"sizes": "255 256 257 1000"}, [
            {
                "metric": "array_timing",
                "jobs": n,
                "completed": n,
                "failures": 0,
                "ack_us": 1000,
                "first_task_us": 1200,
                "sinfo_after_ack_us": 600,
                "makespan_us": 100000,
            }
            for n in (255, 256, 257, 1000)
        ]
    if scenario == "crash_durability":
        plan = "burst burst burst single single single paced wait6s"
        return {"n": "100", "plan": plan}, [
            {
                "metric": "crash_trial",
                "trial": i,
                "variant": v,
                "acknowledged": {"single": 1, "paced": 120}.get(v, 100),
                "missing": 0,
                "job_id_reused": False,
                "highest_acked_id": 150,
                "next_id_after_restart": 151,
                "recovery_us": 50000,
            }
            for i, v in enumerate(plan.split(), 1)
        ]
    if scenario == "sbatch_submit":
        return {"n": "300", "submitters": "8", "per_submitter": "125"}, [
            *[
                dict(_latency("sbatch_sequential_latency_" + v, 300), observed_jobs=300, total_s=0.31)
                for v in ("held", "live")
            ],
            *[
                {
                    "metric": "sbatch_parallel_total_" + v,
                    "submitters": 8,
                    "jobs": 1000,
                    "observed_jobs": 1300 if v == "held" else 1000,
                    "jobs_per_s": 500,
                    "total_s": 2,
                    "failures": 0,
                }
                for v in ("held", "live")
            ],
        ]
    if scenario == "storm":
        return {
            "n": "60", "pending": "5000", "askers": "16",
            "backlog": "held", "progress": "active", "deadline_s": "120",
        }, [
            *[_latency(m, 60) for m in ("calm_sbatch", "calm_srun", "storm_sbatch", "storm_srun")],
            {
                "metric": "storm_queries",
                "askers": 16,
                "queries": 128,
                "worker_queries": [8] * 16,
                "jobs_listed": 5000,
                "pending_after": 5000,
                "queries_per_s": 64,
                "elapsed_us": 2000000,
                "total_s": 2,
                "failures": 0,
            },
            *[
                {
                    "metric": metric,
                    "outcome": "completed",
                    "elapsed_us": 50000,
                    "pending_after": 5000,
                    "askers": n,
                    "worker_queries": [3] * n,
                }
                for metric, n in (("blocked_calm", 0), ("blocked_storm", 16))
            ],
        ]
    if scenario == "footprint":
        return {"watch": "30", "pending": "10000"}, [
            {
                "metric": "footprint_" + k,
                "jobs": n,
                "processes": 1,
                "elapsed_us": 30000000,
                "pss_kib": 6144,
                "cpu_ticks": 1,
                "clock_ticks_per_s": 100,
                "voluntary_switches": 3,
                "memory_mb": 6,
                "cpu_percent": 0.03,
                "wakeups_per_s": 0.1,
            }
            for k, n in (("empty", 0), ("queue", 10000))
        ]
    if scenario == "backfill_latency":
        return {"n": "12", "idle_n": "8", "timeout": "150"}, [
            *[
                _latency("submit_to_start_" + s, 8 if s.startswith("idle") else 12)
                for s in ("idle_quiet", "idle_back_to_back", "behind_blocked_job")
            ],
            _cycles(),
        ]
    raise AssertionError(scenario)


def _slow_down(rows):
    """Degrade each measured axis once, preserving the workload and derived values."""
    expected = set()
    for row in rows[1:]:
        metric = row["metric"]
        if "samples_us" in row:
            n = row["n"]
            row.update(_latency(metric, samples=[1001] * n))
            if metric == "exec_true_baseline":
                continue
            fields = ["min_ms", "p50_ms", "p90_ms", "p99_ms", "max_ms", "mean_ms", f"rank_1_of_{n}_us"]
            if "total_s" in row:
                row["total_s"] += 0.000001
                fields.append("total_s")
        elif metric == "sched_stats":
            fields = []
            for key in ("main_last_cycle", "main_mean_cycle", "main_max_cycle"):
                row[key] += 1
                fields.append(key + "_us")
        elif metric == "queue_fill" or metric.startswith("sbatch_parallel_"):
            row["total_s"] += 0.000001
            if metric == "queue_fill":
                row["jobs_per_s"] = 4999
            fields = ["total_s", "jobs_per_s"]
        elif metric.startswith("burst_"):
            row["submit_s"] += 0.000001
            row["makespan_s"] += 0.000001
            fields = ["submit_ms", "makespan_s", "jobs_per_s"]
        elif metric == "array_timing":
            metric = f"array_{row['jobs']}"
            fields = ["ack_ms", "first_task_ms", "sinfo_after_ack_ms", "makespan_ms"]
            for key in ("ack_us", "first_task_us", "sinfo_after_ack_us", "makespan_us"):
                row[key] += 1
        elif metric == "storm_queries":
            row["elapsed_us"] += 1
            row["total_s"] = row["elapsed_us"] / 1000000
            fields = ["queries_per_s"]
        elif metric in ("blocked_calm", "blocked_storm"):
            row["elapsed_us"] += 1
            fields = ["progress_us"]
        elif metric.startswith("footprint_"):
            # One KiB and one switch disappear from the displayed rounded values.
            row.update(processes=2, pss_kib=6145, voluntary_switches=4, cpu_ticks=2, cpu_percent=0.07)
            fields = ["processes", "memory_mib", "cpu_percent", "voluntary_switches_per_s"]
        elif metric == "crash_trial":
            metric = f"{row['variant']}_{row['trial']}"
            row["recovery_us"] += 1
            fields = ["recovery_us"]
        else:
            raise AssertionError(metric)
        expected.update((metric, field) for field in fields)
    return expected


def _verdicts(report, verdict):
    return [line.split("\t")[1:6] for line in report.splitlines() if line.startswith(verdict + "\t")]


class GateTests(unittest.TestCase):
    def setUp(self):
        tmp = self.enterContext(tempfile.TemporaryDirectory())
        self.root = Path(tmp)
        self.systems = ["slurm", "tuned", "purr"]
        self.rounds = 3

    def make(self, scenario="srun_true"):
        self.scenario = scenario
        for i in range(1, self.rounds + 1):
            for system in self.systems:
                workload, rows = _records(scenario)
                profile = system if system == "tuned" else "default"
                adapter = "slurm" if system in ("tuned", "slurm") else "purr"
                meta = {
                    "metric": "conditions",
                    "profile": profile,
                    "adapter": adapter,
                    "mode": "slurm" if adapter == "slurm" else "disk",
                    "seed": 0,
                    "run_id": "046b07d0-2689-4938-9766-4589d9006a75",
                    "revision": "a" * 40,
                    "kernel": "linux",
                    "cpu_count": 8,
                    "cpus_allowed": "0-7",
                    "node_cpus": 8,
                    "node_mem_mb": 4096,
                    "nodes": 1,
                    "client_sha256": ("a" if system == "purr" else "1") * 64,
                    "controller_sha256": ("a" if system == "purr" else "2") * 64,
                    "node_sha256": ("a" if system == "purr" else "3") * 64,
                    "scheduler_parameters": "bf_interval=1,batch_sched_delay=0" if system == "tuned" else "",
                    "extra_conf": ("Epilog=/usr/bin/true\n" if system == "tuned" else "") + "MinJobAge=10800",
                    "filesystem": "xfs:01",
                    "version": "0.2.2" if system == "purr" else "25.11.2",
                    "systems": self.systems,
                    "rounds": self.rounds,
                    "slot": (self.systems.index(system) - i + 1) % len(self.systems),
                    "workload": workload,
                }
                lines = [
                    dict(r, round=i, system=system, profile=profile, scenario=scenario)
                    for r in (meta, *rows)
                ]
                file = self.file(system, i)
                self.write(file, lines)
                file.with_suffix(".ok").write_text(meta["run_id"] + "\n")

    def file(self, system="purr", i=2):
        return self.root / f"{self.scenario}-{system}-{i}.jsonl"

    def write(self, path, rows):
        path.write_text("".join(json.dumps(r) + "\n" for r in rows))

    def check(self, status, *args, candidate="purr", **env):
        out = io.StringIO()
        with (
            patch.dict(
                os.environ,
                {
                    "GATE_SCENARIOS": self.scenario,
                    "GATE_BASELINES": "slurm tuned",
                    "GATE_ROUNDS": str(self.rounds),
                    "GATE_MS": "100000",
                    "GATE_PERCENT": "100000",
                    **env,
                },
            ),
            patch.object(sys, "argv", ["gate.py", str(self.root), candidate, *args]),
            contextlib.redirect_stdout(out),
            contextlib.redirect_stderr(out),
        ):
            self.assertEqual(gate.main(), status, out.getvalue())
        return out.getvalue()

    @contextlib.contextmanager
    def change(self, system="purr", i=2):
        file = self.file(system, i)
        rows = [json.loads(line) for line in file.read_text().splitlines()]
        yield rows
        self.write(file, rows)

    def test_local_and_hosted_runs_keep_every_required_scenario(self):
        launcher = (_HERE / "qualify.sh").read_text()
        workflow = (_HERE.parent / ".github/workflows/slurm-performance.yml").read_text()
        cases = re.search(r"^cases=\(([^)]+)\)$", launcher, re.MULTILINE)
        self.assertIsNotNone(cases)
        self.assertCountEqual(cases.group(1).split(), _SCENARIOS)
        matrix = workflow.split("        scenario:\n", 1)[1].split("    steps:", 1)[0]
        self.assertCountEqual(re.findall(r"^ +- (\w+)$", matrix, re.MULTILINE), _SCENARIOS)
        self.assertIn("fail-fast: false", workflow)
        self.assertNotIn("continue-on-error:", workflow)
        for path in ("crates/core", "crates/ctld", "crates/store", "crates/node", "bench"):
            self.assertIn(f"'{path}/**'", workflow)

    def test_matching_inventory_for_each_scenario(self):
        for scenario in _SCENARIOS:
            with self.subTest(scenario=scenario):
                self.make(scenario)
                self.check(0)
                self.check(0, "--qualify", scenario)

    def test_no_comparator_or_missing_round_is_invalid(self):
        self.make()
        self.file("slurm", 1).unlink()
        self.assertIn("inventory", self.check(2))
        for file in self.root.glob("srun_true-*[md]-*.jsonl"):
            file.unlink()
        self.check(2)

    def test_invalid_outcomes_override_faster_rates(self):
        for scenario, changes in (
            ("burst", {"completed": 1, "makespan_s": 1, "jobs_per_s": 200}),
            ("deep_queue", {"pending_after": 1, "failures": 9999, "total_s": 1, "jobs_per_s": 10000}),
            ("deep_queue", {"pending_after": 1}),
            ("burst", {"jobs_per_s": 9999}),
            ("sbatch_submit", {"failures": 1}),
            ("storm", {"failures": 1}),
            ("array_boundary", {"completed": 254}),
        ):
            with self.subTest(scenario=scenario, changes=changes):
                self.make(scenario)
                with self.change() as rows:
                    i = 3 if scenario == "sbatch_submit" else 1
                    rows[i].update(changes)
                self.check(2)

    def test_submission_counts_include_held_jobs_and_exclude_previous_live_jobs(self):
        for index, wrong_count in enumerate((299, 301, 1000, 1300), 1):
            with self.subTest(index=index):
                self.make("sbatch_submit")
                with self.change() as rows:
                    rows[index]["observed_jobs"] = wrong_count
                self.check(2)

    def test_one_crash_failure_is_never_hidden_by_a_median(self):
        for update in [{"missing": 1}, {"job_id_reused": True, "next_id_after_restart": 1}]:
            self.make("crash_durability")
            with self.change() as rows:
                rows[2].update(update)
            self.assertIn("crash trial", self.check(2))
        self.make("crash_durability")
        with self.change("slurm") as rows:
            rows[2].update(missing=1)
        self.assertIn("ahead\tslurm\tcrash_durability\tburst\tmissing\t2\t0\t1", self.check(0))

    def test_missing_or_inconsistent_evidence(self):
        for index, changes in (
            (0, {"run_id": "other"}),
            (0, {"slot": 2}),
            (0, {"workload": {"n": "5"}}),
            (0, {"controller_sha256": "4" * 64}),
            (0, {"mode": "fast"}),
            (0, {"cpu_count": 2}),
            (1, {"round": 1}),
            (1, {"system": "purr-crash"}),
            (1, {"scenario": "other"}),
            (1, {"profile": "tuned"}),
            (1, {"failures": 1}),
            (1, {"n": 0}),
            (1, {"samples_us": [1000]}),
            (1, {"p50": 0.99}),
            (2, {"max": float("nan")}),
            (2, {"metric": "srun_true_latency"}),
        ):
            with self.subTest(changes=changes):
                self.make()
                with self.change() as rows:
                    rows[index].update(changes)
                self.check(2)
        self.make()
        with self.change() as rows:
            rows.pop()
        self.check(2)
        self.make()
        self.file().with_suffix(".ok").unlink()
        self.check(2)

    def test_full_qualification_ignores_attempts_to_shrink_the_campaign(self):
        for scenario in _SCENARIOS:
            self.make(scenario)
        overrides = dict(GATE_SCENARIOS="srun_true", GATE_ROUNDS="1", GATE_BASELINES="reference")
        report = self.check(0, "--qualify", "full", **overrides)
        observed = {(b, s, i) for b, s, _, _, i in _verdicts(report, "equal")}
        expected = {
            (b, s, i) for b in ("slurm", "tuned") for s in _SCENARIOS for i in ("1", "2", "3")
        }
        self.assertEqual(observed, expected)
        self.assertNotIn("exec_true_baseline", report)
        for candidate in ("purr-fast", "purr-crash"):
            self.assertIn("disk", self.check(2, "--qualify", "full", candidate=candidate))
        with self.change(i=3) as rows:
            rows[-1]["main_max_cycle"] += 1
        self.check(1, "--qualify", "full", **overrides)
        self.file("slurm", 3).unlink()
        self.check(2, "--qualify", "full", **overrides)

    def test_a_smaller_consistent_workload_only_qualifies_as_an_experiment(self):
        self.make()
        for system in self.systems:
            for i in range(1, 4):
                with self.change(system, i) as rows:
                    rows[0]["workload"]["n"] = "99"
                    for row in rows[1:]:
                        row.update(_latency(row["metric"], 99))
        self.check(0)
        self.assertIn("workload", self.check(2, "--qualify", "srun_true"))

    def test_qualification_rejects_substituted_builds_profiles_and_order(self):
        for system, change in (
            ("tuned", {"version": "25.11.3"}),
            ("tuned", {"node_sha256": "b" * 64}),
            ("tuned", {"scheduler_parameters": ""}),
            ("tuned", {"extra_conf": "MinJobAge=10800"}),
            ("slurm", {"scheduler_parameters": "bf_interval=1,batch_sched_delay=0"}),
            ("purr", {"client_sha256": "1" * 64}),
            ("purr", {"mode": "crash"}),
            ("purr", {"mode": "fast"}),
            ("purr", {"systems": ["slurm", "purr", "purr"]}),
            ("purr", {"revision": "unknown"}),
            ("purr", {"node_mem_mb": 8192}),
            ("purr", {"nodes": 2}),
            ("purr", {"node_cpus": 4}),
        ):
            with self.subTest(system=system, change=change):
                self.make()
                for i in range(1, 4):
                    with self.change(system, i) as rows:
                        rows[0].update(change)
                self.check(2, "--qualify", "srun_true")
        self.make()
        for system in self.systems:
            for i in range(1, 4):
                with self.change(system, i) as rows:
                    rows[0].update(seed=1, slot=(self.systems.index(system) - i) % 3)
        self.check(0)
        self.check(2, "--qualify", "srun_true")

    def test_full_qualification_rejects_mixing_valid_shards_from_different_machines(self):
        for scenario in _SCENARIOS:
            self.make(scenario)
        for system in self.systems:
            for i in range(1, 4):
                with self.change(system, i) as rows:
                    rows[0]["filesystem"] = "btrfs:02"
        self.check(0, "--qualify", self.scenario)
        self.assertIn("machine", self.check(2, "--qualify", "full"))

    def test_malformed_duplicate_and_partial_records_cannot_qualify(self):
        self.make()
        file = self.file()
        receipt = file.with_suffix(".ok")
        token = receipt.read_text()
        for text in ("", "wrong\n", token + token):
            receipt.write_text(text)
            self.check(2, "--qualify", self.scenario)
        receipt.write_text(token)
        original = file.read_text()
        duplicate = original.replace("{", '{"mode":"fast",', 1)
        for text in ("", duplicate, original + "{", original + original, original + original.splitlines()[1]):
            file.write_text(text)
            self.check(2, "--qualify", self.scenario)
        file.write_text(original)
        shutil.copyfile(file, self.file(i=4))
        self.check(2, "--qualify", self.scenario)

    def test_every_metric_is_scored_in_both_directions_in_its_own_round(self):
        for scenario in _SCENARIOS:
            for target, status, verdict in (("purr", 1, "BEHIND"), ("tuned", 0, "ahead")):
                with self.subTest(scenario=scenario, target=target):
                    self.make(scenario)
                    with self.change(target) as rows:
                        fields = _slow_down(rows)
                    report = self.check(status, "--qualify", scenario)
                    baselines = ("slurm", "tuned") if target == "purr" else ("tuned",)
                    self.assertCountEqual(
                        _verdicts(report, verdict),
                        [[b, scenario, m, f, "2"] for b in baselines for m, f in fields],
                    )

    def test_one_microsecond_at_any_rank_against_either_baseline_fails(self):
        self.make()
        metric = "srun_true_latency"
        samples = list(range(1000, 1200, 2))
        for baseline, other in (("tuned", "slurm"), ("slurm", "tuned")):
            with self.change(baseline) as rows:
                rows[-1].update(_latency(metric, samples=samples))
            with self.change(other) as rows:
                rows[-1].update(_latency(metric, samples=[1200] * 100))
            for rank in range(100):
                with self.subTest(baseline=baseline, rank=rank + 1):
                    trial = samples.copy()
                    trial[rank] += 1
                    # Leave the mean unchanged. Interior losses escape all summary fields.
                    trial[1 if rank != 1 else 2] -= 1
                    with self.change() as rows:
                        rows[-1].update(_latency(metric, samples=trial))
                    losses = _verdicts(self.check(1), "BEHIND")
                    label = f"rank_{rank + 1}_of_100_us"
                    self.assertIn([baseline, "srun_true", metric, label, "2"], losses)
                    self.assertTrue(all(row[0] == baseline and row[-1] == "2" for row in losses))
                    if rank + 1 not in (1, 50, 90, 99, 100):
                        self.assertEqual(len(losses), 1)
        self.check(0, "--validate-only")

    def test_single_short_sample_tail_and_post_submission_probe_both_fail(self):
        self.make("deep_queue")
        with self.change() as rows:
            rows[2].update(_latency("squeue_all", samples=[1000] * 19 + [1001]))
        report = self.check(1)
        for field in ("p99_ms", "max_ms", "rank_20_of_20_us"):
            self.assertIn(f"BEHIND\ttuned\tdeep_queue\tsqueue_all\t{field}\t2", report)
        self.make("array_boundary")
        with self.change() as rows:
            rows[2]["sinfo_after_ack_us"] += 1
        self.assertIn("BEHIND\ttuned\tarray_boundary\tarray_256\tsinfo_after_ack_ms\t2", self.check(1))

    def test_a_single_trial_or_raw_counter_can_fail_the_gate(self):
        for scenario, index, changes, field in (
            ("crash_durability", 3, {"recovery_us": 50001}, "recovery_us"),
            ("footprint", 1, {"pss_kib": 6145}, "memory_mib"),
            ("footprint", 2, {"voluntary_switches": 4}, "voluntary_switches_per_s"),
            ("footprint", 2, {"cpu_ticks": 2, "cpu_percent": 0.07}, "cpu_percent"),
            ("storm", 5, {"elapsed_us": 2000001, "total_s": 2.000001}, "queries_per_s"),
        ):
            with self.subTest(scenario=scenario, changes=changes):
                self.make(scenario)
                with self.change("slurm", 1) as rows:
                    rows[index].update(changes)
                self.assertIn(f"\t{field}\t1", self.check(0, "--qualify", scenario))
                with self.change(i=2) as rows:
                    rows[index].update(changes)
                losses = _verdicts(self.check(1, "--qualify", scenario), "BEHIND")
                self.assertEqual([row[3:] for row in losses], [[field, "2"], [field, "2"]])

    def test_incomplete_or_inconsistent_raw_observations_are_invalid(self):
        for scenario, index, changes in (
            ("sbatch_submit", 1, {"total_s": 0.299999}),
            ("sbatch_submit", 4, {"jobs_per_s": 500.001}),
            ("deep_queue", 1, {"jobs_per_s": 5001}),
            ("deep_queue", -1, {"window_s": 74}),
            ("deep_queue", -1, {"main_total_cycles": 0}),
            ("backfill_latency", -1, {"main_max_cycle": -1}),
            ("footprint", 1, {"processes": 0}),
            ("footprint", 1, {"elapsed_us": 29999999}),
            ("footprint", 1, {"pss_kib": 0}),
            ("footprint", 1, {"clock_ticks_per_s": 0}),
            ("footprint", 2, {"memory_mb": 6.1}),
            ("footprint", 2, {"cpu_percent": 0.04}),
            ("footprint", 2, {"wakeups_per_s": 0.2}),
            ("footprint", 2, {"voluntary_switches": -1}),
            ("storm", 5, {"worker_queries": [8] * 15}),
            ("storm", 5, {"worker_queries": [0, 16] + [8] * 14}),
            ("storm", 5, {"worker_queries": [9] * 16}),
            ("storm", 5, {"pending_after": 4999}),
            ("storm", 5, {"elapsed_us": 2000001}),
            ("storm", 5, {"queries_per_s": 65}),
            ("crash_durability", 4, {"recovery_us": 0}),
            ("crash_durability", 7, {"acknowledged": 119}),
            ("array_boundary", 4, {"first_task_us": 100001}),
            ("array_boundary", 1, {"ack_us": 0.1}),
        ):
            with self.subTest(scenario=scenario, changes=changes):
                self.make(scenario)
                with self.change("tuned") as rows:
                    rows[index].update(changes)
                self.check(2, "--qualify", scenario)

    def test_a_pending_foreground_job_is_a_bound_and_not_a_completed_latency(self):
        def still_pending(row):
            row.pop("elapsed_us")
            row.update(outcome="pending", waited_us=120000001, job_id=5002, reason="Priority")

        for index in (6, 7):
            self.make("storm")
            with self.change("slurm") as rows:
                still_pending(rows[index])
            self.assertIn("50000\t>=120000001\t-", self.check(0, "--qualify", "storm"))
            with self.change("purr") as rows:
                still_pending(rows[index])
            self.assertIn("both foreground jobs", self.check(2, "--qualify", "storm"))
            self.make("storm")
            with self.change("purr") as rows:
                still_pending(rows[index])
            self.assertIn(">=120000001\t50000\t-", self.check(1, "--qualify", "storm"))
            for invalid in (
                {"waited_us": 119999999}, {"elapsed_us": 120000001},
                {"job_id": 0}, {"reason": " "}, {"pending_after": 4999}, {"outcome": "error"},
            ):
                self.make("storm")
                with self.change("slurm") as rows:
                    still_pending(rows[index])
                    rows[index].update(invalid)
                self.check(2, "--qualify", "storm")
        self.make("storm")
        with self.change("slurm") as rows:
            rows[7]["worker_queries"][0] = 0
        self.check(2, "--qualify", "storm")

    def test_short_smoke_is_not_a_speed_verdict(self):
        self.rounds = 1
        self.make()
        self.check(2)
        self.check(0, "--validate-only")


class LauncherTests(unittest.TestCase):
    """Use fake commands and no scheduler sockets, daemons or network calls."""

    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.bin = self.root / "driver"
        self.out = self.root / "out"
        for script in (
            "compare.sh",
            "srun_true.sh",
            "lib.sh",
            "sbatch_submit.sh",
            "burst.sh",
            "gate.py",
            "gate.sh",
        ):
            shutil.copyfile(_HERE / script, self.root / script)
        self.script(
            "adapter-purr.sh",
            """
case "$1" in
  client-env) echo "export SLURM_CONF=$BENCH_ROOT/config BENCH_PARTITION=fixture" ;;
  describe) echo '{"adapter":"purr","version":"fixture","scheduler_parameters":"","extra_conf":"","nodes":1,"node_cpus":2,"node_mem_mb":4096}' ;;
  up) : >"$BENCH_ROOT/jobs" ;;
  down|guard) ;;
  *) exit 2 ;;
esac
""",
        )
        self.script(
            "driver",
            """
case "$(basename "$0")" in
  driver)
    mkdir -p "$2"
    for n in purr sbatch squeue srun; do ln -s "$0" "$2/$n";done ;;
  srun)
    [[ -z ${SLURM_JOB_ID:-} && -z ${PURR_JOB_ID:-} ]] || exit 7
    n=$(cat "$BENCH_ROOT/calls" 2>/dev/null || echo 0)
    echo $((n+1)) > "$BENCH_ROOT/calls"
    if [[ $n == 3 && -n ${FAIL_SAMPLE:-} ]];then exit 42;fi ;;
  sbatch)
    if [[ -n ${FAIL_PARALLEL:-} ]]; then exit 43;fi
    echo job >>"$BENCH_ROOT/jobs" ;;
  squeue)
    if [[ "$*" == "-h -r -t all -o %i" ]]; then
      awk -v duplicate="${DUPLICATE_JOB:-}" '{print (duplicate ? 1 : NR)}' "$BENCH_ROOT/jobs"
    fi ;;
esac
""",
        )

    def script(self, name, source):
        script = self.root / name
        script.write_text("#!/bin/bash\nset -eu\n" + source)
        script.chmod(0o700)

    def launch(self, scenario="srun_true", **changes):
        env = dict(
            os.environ,
            BENCH_BASE=str(self.root),
            PURR=str(self.bin),
            PURR_REFERENCE=str(self.bin),
            SYSTEMS="purr reference",
            RESULTS_DIR=str(self.out),
            N="2",
            COUNT="2",
            SLURM_JOB_ID="99",
            PURR_JOB_ID="99",
            BENCH_SEED="1",
            **changes,
        )
        return subprocess.run(
            ["bash", str(self.root / "compare.sh"), "-r", "1", scenario],
            check=False,
            env=env,
            capture_output=True,
            text=True,
            timeout=30,
        )

    def test_adapter_descriptions_escape_actual_configuration(self):
        self.script("sbatch", 'echo "slurm 25.11.2"')
        extra = 'MinJobAge=1800\n# "quoted" path \\test'
        for adapter in ("purr", "slurm"):
            with self.subTest(adapter=adapter):
                env = dict(
                    os.environ,
                    BENCH_ROOT=str(self.root / f"{adapter}-private"),
                    BENCH_EXTRA_CONF=extra,
                    BENCH_LINKS=str(self.root),
                    BENCH_SLURM_BIN=str(self.root),
                    BENCH_NODES="1",
                    BENCH_PROFILE="tuned" if adapter == "slurm" else "default",
                )
                output = subprocess.check_output(
                    ["bash", str(_HERE / f"adapter-{adapter}.sh"), "describe"], env=env, timeout=10
                )
                data = json.loads(output)
                prefix = "Epilog=/usr/bin/true\n" if adapter == "slurm" else ""
                self.assertEqual(data["extra_conf"], prefix + extra)
                self.assertEqual(data["nodes"], 1)

    def test_real_wrapper_with_private_fixtures(self):
        result = self.launch()
        self.assertEqual(result.returncode, 0, result.stderr)
        env = dict(os.environ, GATE_BASELINES="reference", GATE_SCENARIOS="srun_true", GATE_ROUNDS="1")
        checked = subprocess.run(
            ["bash", str(self.root / "gate.sh"), str(self.out), "--validate-only"],
            check=False,
            env=env,
            capture_output=True,
            text=True,
            timeout=10,
        )
        self.assertEqual(checked.returncode, 0, checked.stderr)
        self.assertNotEqual(self.launch().returncode, 0)

    def test_failed_launch_is_not_a_sample(self):
        result = self.launch(FAIL_SAMPLE="yes")
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(list(self.out.glob("*.ok")))
        self.assertFalse(any("srun_true_latency" in p.read_text() for p in self.out.glob("*.jsonl")))

    def test_failed_worker_stops_burst(self):
        result = self.launch("burst", FAIL_PARALLEL="yes")
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(list(self.out.glob("*.ok")))

    def test_successful_clients_with_duplicate_controller_ids_cannot_qualify(self):
        result = self.launch("sbatch_submit", DUPLICATE_JOB="yes")
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(list(self.out.glob("*.ok")))

    def test_submission_counts_from_controller(self):
        result = self.launch("sbatch_submit", SUBMITTERS="2", PER_SUBMITTER="2")
        self.assertEqual(result.returncode, 0, result.stderr)
        rows = (self.out / "sbatch_submit-purr-1.jsonl").read_text().splitlines()
        self.assertEqual([json.loads(row)["observed_jobs"] for row in rows[1:]], [2, 6, 2, 4])


if __name__ == "__main__":
    unittest.main()
