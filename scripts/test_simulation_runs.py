"""Check simulation coverage, replay, dispatch validation and failure propagation."""

from __future__ import annotations

import subprocess
import sys
import tempfile
import unittest
from itertools import pairwise
from pathlib import Path

from simulation_runs import seeds

__all__ = []


class SimulationRuns(unittest.TestCase):
    def test_exact_coverage(self) -> None:
        for nightly, shards, faults, fuzz in (
            (False, 4, 50_000, 3_000),
            (False, 8, 100_000, 6_000),
            (True, 8, 1_000_000, 50_000),
        ):
            for mode, total in ((False, faults), (True, fuzz), (False, 17), (True, 1)):
                blocks = [
                    seeds(42, nightly, mode, total, i, shards) for i in range(shards)
                ]
                self.assertEqual(sum(map(len, blocks)), total)
                self.assertEqual(blocks[-1].stop - blocks[0].start, total)
                for left, right in pairwise(blocks):
                    self.assertEqual(left.stop, right.start)
                self.assertEqual(blocks[0], seeds(42, nightly, mode, total, 0, shards))

    def test_disjoint_runs_and_modes(self) -> None:
        blocks = sorted(
            (
                seeds(run, nightly, fuzz, 100_000 if fuzz else 1_000_000, 0, 1)
                for run in (1, 2, 1_000_000)
                for nightly in (True, False)
                for fuzz in (True, False)
            ),
            key=lambda block: block.start,
        )
        for left, right in pairwise(blocks):
            self.assertLessEqual(left.stop, right.start)

    def test_dispatch_bounds(self) -> None:
        for run, total, index, count in (
            (0, 1, 0, 1),
            (1 << 64, 1, 0, 1),
            (1, 0, 0, 1),
            (1, 1_000_001, 0, 1),
            (1, 1, -1, 2),
            (1, 1, 2, 2),
        ):
            with self.assertRaises(ValueError):
                seeds(run, False, False, total, index, count)

    def test_both_modes_run_after_failure(self) -> None:
        script = Path(__file__).resolve().with_name("simulation_runs.py")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            stub = root / "target/release/purr-sim"
            stub.parent.mkdir(parents=True)
            stub.write_text('#!/bin/sh\necho "$@"\n[ "$1" = fuzz ]\n', encoding="utf-8")
            stub.chmod(0o755)
            base = [sys.executable, str(script), "--run", "42", "--shard", "0"]
            cmd = [*base, "nightly", "--shards", "8", "--logs", "out"]
            for bad in ("-1", "0", "100001", "abc", "1.25"):
                result = subprocess.run(
                    [*cmd, "--fuzz", bad], cwd=root, capture_output=True, check=False
                )
                self.assertEqual(result.returncode, 2)
                self.assertFalse((root / "out").exists())
            result = subprocess.run(cmd, cwd=root, capture_output=True, check=False)
            self.assertEqual(result.returncode, 1)
            summary = (root / "out/summary.txt").read_text(encoding="utf-8")
            self.assertIn("faults exit=1", summary)
            self.assertIn("fuzz exit=0", summary)
            self.assertIn("--seeds 125000\n", summary)
            self.assertIn("--seeds 6250\n", summary)
            for mode in ("faults", "fuzz"):
                self.assertIn(
                    (root / f"out/{mode}.log").read_text(encoding="utf-8"), summary
                )
            result = subprocess.run(
                [*base, "ci", "--shards", "4", "--logs", "ci"],
                cwd=root,
                capture_output=True,
                check=False,
            )
            self.assertEqual(result.returncode, 1)
            summary = (root / "ci/summary.txt").read_text(encoding="utf-8")
            self.assertIn("--seeds 12500\n", summary)
            self.assertIn("--seeds 750\n", summary)


if __name__ == "__main__":
    unittest.main()
