"""Stop a private qualification before ramping up on a slow writer path."""
from __future__ import annotations

import math
import re

from startup_capacity import POOLS

# The 20 s reference smoke saw at most 27.286 ms per replica. Allow 10%
# variance rounded up to the next ms. This is a spending guard, not an SLO.
WRITER_MS = 31


def _integer(n, minimum=0):
    return type(n) is int and n >= minimum


def _duration(ms):
    return type(ms) in (float, int) and 0 <= ms <= 20_000 and math.isfinite(ms)


def check_smoke(stats, *, revision, branch_id, evidence_sha256):
    """Return per-replica timings or raise ValueError. Supply independent launch pins."""
    try:
        return _check(stats, revision, branch_id, evidence_sha256)
    except (TypeError, KeyError, AttributeError) as exc:
        raise ValueError("Incomplete smoke observations") from exc


def _check(stats, revision, branch_id, evidence_sha256):
    scope = stats["scope"]
    if (not re.fullmatch("[0-9a-f]{40}", revision)
            or not isinstance(branch_id, str) or not branch_id.strip()
            or not re.fullmatch("[0-9a-f]{64}", evidence_sha256)
            or scope["phase"] != "smoke" or scope["revision"] != revision
            or scope["branch_id"] != branch_id or stats["evidence_sha256"] != evidence_sha256):
        raise ValueError("Smoke result does not match this deployment")
    if (stats["throughput_passed"] is not True or stats["completed_full_schedule"] is not True
            or stats["offered_seconds"] != 20 or stats["offered"] != 960 or stats["planned"] != 960
            or not _integer(stats["sampler_exit"]) or stats["sampler_exit"]):
        raise ValueError("Incomplete smoke schedule or sampler failure")
    fleet = stats["fleet_during_offer"]
    if (not _integer(fleet["attempted"], 4) or fleet["valid"] != fleet["attempted"]
            or not _integer(fleet["valid"], 4) or not _integer(fleet["intervals"], 3) or fleet["intervals"] != fleet["valid"] - 1
            or not _integer(fleet["breaks"]) or fleet["breaks"]
            or not _duration(fleet["covered_seconds"])
            or not 15 <= fleet["covered_seconds"] <= 20 or set(fleet["roles"]) != set(POOLS)):
        raise ValueError("Insufficient continuous fleet coverage")

    timings = {}
    slow = []
    for role in POOLS:
        rows = fleet["roles"][role]["replicas"]
        if (not isinstance(rows, list) or len(rows) != 4
                or any(not _integer(r["ordinal"]) for r in rows)
                or {r["ordinal"] for r in rows} != {1, 2, 3, 4}):
            raise ValueError("Missing or duplicate replica")
        for row in rows:
            name = f'{role}-{row["ordinal"]}'
            ms = row["mean_query_ms"]
            if (not _integer(row["writer_samples"], 3) or not _integer(row["writer_failures"])
                    or row["writer_failures"] or not _duration(ms) or not ms
                    or not _duration(row["mean_checkout_ms"])):
                raise ValueError(f"Unreliable writer samples on {name}")
            timings[name] = ms
            if ms > WRITER_MS:
                slow.append(name)
    if slow:
        raise ValueError(f"Mean writer query above {WRITER_MS} ms on " + ", ".join(slow))
    return timings


def verify_release(stats, evidence, deployment, revision):
    """Use the existing independent offer proof and deployment inventory."""
    if (not isinstance(stats, dict) or not isinstance(evidence, dict)
            or not isinstance(deployment, dict) or evidence.get("scope") != stats.get("scope")
            or evidence.get("throughput_passed") is not True
            or evidence.get("completed_full_schedule") is not True
            or evidence.get("invalid_rows") != {} or not _integer(evidence.get("transport_exit_code"))
            or evidence["transport_exit_code"] != 0
            or not isinstance(evidence.get("outcomes"), dict)
            or not all(_integer(value) for value in evidence["outcomes"].values())
            or sum(evidence["outcomes"].values()) != 960
            or any(evidence.get(key) != stats.get(key) for key in ("planned", "offered", "outcomes"))):
        raise ValueError("Offer proof failed or disagrees with smoke statistics")
    return check_smoke(stats, revision=revision, branch_id=deployment.get("branch_id"),
                       evidence_sha256=evidence.get("evidence_sha256"))


if __name__ == "__main__":
    from admission_pressure import admission_pressure
    import argparse
    import json
    from pathlib import Path

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path, help="Private trial evidence directory")
    parser.add_argument("revision", help="Verified image source revision")
    args = parser.parse_args()

    def read(name):
        with (args.directory / name).open(encoding="utf-8") as source:
            return json.load(source)

    try:
        stats = read("smoke.stats.json")
        timings = verify_release(stats, read("smoke/throughput-evidence.json"),
                                 read("confirmed-ha.json"), args.revision)
        with (args.directory / "smoke.samples").open(encoding="utf-8") as stream:
            pressure = admission_pressure(stats, map(json.loads, stream))
        if not pressure["enough"]:
            raise ValueError("Observed admission hold exceeds the budget for 250 completions/s")
        result = {"writer_ms": timings, "admission": pressure}
    except (OSError, ValueError) as error:
        parser.exit(1, f"Stop before short load. {error}\n")
    print(json.dumps(result, sort_keys=True))
