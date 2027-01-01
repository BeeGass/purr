"""Negative controls for the controller campaign inventory and population checks."""

import unittest
from pathlib import Path

import check

__all__ = []

_STUDY = Path(__file__).resolve().parents[1] / "results" / "controller-study"


def _change(records, key, **fields):
    return {**records, key: {**records[key], **fields}}


class CampaignTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.queue = check._read(_STUDY / "queue.csv")
        cls.cal = check._index(
            check._read(_STUDY / "calibration.csv"), "seed scenario estimator elapsed_pct size"
        )
        cls.actor = check._index(check._read(_STUDY / "actor.csv"), "event")
        cls.cost = check._index(check._read(_STUDY / "cost.csv"), "operation size readers")

    def test_wrong_dimensions_even_when_all_policies_match(self):
        check._workload(self.queue, 19)
        for field, value in (("slots", "64"), ("jobs", "48"), ("load", "0.1")):
            with self.subTest(field=field), self.assertRaises(ValueError):
                check._workload([{**r, field: value} for r in self.queue], 19)

    def test_missing_or_inconsistent_calibration_bands(self):
        check._calibration(self.cal, 19)
        overall = ("1", "trained", "iekf", "50", "all")
        wide = (*overall[:-1], "wide")
        changes = (
            {k: r for k, r in self.cal.items() if k[-1] == "all"},
            _change(self.cal, overall, jobs="1"),
            _change(self.cal, wide, censored="1"),
            _change(self.cal, wide, mae_s="nan"),
            _change(self.cal, wide, cover80="2"),
            _change(self.cal, overall, crps_s="0"),
            _change(self.cal, overall, nees_intrinsic=""),
            _change(self.cal, overall, nis_n="0"),
        )
        for index, altered in enumerate(changes):
            with self.subTest(index=index), self.assertRaises(ValueError):
                check._calibration(altered, 19)

    def test_actor_requires_all_events_and_paired_timings(self):
        check._actor(self.actor)
        for altered in (
            {k: r for k, r in self.actor.items() if k != ("try_send",)},
            _change(self.actor, ("submit_to_read",), samples="127"),
            _change(self.actor, ("expired_lookup",), advice_available="true"),
            _change(self.actor, ("try_send",), max_ns="999999999999"),
        ):
            with self.assertRaises(ValueError):
                check._actor(altered)

    def test_operation_identity_and_sample_counts(self):
        check._costs(self.cost, 19)
        key = ("snapshot_lookup", "16384", "4")
        replaced = dict(self.cost)
        replaced["unmeasured", "16384", "4"] = replaced.pop(key)
        for altered in (
            replaced,
            _change(self.cost, key, samples="16384"),
            _change(self.cost, key, p999_ns=""),
            _change(self.cost, key, mean_ns="inf"),
            _change(self.cost, key, p50_ns="-1"),
        ):
            with self.assertRaises(ValueError):
                check._costs(altered, 19)

    def test_quick_measurements_cannot_substitute_for_full(self):
        plan = check._cost_plan(quick=True)
        self.assertEqual(plan["Ieks_cold_replay", "16", "1"], 8)
        self.assertEqual(plan["snapshot_lookup", "16384", "4"], 4096)
        self.assertEqual(plan["full_tick_active_and_pending_each", "10000", "1"], 3)
        quick = {
            k: dict(r, samples=str(plan[k]), p999_ns=r["p999_ns"] if plan[k] >= 1000 else "")
            for k, r in self.cost.items()
        }
        check._costs(quick, 1)
        with self.assertRaises(ValueError):
            check._costs(quick, 19)
        with self.assertRaises(ValueError):
            check._calibration(self.cal, 1)


if __name__ == "__main__":
    unittest.main()
