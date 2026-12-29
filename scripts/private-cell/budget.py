"""Estimate a private run using full-price rates and disjoint account windows.

No API access. Supply only non-sensitive metering records. This tool does
not enforce cloud spending or infer invoices from sampled analytics.
"""
from datetime import datetime, timedelta, timezone
from decimal import Decimal, ROUND_CEILING


def units(quantity, unit):
    if type(quantity) is not int or quantity < 0:
        raise ValueError("Expected a nonnegative integer quantity")
    return (quantity + unit - 1) // unit


def dollars(value):
    return value.quantize(Decimal(".01"), rounding=ROUND_CEILING)


def whole_window(rows, windows):
    """Count every account request and CPU sample in every touched UTC minute.

    Specify one billing period at a time. Merge overlapping windows before
    rounding to avoid counting a minute twice. Include both endpoints.
    """
    wanted = set()
    for start, stop in windows:
        if start.utcoffset() is None or stop.utcoffset() is None or start > stop:
            raise ValueError("Expected ordered, timezone-aware endpoints")
        minute = start.astimezone(timezone.utc).replace(second=0, microsecond=0)
        while minute <= stop:
            wanted.add(minute)
            minute += timedelta(minutes=1)
    if not wanted:
        raise ValueError("No deployment windows supplied")
    seen = set()
    requests = cpu_us = 0
    for row in rows:
        minute = datetime.fromisoformat(row["dimensions"]["datetimeMinute"])
        if minute.utcoffset() is None or minute.second or minute.microsecond:
            raise ValueError("Expected a timestamp at a minute boundary")
        if minute in seen:
            raise ValueError("Duplicate minute in account metrics")
        seen.add(minute)
        if minute in wanted:
            requests += units(row["sum"]["requests"], 1)
            cpu_us += units(row["sum"]["cpuTimeUs"], 1)
    if not wanted <= seen:
        raise ValueError("Deployment window is missing usage samples")
    return requests, cpu_us


def worker_cost(requests, cpu_us):
    # Standard Workers prices. Ignore the account's included allowance.
    return units(requests, 10**6) * Decimal(".30") + units(cpu_us, 10**9) * Decimal(".02")


def project(*, prior_usd, ha_monthly_usd, branch_minutes, cell_minutes,
            requests, cpu_us, object_calls, extras_usd, buffer_percent, cap_usd):
    """Return the rounded estimate and signed headroom for twelve standard-2 replicas.

    Include startup, teardown and overlap time in the inputs. extras_usd must
    cover non-compute items such as storage, transfer and any object duration
    overage. Check the plan's included quantities and current rates first.
    """
    for value in (prior_usd, ha_monthly_usd, extras_usd, cap_usd):
        if not isinstance(value, Decimal) or not value.is_finite() or value < 0:
            raise ValueError("Expected a nonnegative, finite Decimal dollar amount")
    if not prior_usd or not ha_monthly_usd or not cap_usd:
        raise ValueError("Missing cost basis for cumulative qualification")
    if not units(branch_minutes, 1) or not units(cell_minutes, 1):
        raise ValueError("Reserve time for both resources")
    units(buffer_percent, 1)
    branch = ha_monthly_usd * branch_minutes / (28 * 24 * 60)
    second = Decimal(".000020") + 6 * Decimal(".0000025") + 12 * Decimal(".00000007")
    compute = dollars(branch + 12 * cell_minutes * 60 * second)
    objects = units(object_calls, 10**6) * Decimal(".15")
    subtotal = prior_usd + compute + worker_cost(requests, cpu_us) + objects + extras_usd
    total = dollars(subtotal * (100 + buffer_percent) / 100)
    return total, cap_usd - total
