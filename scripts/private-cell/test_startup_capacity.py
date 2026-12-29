import unittest

from startup_capacity import check_capacity


class StartupCapacity(unittest.TestCase):
    def setUp(self):
        self.api = dict(valid=True, rows=[
            dict(api=n, admission_capacity=8, sse_capacity=128) for n in range(1, 5)])
        self.fleet = dict(valid=True, rows=[
            dict(lane=lane, ordinal=n, instance=f"{lane}-{n}",
                 gauges=dict(database_pool_capacity=pool, admission_capacity=slots))
            for lane, pool, slots in [("api", 12, 8), ("requests", 15, 0), ("workflows", 10, 6)]
            for n in range(1, 5)])

    def test_current_fleet(self):
        self.api["rows"].reverse()
        check_capacity(self.api, self.fleet)

    def test_reject_stale_limit_even_if_both_paths_agree(self):
        self.api["rows"][0]["admission_capacity"] = 11
        self.assertRaises(ValueError, check_capacity, self.api, self.fleet)
        self.fleet["rows"][0]["gauges"]["admission_capacity"] = 11
        self.assertRaises(ValueError, check_capacity, self.api, self.fleet)

    def test_reject_drift_and_missing_replicas(self):
        for target, key, value in [
                (self.api, "valid", False), (self.fleet, "valid", False),
                (self.fleet["rows"][4]["gauges"], "database_pool_capacity", 14),
                (self.fleet["rows"][8]["gauges"], "admission_capacity", 7),
                (self.fleet["rows"][3], "ordinal", 2),
                (self.fleet["rows"][6], "instance", "api-1"),
                (self.api["rows"][2], "api", 1), (self.api["rows"][0], "sse_capacity", 256)]:
            with self.subTest(key=key):
                old = target[key]
                target[key] = value
                self.assertRaises(ValueError, check_capacity, self.api, self.fleet)
                target[key] = old
