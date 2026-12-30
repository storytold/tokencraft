"""Capacity screen for the private 260/s, 70% submission schedule."""
from datetime import datetime
from math import isfinite

# Even if every one of the 78 read-only offers/s succeeds, the 250/s goal
# still requires at least 172 successfully admitted submissions/s.
REQUIRED = 250 - 78


def admission_pressure(stats, samples):
    """Estimate slot demand at the observed mean hold time, ignoring queueing."""
    try:
        return _measure(stats, samples)
    except (TypeError, KeyError, AttributeError, OverflowError) as exc:
        raise ValueError("Invalid API admission sample") from exc


def _measure(stats, samples):
    start = datetime.fromisoformat(stats["start_utc"])
    mix = {}
    for name, outcomes in stats["by_operation"].items():
        if any(type(v) is not int or v < 0 for v in outcomes.values()):
            raise ValueError("Invalid operation counts")
        mix[name] = sum(outcomes.values())
    if start.utcoffset() is None or mix != dict(chat=288, media=192, workflow=192, usage=192, status=96):
        raise ValueError("Unexpected smoke mix or clock")

    first = previous = None
    prior_time = None
    readings = 0
    for sample in samples:
        if "private_apis" not in sample:
            continue
        probe = sample["private_apis"]
        elapsed = (datetime.fromisoformat(probe["utc"]) - start).total_seconds()
        if not 0 <= elapsed < 20:
            continue
        duration = probe["round_trip_ms"]
        if (probe["valid"] is not True or type(duration) not in (int, float)
                or not isfinite(duration) or duration < 0):
            raise ValueError("Invalid API observation")
        if elapsed + duration / 1000 >= 20:
            continue
        if prior_time is not None and not 0 < elapsed - prior_time < 3:
            raise ValueError("Discontinuous admission measurements")
        current = {}
        for row in probe["rows"]:
            slot, instance = row["api"], row["instance"]
            capacity = row["admission_capacity"]
            count, micros = row["permit"]["samples"], row["permit"]["micros"]
            if (any(type(v) is not int or v < 0 for v in (slot, capacity, count, micros))
                    or slot not in range(1, 5) or slot in current or not capacity
                    or not isinstance(instance, str) or not instance):
                raise ValueError("Invalid admission counters")
            if previous:
                peer, limit, n, us = previous[slot]
                if (peer, limit) != (instance, capacity) or count < n or micros < us:
                    raise ValueError("Admission replica or counters changed")
            current[slot] = (instance, capacity, count, micros)
        if len({r[0] for r in current.values()}) != 4:
            raise ValueError("Incomplete API cohort")
        if first is None:
            first, since = current, elapsed
        readings += 1
        previous, prior_time = current, elapsed

    if readings < 12 or prior_time - since < 15:
        raise ValueError("Insufficient admission coverage")
    if any(previous[i][2] <= first[i][2] or previous[i][3] <= first[i][3] for i in first):
        raise ValueError("Missing permit activity")
    count = sum(previous[i][2] - first[i][2] for i in first)
    micros = sum(previous[i][3] - first[i][3] for i in first)
    slots = sum(row[1] for row in first.values())
    if count > 672 or count < 300:
        raise ValueError("Unexpected number of permit samples")
    return dict(slots=slots, samples=count, mean_hold_ms=round(micros / count / 1000, 3),
                budget_ms=round(slots * 1000 / REQUIRED, 3),
                estimated_admissions_s=round(slots * count * 1_000_000 / micros, 3),
                enough=slots * count * 1_000_000 >= REQUIRED * micros)
