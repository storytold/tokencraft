"""Check the pinned private cell using two authenticated, parsed observations."""
from __future__ import annotations

from collections import Counter

POOLS = {"api": 13, "requests": 22, "workflows": 10}


def check_capacity(api: dict, fleet: dict) -> None:
    """Require a complete fleet and the same limits in both observation paths."""
    for snapshot, size in ((api, 4), (fleet, 12)):
        if (snapshot.get("valid") is not True or not isinstance(snapshot.get("rows"), list)
                or len(snapshot["rows"]) != size):
            raise ValueError("Incomplete capacity snapshot")
    expected = Counter((role, n) for role in POOLS for n in range(1, 5))
    seen = Counter()
    limits = {}
    for row in fleet["rows"]:
        role, n = row["lane"], row["ordinal"]
        if role not in POOLS or type(n) is not int:
            raise ValueError("Unknown replica")
        seen[role, n] += 1
        gauges = row["gauges"]
        pool = gauges["database_pool_capacity"]
        if type(pool) is not int or pool != POOLS[role]:
            raise ValueError("Unexpected pool size")
        if role in ("api", "workflows"):
            # capacity.rs reserves two slots. write_capacity.rs reserves two more.
            limit = gauges["admission_capacity"]
            if type(limit) is not int or limit != pool - 4:
                raise ValueError("Admission capacity does not match pool")
            if role == "api":
                limits[n] = limit
    if seen != expected or len({r["instance"] for r in fleet["rows"]}) != 12:
        raise ValueError("Missing or duplicate replica")
    for row in api["rows"]:
        n = row["api"]
        if (type(n) is not int or n not in limits or type(row["admission_capacity"]) is not int
                or row["admission_capacity"] != limits.pop(n)
                or type(row["sse_capacity"]) is not int or row["sse_capacity"] != 128):
            raise ValueError("Inconsistent API admission or stream capacity")
