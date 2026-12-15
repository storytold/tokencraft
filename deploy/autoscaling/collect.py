"""Collect TokenCraft replica and PostgreSQL signals into a controller snapshot."""

import argparse
from hashlib import sha256
import ipaddress
import json
import os
import re
from pathlib import Path
import subprocess
import sys
import time
from urllib.parse import urlsplit

from controller import MAX_SAMPLE_AGE, ROLES, cpu_utilization, integer, read_object, save_state

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from http_probe import fetch_probes

BINDING_KINDS = ("local", "connector", "poll", "lookup")


def probe_replica(url, token):
    address = urlsplit(url)
    if address.username is not None or address.password is not None or address.fragment or address.query:
        raise ValueError("capacity probe URL cannot contain credentials, query, or fragment")
    if address.path != "/internal/capacity" or not address.hostname:
        raise ValueError("capacity probe URL must target /internal/capacity")
    if address.scheme != "https":
        if address.scheme != "http" or not ipaddress.ip_address(address.hostname).is_loopback:
            raise ValueError("capacity probes require HTTPS or literal loopback HTTP")
    return url, {
        "Authorization": f"Bearer {token}",
        "User-Agent": "TokenCraft-Autoscaling/1",
        "Accept-Encoding": "identity",
    }, 65536


def scrape_replicas(jobs, token):
    requests = [probe_replica(url, token) for _, url in jobs]
    responses = fetch_probes(requests, timeout=8, socket_timeout=4)
    return [json.loads(body) for _, body in responses]


def query_database(psql, reserve, bindings):
    output = subprocess.run([
        psql, "-XqAtw", "--set=ON_ERROR_STOP=1", f"--set=reserve_connections={reserve}",
        f"--set=bindings={json.dumps(bindings)}",
        "--file", str(Path(__file__).with_name("signals.sql")),
    ], check=True, timeout=6, text=True, capture_output=True)
    return json.loads(output.stdout)


def collect(source, token, psql):
    sampled_at = source["observed_at"]
    if type(sampled_at) not in (int, float) or not 0 <= time.time() - sampled_at <= MAX_SAMPLE_AGE:
        raise ValueError("external database and provider signals are missing a fresh observation timestamp")
    reserve = integer(source["reserve_connections"], "reserve_connections", minimum=10)
    jobs = [(role, url) for role in ROLES for url in source[role]["probe_urls"]]
    if len({url for _, url in jobs}) != len(jobs):
        raise ValueError("supply a distinct direct probe URL for every replica")
    if not 1 <= len(jobs) <= 2000:
        raise ValueError("supply between 1 and 2000 replica probe URLs")
    probes = scrape_replicas(jobs, token)
    by_role = {role: [] for role in ROLES}
    seen_instances = set()
    for (role, _), probe in zip(jobs, probes):
        if probe["role"] != role:
            raise ValueError(f"expected a split {role} process")
        instance_id = probe.get("instance_id")
        if not isinstance(instance_id, str) or not re.fullmatch(r"[0-9a-f]{32}", instance_id):
            raise ValueError("capacity probes must report a valid instance ID")
        if instance_id in seen_instances:
            raise ValueError("multiple probe URLs reached the same replica process")
        seen_instances.add(instance_id)
        by_role[role].append(probe)

    worker_bindings = set()
    for probe in by_role["worker"]:
        groups = []
        for kind in BINDING_KINDS:
            digests = probe.get(f"{kind}_bindings")
            if (not isinstance(digests, list) or len(digests) > 512
                    or any(not isinstance(digest, str) or not re.fullmatch(r"[0-9a-f]{64}", digest)
                           for digest in digests)):
                raise ValueError("workers must report valid binding digests for every provider lane")
            groups.append(tuple(sorted(set(digests))))
        worker_bindings.add(tuple(groups))
    if len(worker_bindings) != 1:
        raise ValueError("worker replicas must report matching binding revisions")
    bindings = dict(zip(BINDING_KINDS, worker_bindings.pop()))
    database = query_database(psql, reserve, bindings)
    snapshot = {
        "cell": source["cell"], "observed_at": sampled_at,
        "database": {
            "healthy": source["database_healthy"] is True,
            "primary": database.get("database_primary") is True,
            "additional_connections": database["additional_connections"],
            "admissions_paused": database.get("admissions_paused"),
        },
    }
    for role in ROLES:
        role_source = source[role]
        ready = sum(probe["ready"] is True for probe in by_role[role])
        desired = integer(role_source["desired"], f"{role}.desired", minimum=1)
        instances = sorted(probe["instance_id"] for probe in by_role[role])
        snapshot[role] = {
            "replica_set": sha256("".join(instances).encode("ascii")).hexdigest(),
            "ready": ready, "desired": desired,
            "stable": role_source["stable"] is True and len(by_role[role]) == desired,
            "deployment_version": role_source["deployment_version"],
        }
    snapshot["api"].update(
        cpu_fraction=cpu_utilization(source["api"]["cpu_fraction"]),
        sse_readers=sum(probe["sse_readers"] or 0 for probe in by_role["api"]),
        sse_capacity=sum(probe["sse_capacity"] or 0 for probe in by_role["api"]),
    )
    snapshot["worker"].update(
        active_tasks=sum(probe["provider_tasks"] or 0 for probe in by_role["worker"]),
        task_capacity=sum(probe["provider_capacity"] or 0 for probe in by_role["worker"]),
        oldest_ready_age_seconds=database["oldest_ready_age_seconds"],
        eligible_sample=database["eligible_sample"],
        provider_headroom=source.get("provider_headroom") is True,
    )
    return snapshot


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--source", type=Path, required=True, help="Fresh rollout, CPU, database and provider observations")
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--psql", default="psql")
    args = parser.parse_args()
    token = os.environ.get("TOKENCRAFT_CAPACITY_TOKEN", "")
    source = {}
    try:
        source = read_object(args.source)
        if not re.fullmatch(r"[0-9a-fA-F]{64}", token):
            raise ValueError("TOKENCRAFT_CAPACITY_TOKEN must contain 64 hex characters")
        snapshot = collect(source, token, args.psql)
    except (KeyError, TypeError, ValueError, OSError, subprocess.SubprocessError) as error:
        detail = str(error) if isinstance(error, ValueError) else type(error).__name__
        print(f"Autoscaling collection unavailable ({detail})", file=sys.stderr)
        snapshot = {"available": False}
        if isinstance(source.get("cell"), str):
            snapshot["cell"] = source["cell"]
    save_state(args.output, snapshot)


if __name__ == "__main__":
    main()
