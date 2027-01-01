"""Pin full workflow coverage to the source configurations and trace driver."""

import contextlib
import io
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import model_shards as models

__all__ = []


def _result(name, expected):
    control = "without: pass " if "_mutant_" in name else ""
    return f"{name} expected {expected} got {expected} 1,234 states 15s {control}ok\n"


class ModelShards(unittest.TestCase):
    def test_every_config_once_including_slow_and_control_checks(self):
        shards = models.plan()
        traces = shards.pop("traces")
        self.assertEqual(len(traces), 15)
        self.assertEqual(
            {name for name, expected in traces.items() if expected == "accepted"},
            {"Trace_rts0", "Trace_rts1", "Trace_rts2_no_requeue"},
        )
        self.assertEqual(sum(x == "rejected" for x in traces.values()), 12)
        names = [name for cases in shards.values() for name in cases]
        files = list(models.TLA.glob("*.cfg"))
        self.assertCountEqual(names, [cfg.stem for cfg in files])
        for cfg in files:
            if cfg.read_text(encoding="utf-8").splitlines()[1] == r"\* slow":
                self.assertEqual(list(shards["slow-" + cfg.stem]), [cfg.stem])

    def test_missing_extra_duplicate_and_misreported_results_fail(self):
        name = "Model_mutant_grant"
        checks = {name: "violates Capacity"}
        valid = _result(name, checks[name])
        models.verify_report(checks, valid)
        for result in (
            "",
            valid * 2,
            valid.replace(name, "Extra"),
            valid.replace("violates Capacity", "violates Different"),
            valid.replace("got violates Capacity", "got pass"),
            valid.replace("without: pass ", ""),
            valid.replace("without: pass", "without: error"),
            valid.replace("ok", "MISMATCH"),
            valid + "1 checks, 1 not as expected\n",
        ):
            with self.subTest(result=result), self.assertRaises(ValueError):
                models.verify_report(checks, result)

    def test_aggregate_checks_each_shard_and_every_trace(self):
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            for key, cases in models.plan().items():
                (directory / f"{key}.txt").write_text(
                    "".join(_result(n, e) for n, e in cases.items()), encoding="utf-8"
                )
            with contextlib.redirect_stdout(io.StringIO()):
                models.verify(directory)
            path = directory / "traces.txt"
            lines = path.read_text(encoding="utf-8").splitlines(keepends=True)
            for text in ("".join(lines[1:]), "".join(lines[:-1] + [lines[0]])):
                path.write_text(text, encoding="utf-8")
                with self.assertRaises(ValueError):
                    models.verify(directory)
            path.unlink()
            with self.assertRaisesRegex(ValueError, "traces.txt"):
                models.verify(directory)

    def test_successful_search_needs_a_state_count(self):
        for states in ("-", "0"):
            text = _result("Model", "pass").replace("1,234", states)
            with self.assertRaisesRegex(ValueError, "missing state count"):
                models.verify_report({"Model": "pass"}, text)

    def test_run_uses_the_canonical_drivers_and_propagates_failure(self):
        with tempfile.TemporaryDirectory() as tmp:
            report = Path(tmp) / "out"
            for name in ("slow-Purr", "batch-0", "traces"):
                with (
                    self.subTest(name=name),
                    patch.object(models.subprocess, "run") as run,
                ):
                    run.return_value.check_returncode.side_effect = RuntimeError(
                        "TLC failed"
                    )
                    with self.assertRaisesRegex(RuntimeError, "TLC failed"):
                        models._run(name, report)
                    cmd = run.call_args.args[0]
                    env = run.call_args.kwargs["env"]
                    self.assertEqual(env["TLA_CACHE_DIR"], "")
                    self.assertEqual(env["TLA_NO_CACHE"], "1")
                    self.assertEqual(env["TRACES"], "300")
                    self.assertEqual(
                        env["TLC_WORKERS"], "4" if name.startswith("slow-") else "1"
                    )
                    if name == "traces":
                        self.assertEqual(cmd[0], models.TLA / "tools/trace.sh")
                    else:
                        self.assertEqual(
                            cmd, [models.TLA / "check.sh", *models.plan()[name]]
                        )


if __name__ == "__main__":
    unittest.main()
