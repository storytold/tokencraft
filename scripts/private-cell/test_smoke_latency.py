import copy
import unittest

from smoke_latency import WRITER_MS, check_smoke, verify_release


class SmokeLatency(unittest.TestCase):
    def setUp(self):
        self.pin = dict(revision="e" * 40, branch_id="disposable", evidence_sha256="a" * 64)
        self.stats = dict(
            scope=dict(phase="smoke", revision=self.pin["revision"], branch_id=self.pin["branch_id"]),
            evidence_sha256=self.pin["evidence_sha256"], throughput_passed=True,
            completed_full_schedule=True, offered_seconds=20, planned=960, offered=960,
            outcomes={"ok": 960}, sampler_exit=0, fleet_during_offer=dict(
                attempted=4, valid=4, intervals=3, breaks=0, covered_seconds=16.573,
                roles={role: dict(replicas=[
                    dict(ordinal=n, writer_samples=3, writer_failures=0, mean_query_ms=15,
                         mean_checkout_ms=0) for n in (4, 1, 3, 2)])
                    for role in ("requests", "api", "workflows")}))

    def test_one_slow_worker_cannot_hide_in_fleet_mean(self):
        row = self.stats["fleet_during_offer"]["roles"]["requests"]["replicas"][0]
        row["mean_query_ms"] = WRITER_MS
        self.assertEqual(check_smoke(self.stats, **self.pin)["requests-4"], WRITER_MS)
        row["mean_query_ms"] += 0.001
        with self.assertRaisesRegex(ValueError, "requests-4"):
            check_smoke(self.stats, **self.pin)

    def test_independent_pins(self):
        for key, wrong in [("branch_id", "other"), ("revision", "f" * 40),
                           ("evidence_sha256", "b" * 64), ("branch_id", "")]:
            with self.subTest(key=key):
                self.assertRaises(ValueError, check_smoke, self.stats, **{**self.pin, key: wrong})

    def test_incomplete_or_malformed_measurements(self):
        fleet = self.stats["fleet_during_offer"]
        row = fleet["roles"]["workflows"]["replicas"][1]
        for obj, changes in [
            (self.stats, dict(sampler_exit=1, throughput_passed=False, completed_full_schedule=False,
                              offered=959, offered_seconds=21, planned=0)),
            (self.stats["scope"], dict(phase="short")),
            (fleet, dict(covered_seconds=14.9, intervals=2, breaks=1, valid=3, roles={})),
            (row, dict(ordinal=4, writer_samples=2, writer_failures=1,
                       mean_query_ms=float("nan"), mean_checkout_ms=-1)),
            (row, dict(ordinal=True, writer_failures=False, mean_query_ms=float("inf"))),
            (row, dict(mean_query_ms=None, mean_checkout_ms=True, writer_samples=2.5)),
        ]:
            for name, value in changes.items():
                with self.subTest(field=name, value=value):
                    previous = obj[name]
                    obj[name] = value
                    self.assertRaises(ValueError, check_smoke, self.stats, **self.pin)
                    obj[name] = previous
        missing = copy.deepcopy(self.stats)
        del missing["fleet_during_offer"]["roles"]["api"]["replicas"][2]
        self.assertRaises(ValueError, check_smoke, missing, **self.pin)

    def test_release_must_match_independent_offer_evidence(self):
        evidence = dict(self.stats, invalid_rows={}, transport_exit_code=0,
                        scope=self.stats["scope"].copy())
        deployment = {"branch_id": self.pin["branch_id"]}
        revision = self.pin["revision"]
        self.assertEqual(len(verify_release(self.stats, evidence, deployment, revision)), 12)
        for key, value in dict(scope={}, evidence_sha256="f" * 64, throughput_passed=False,
                               planned=0, outcomes={}, invalid_rows={"bad": 1},
                               transport_exit_code=1).items():
            with self.subTest(key=key):
                self.assertRaises(ValueError, verify_release, self.stats, {**evidence, key: value},
                                  deployment, revision)
