import unittest
from datetime import datetime, timedelta, timezone

from admission_pressure import admission_pressure


class AdmissionPressure(unittest.TestCase):
    def setUp(self):
        start = datetime(2026, 1, 1, tzinfo=timezone.utc)
        self.stats = dict(start_utc=start.isoformat(), by_operation={
            name: {"ok": n} for name, n in dict(chat=288, media=192, workflow=192, usage=192, status=96).items()})
        self.samples = [dict(private_apis=dict(
            utc=(start + timedelta(seconds=j)).isoformat(), round_trip_ms=45, valid=True,
            rows=[dict(api=i, instance=str(i), admission_capacity=8,
                       permit=dict(samples=1000 + 8*j, micros=10**9 + 8*j*180000))
                  for i in range(1, 5)])) for j in range(20)]

    def test_bound_on_permit_time(self):
        estimate = admission_pressure(self.stats, self.samples)
        self.assertEqual(estimate["budget_ms"], 186.047)
        self.assertEqual(estimate["mean_hold_ms"], 180)
        self.assertTrue(estimate["enough"])
        for entry in self.samples:
            for row in entry["private_apis"]["rows"]:
                row["permit"]["micros"] += (row["permit"]["samples"] - 1000) * 10_000
        self.assertFalse(admission_pressure(self.stats, self.samples)["enough"])

    def test_reject_resets_gaps_and_wrong_mix(self):
        for samples in [[], self.samples[:14], self.samples[:3] + self.samples[7:],
                        self.samples[:5] + self.samples]:
            self.assertRaises(ValueError, admission_pressure, self.stats, samples)
        row = self.samples[8]["private_apis"]["rows"][1]
        for key, value in dict(instance="replacement", admission_capacity=9, api=True,
                               permit=dict(samples=0, micros=5)).items():
            with self.subTest(key=key):
                save = row[key]
                row[key] = value
                self.assertRaises(ValueError, admission_pressure, self.stats, self.samples)
                row[key] = save
        self.stats["by_operation"]["chat"]["ok"] = 0
        self.assertRaises(ValueError, admission_pressure, self.stats, self.samples)
