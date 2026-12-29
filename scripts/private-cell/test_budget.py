import unittest
from datetime import datetime, timedelta, timezone
from decimal import Decimal as D

from budget import project, whole_window, worker_cost


class UsageTests(unittest.TestCase):
    start = datetime(2026, 1, 1, tzinfo=timezone.utc)
    minute = timedelta(minutes=1)

    def rows(self):
        for i in range(4):
            yield {"dimensions": {"datetimeMinute": (self.start + i*self.minute).isoformat()},
                   "sum": {"requests": i+1, "cpuTimeUs": 1000}}

    def test_overlapping_and_partial_minutes(self):
        windows = [(self.start + timedelta(seconds=12), self.start + self.minute),
                   (self.start + self.minute, self.start + 2*self.minute)]
        self.assertEqual(whole_window(self.rows(), windows), (6, 3000))
        self.assertEqual(worker_cost(1_000_001, 1_000_000_001), D(".64"))

    def test_missing_duplicate_and_negative_samples(self):
        rows = list(self.rows())
        invalid = {"dimensions": rows[0]["dimensions"], "sum": {"requests": -1, "cpuTimeUs": 0}}
        for items in [rows[1:], rows + rows, [invalid, *rows[1:]]]:
            with self.assertRaises(ValueError):
                whole_window(items, [(self.start, self.start + self.minute)])

    def test_combined_limit_includes_teardown_and_prior_runs(self):
        inputs = dict(prior_usd=D("17.16"), ha_monthly_usd=D("570"), branch_minutes=65,
                      cell_minutes=35, requests=200_000, cpu_us=10_000_000_000,
                      object_calls=600_000, extras_usd=D("0"), buffer_percent=10, cap_usd=D(25))
        self.assertEqual(project(**inputs), (D("21.61"), D("3.39")))
        inputs.update(branch_minutes=125, cell_minutes=103, requests=1_500_000,
                      cpu_us=75_000_000_000, object_calls=4_500_000)
        self.assertEqual(project(**inputs), (D("26.89"), D("-1.89")))
        with self.assertRaises(ValueError):
            project(**{**inputs, "prior_usd": D("NaN")})
