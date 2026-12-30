import unittest

from dispatch_capacity import dispatch_capacity


def measure(media, chat=78, seconds=1):
    offers = {k: seconds * count for k, count in
              dict(chat=78, media=52, workflow=52, status=26, usage=52).items()}
    return dispatch_capacity(seconds, offers, dict(media=media, chat=chat))


class DispatchCapacity(unittest.TestCase):
    def test_floor(self):
        result = measure(136)
        self.assertEqual(result["minimum_media_jobs"], 136)
        self.assertEqual(result["minimum_total_jobs"], 214)
        self.assertEqual(result["optimistic_max_calls"], 250)
        self.assertEqual(measure(135)["unavoidable_shortfall_calls"], 1)

    def test_compensating_for_chat_misses(self):
        self.assertEqual(measure(156, 68)["minimum_media_given_observed_chat"], 156)
        self.assertIsNone(measure(156, 67)["minimum_media_given_observed_chat"])
        self.assertEqual(measure(156, 67)["optimistic_max_calls"], 249)
        self.assertEqual(measure(156)["optimistic_max_calls"], 260)

    def test_short_window(self):
        result = measure(9178, 8743, 120)
        self.assertEqual(result["optimistic_max_calls"], 25812)
        self.assertEqual(result["minimum_media_given_observed_chat"], 17554)
        self.assertEqual(result["unavoidable_shortfall_calls"], 4188)

    def test_maximum_matches_all_possible_direct_workflow_splits(self):
        for media in range(157):
            best = max(direct + min(52, (media - direct) // 2)
                       for direct in range(min(media, 52) + 1))
            self.assertEqual(measure(media)["optimistic_max_calls"], 156 + best)

    def test_malformed_or_unrelated_inputs(self):
        for args in [(True,), (157,), (-1,), (4, 79), (4, 1.0), (4, 1, 0), (1, 1, True)]:
            with self.assertRaises(ValueError):
                measure(*args)
        with self.assertRaises(ValueError):
            dispatch_capacity(1, {"chat": 260}, {"media": 0, "chat": 78})
