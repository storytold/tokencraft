"""Verify that a suspended rehearsal preserves its evidence without catching up."""

from contextlib import redirect_stdout
from io import StringIO
import json
import unittest
from unittest.mock import patch

import soak_live_rehearsal as rehearsal


class FixtureLoad(rehearsal.Load):
    def ready(self):
        pass

    def request(self, operation, index):
        return {"operation": operation, "index": index, "code": "ok"}


class OfferSchedule(unittest.TestCase):
    def fixture(self, clients):
        return FixtureLoad(None, {
            "scope": {"project_id": "fixture"}, "workflow": {"id": "workflow"}, "project_key": "fixture",
        }, clients)

    def test_on_time_workload_offers_every_request(self):
        elapsed = 0.0

        def sleep(delay):
            nonlocal elapsed
            elapsed += delay

        clients, events = StringIO(), StringIO()
        with (patch.object(rehearsal, "monotonic", lambda: elapsed),
              patch.object(rehearsal, "time", lambda: elapsed), patch.object(rehearsal, "sleep", sleep),
              redirect_stdout(events)):
            self.fixture(clients).run(rate=4, seconds=2, failover_at=0)

        offers = [json.loads(line) for line in clients.getvalue().splitlines()]
        self.assertEqual(sorted(row["index"] for row in offers), list(range(8)))
        self.assertEqual(json.loads(events.getvalue().splitlines()[-1])["kind"], "finished")

    def test_host_pause_stops_before_failover_boundary_and_records_outstanding_rows(self):
        for monotonic_advances_in_sleep in (False, True):
            with self.subTest(monotonic_advances_in_sleep=monotonic_advances_in_sleep):
                elapsed = wall = 0.0

                def sleep(delay):
                    nonlocal elapsed, wall
                    elapsed += delay
                    wall += delay
                    if elapsed == 2.0:
                        wall += 15
                        if monotonic_advances_in_sleep:
                            elapsed += 15

                clients, events = StringIO(), StringIO()
                fixture = self.fixture(clients)
                with (patch.object(rehearsal, "monotonic", lambda: elapsed),
                      patch.object(rehearsal, "time", lambda: wall), patch.object(rehearsal, "sleep", sleep),
                      redirect_stdout(events)):
                    with self.assertRaisesRegex(rehearsal.StopLoad, "behind schedule"):
                        fixture.run(rate=4, seconds=30, failover_at=5)

                offers = [json.loads(line) for line in clients.getvalue().splitlines()]
                self.assertEqual(sorted(row["index"] for row in offers), list(range(8)))
                journal = [json.loads(line) for line in events.getvalue().splitlines()]
                self.assertEqual([event["kind"] for event in journal], ["started", "progress", "stopped_early"])
                self.assertEqual(journal[-1]["offered"], 8)
