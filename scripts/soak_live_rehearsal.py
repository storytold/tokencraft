"""Offer mixed load to a revision-pinned synthetic tenant and audit its receipts."""

import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timezone
from hashlib import sha256
from http.client import HTTPConnection, HTTPSConnection, HTTPException
import json
from pathlib import Path
import re
from secrets import token_hex
from threading import BoundedSemaphore, Lock, local
from time import monotonic, sleep, time
from urllib.parse import urlsplit


OPERATIONS = ("chat", "media", "workflow", "usage", "chat", "status", "media", "chat", "usage", "workflow")
MUTATIONS = {"chat", "media", "workflow"}
RECEIPT = re.compile(r"(?:req|wfr)_[a-z0-9]{26}")
HOSTED_RATE_LIMIT = 48
LOOPBACK_RATE_LIMIT = 160
MAX_OFFER_LAG_SECONDS = 1


def utc():
    return datetime.now(timezone.utc).isoformat()


class StopLoad(RuntimeError):
    """Raised when the rehearsal can no longer safely offer its planned load."""


class Gateway:
    def __init__(self, origin, revision):
        address = urlsplit(origin)
        if (address.scheme, address.hostname) not in {
            ("https", "tokencraft-console.brandon-396.workers.dev"), ("http", "127.0.0.1"),
        } or address.username or address.password or address.path not in ("", "/") or address.query or address.fragment:
            raise ValueError("Use the production HTTPS origin or a disposable loopback gateway")
        if not re.fullmatch(r"[a-f0-9]{40}", revision):
            raise ValueError("Supply the full gateway revision")
        self.address, self.revision = address, revision
        self.connections = local()

    def request(self, path, token=None, *, body=None, intent=None, stream=False):
        client = getattr(self.connections, "client", None)
        if client is None:
            cls = HTTPSConnection if self.address.scheme == "https" else HTTPConnection
            client = self.connections.client = cls(self.address.hostname, self.address.port, timeout=20)
        headers = {"User-Agent": "TokenCraft synthetic capacity rehearsal"}
        if token:
            headers["Authorization"] = f"Bearer {token}"
        if body is not None:
            headers["Content-Type"] = "application/json"
            headers["Idempotency-Key"] = intent
        if stream:
            headers["Accept"] = "text/event-stream"
        receipt = location = acknowledged = None
        status = 0
        try:
            client.request("GET" if body is None else "POST", path, json.dumps(body) if body is not None else None, headers)
            with client.getresponse() as response:
                status = response.status
                reported_revision = response.headers.get("TokenCraft-Source-Revision")
                if reported_revision != self.revision and (reported_revision or response.status < 500):
                    raise StopLoad("The gateway revision changed during the rehearsal")
                location = response.headers.get("Location")
                receipt = response.headers.get("TokenCraft-Request-Id")
                if location and not receipt and body is not None:
                    receipt = urlsplit(location).path.rstrip("/").rsplit("/", 1)[-1]
                if receipt and body is not None:
                    acknowledged = utc()
                if stream and response.status == 200:
                    for raw in response:
                        if not raw.startswith(b"data: "):
                            continue
                        data = raw[6:].strip()
                        if data == b"[DONE]":
                            return response.status, "ok", receipt, location, acknowledged, None
                        event = json.loads(data)
                        if "error" in event:
                            return response.status, event["error"].get("code", "stream_error"), receipt, location, acknowledged, None
                    return response.status, "stream_interrupted", receipt, location, acknowledged, None
                raw = response.read(1 << 20)
                payload = json.loads(raw) if raw and response.headers.get_content_type() == "application/json" else {}
                code = payload.get("error", {}).get("code", f"http_{response.status}") if response.status >= 400 else "ok"
                return response.status, code, receipt, location, acknowledged, payload
        except (OSError, HTTPException, ValueError):
            client.close()
            self.connections.client = None
            return status, "transport_error", receipt, location, acknowledged, None
        except StopLoad:
            client.close()
            self.connections.client = None
            raise
        finally:
            if stream:
                # The final SSE event can precede the HTTP chunk terminator.
                # Discard this connection so the next request starts on a clean socket.
                client.close()
                self.connections.client = None


class Load:
    def __init__(self, gateway, keys, out):
        self.gateway, self.keys, self.out = gateway, keys, out
        self.nonce = token_hex(12)
        project = keys["scope"]["project_id"]
        workflow = keys["workflow"]["id"]
        self.workflow = f"/v1/projects/{project}/workflow-endpoints/{workflow}/runs"
        self.project_key = keys["project_key"]
        self.lock = Lock()
        self.status = None
        self.outcomes = Counter()
        self.failed = []

    def request(self, operation, index):
        intent = f"rehearsal-{self.nonce}-{index}" if operation in MUTATIONS else None
        target, token, body = "/v1/usage", self.project_key, None
        if operation == "chat":
            target = "/v1/chat/completions"
            body = {"model": "rehearsal-chat", "messages": [{"role": "user", "content": intent}],
                    "max_completion_tokens": 32, "stream": True}
        elif operation == "media":
            target = "/v1/image"
            body = {"model": "rehearsal-media", "prompt": intent, "task": "text_to_image", "count": 1, "aspect_ratio": "1:1"}
        elif operation == "workflow":
            token = self.keys["workflow"]["keys"][int(index) % len(self.keys["workflow"]["keys"])]
            target, body = self.workflow, {"inputs": {}}
        elif operation == "status":
            target = self.status
        started = utc()
        opened = monotonic()
        try:
            status, code, receipt, location, acknowledged, _ = self.gateway.request(
                target, token, body=body, intent=intent, stream=operation == "chat",
            )
            if operation == "media" and code == "ok" and location and self.status is None:
                self.status = location
        except (HTTPException, OSError, ValueError):
            status, code, receipt, acknowledged = 0, "transport_error", None, None
        return {"operation": operation, "index": index, "intent": intent, "started_at": started, "finished_at": utc(),
                "acknowledged_at": acknowledged,
                "status": status, "code": code, "receipt": receipt if receipt and RECEIPT.fullmatch(receipt) else None,
                "duration_ms": round((monotonic() - opened) * 1000, 2)}

    def record(self, row):
        with self.lock:
            self.outcomes[row["code"]] += 1
            self.out.write(json.dumps(row) + "\n")

    def ready(self, timeout=20):
        status = self.gateway.request("/ready")
        if status[0] != 200 or status[-1] != {"ready": True}:
            raise StopLoad("The candidate gateway failed readiness")
        if self.gateway.request("/v1/features")[-1] != {"byok": False, "workflows": False}:
            raise StopLoad("Global Workflows or BYOK is enabled")
        for operation, index in (("media", 1000000), ("chat", 1000001), ("workflow", 1000002)):
            row = self.request(operation, index)
            self.record(row)
            if not row["receipt"] or row["code"] != "ok":
                raise StopLoad(f"The synthetic {operation} canary failed ({row['code']})")
        deadline = monotonic() + timeout
        while monotonic() < deadline:
            result = self.gateway.request(self.status, self.project_key)[-1]
            if result and result.get("status") == "succeeded":
                return
            sleep(0.2)
        raise StopLoad("The synthetic media canary did not complete")

    def run(self, rate, seconds, failover_at):
        self.ready()
        print(json.dumps({"kind": "started", "utc": utc(), "rate": rate, "seconds": seconds}), flush=True)
        slots = BoundedSemaphore(256)

        def send(operation, index):
            try:
                self.record(self.request(operation, index))
            except StopLoad as error:
                self.failed.append(error)
            finally:
                slots.release()

        start = monotonic()
        wall_start = time()
        with ThreadPoolExecutor(256) as executor:
            boundary_at = int((failover_at - 3) * rate) if failover_at else None
            for index in range(rate * seconds):
                if self.failed:
                    raise self.failed[0]
                scheduled = index / rate
                sleep(max(0, start + scheduled - monotonic()))
                # The wall clock also detects sleep on hosts whose monotonic clock pauses.
                lag = max(monotonic() - start, time() - wall_start) - scheduled
                if lag > MAX_OFFER_LAG_SECONDS:
                    reason = "The load generator fell more than one second behind schedule"
                    print(json.dumps({"kind": "stopped_early", "utc": utc(), "offered": index,
                                      "reason": reason, "offer_lag_ms": round(lag * 1000)}), flush=True)
                    raise StopLoad(reason)
                if index % (rate * 60) == 0:
                    with self.lock:
                        observed = dict(self.outcomes)
                    print(json.dumps({"kind": "progress", "utc": utc(), "offered": index,
                                      "outcomes": observed}), flush=True)
                if index == boundary_at:
                    if not slots.acquire(blocking=False):
                        raise StopLoad("The load generator had no capacity for the boundary request")
                    executor.submit(send, "media", "boundary")
                    print(json.dumps({"kind": "boundary", "utc": utc(), "index": index,
                                      "intent": f"rehearsal-{self.nonce}-boundary"}), flush=True)
                if not slots.acquire(blocking=False):
                    self.record({"operation": OPERATIONS[index % len(OPERATIONS)], "index": index, "code": "client_capacity"})
                    continue
                executor.submit(send, OPERATIONS[index % len(OPERATIONS)], index)
        if self.failed:
            raise self.failed[0]
        print(json.dumps({"kind": "finished", "utc": utc(), "outcomes": dict(self.outcomes)}), flush=True)


def audit(client_path, database_path, provider_path, provider_before=None):
    def records(path):
        with path.open() as stream:
            return [json.loads(line) for line in stream if line.strip()]

    clients = {row["intent"]: row for row in records(client_path) if row.get("intent")}
    documents = records(database_path)
    stored = {row["id"]: row for row in documents}
    inference = {row["digest"]: row["id"] for row in documents if row["kind"] == "inference"}
    providers = records(provider_path)
    calls = [row for row in providers if row["kind"] in {"media", "chat"}]
    counts = Counter(row["intent"] for row in calls)
    successful_job_receipts = {
        inference.get(sha256(row["intent"].encode()).hexdigest()) for row in calls
    }
    starts = [row for row in providers if row["kind"] == "start"]
    prior = records(provider_before) if provider_before is not None else []
    prior_starts = [row for row in prior if row["kind"] == "start"]
    journal_markers = [row for row in providers if row["kind"] == "journal"]
    prior_markers = [row for row in prior if row["kind"] == "journal"]
    missing_jobs = sum(
        row["kind"] == "inference" and row["succeeded"] and row["id"] not in successful_job_receipts
        for row in documents
    )
    if journal_markers or prior_markers:
        # A durable journal keeps its identity and every earlier event across provider restarts.
        recorded = Counter(json.dumps(row, sort_keys=True) for row in providers)
        earlier = Counter(json.dumps(row, sort_keys=True) for row in prior)
        continuous = (
            len(journal_markers) == 1 and journal_markers == prior_markers
            and bool(journal_markers[0].get("id")) and bool(prior_starts)
            and all(recorded[row] >= count for row, count in earlier.items())
        )
    else:
        # Older fixtures wrote the journal to the container's filesystem.
        continuous = len(starts) == 1 and (provider_before is None or prior_starts == starts)
    journal_complete = continuous and all(row.get("instance") for row in starts) and not missing_jobs
    observed_duplicates = sum(count - 1 for count in counts.values())
    summary = {
        "acknowledged_receipts": sum(bool(row["receipt"]) for row in clients.values()),
        "lost_receipts": sum(bool(row["receipt"]) and row["receipt"] not in stored for row in clients.values()),
        "changed_inference_receipts": sum(
            bool(row["receipt"]) and row["receipt"] in stored
            and row["operation"] in {"chat", "media"}
            and inference.get(sha256(intent.encode()).hexdigest()) != row["receipt"]
            for intent, row in clients.items()
        ),
        "provider_jobs": len(calls),
        "provider_journal_complete": journal_complete,
        "duplicate_provider_jobs": observed_duplicates if journal_complete else None,
        "observed_duplicate_provider_jobs": observed_duplicates,
        "media_replays": sum(row["kind"] == "media_replay" for row in providers),
        "unmatched_provider_jobs": sum(
            row["intent"] not in clients
            or (receipt := inference.get(sha256(row["intent"].encode()).hexdigest())) is None
            or (row["kind"] == "media" and receipt != row["id"])
            for row in calls
        ),
        "successful_receipts_without_provider_jobs": missing_jobs,
        "pending_receipts": sum(row["pending"] for row in documents),
        "uncertain_receipts": sum(row["uncertain"] for row in documents),
        "provider_instances": len(starts),
    }
    print(json.dumps(summary, indent=2, sort_keys=True))
    if not journal_complete or any(summary[key] for key in (
        "lost_receipts", "changed_inference_receipts", "observed_duplicate_provider_jobs",
        "unmatched_provider_jobs", "pending_receipts", "uncertain_receipts",
    )):
        raise SystemExit("Rehearsal receipt or provider audit failed")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    offer = commands.add_parser("offer")
    offer.add_argument("--origin", required=True)
    offer.add_argument("--revision", required=True)
    offer.add_argument("--credentials", type=Path, required=True)
    offer.add_argument("--observations", type=Path, required=True)
    offer.add_argument("--seconds", type=int, default=3600)
    offer.add_argument(
        "--rate", type=int, default=HOSTED_RATE_LIMIT,
        help=f"Requests per second (maximum {HOSTED_RATE_LIMIT} hosted or {LOOPBACK_RATE_LIMIT} on loopback)",
    )
    offer.add_argument("--failover-at", type=int, default=1800)
    check = commands.add_parser("audit")
    check.add_argument("client", type=Path)
    check.add_argument("database", type=Path)
    check.add_argument("provider", type=Path)
    check.add_argument(
        "--provider-before", type=Path, help="Initial provider journal snapshot to verify continuity across restarts",
    )
    args = parser.parse_args()
    if args.command == "audit":
        audit(args.client, args.database, args.provider, args.provider_before)
    else:
        try:
            gateway = Gateway(args.origin, args.revision)
        except ValueError as error:
            parser.error(str(error))
        rate_limit = LOOPBACK_RATE_LIMIT if gateway.address.hostname == "127.0.0.1" else HOSTED_RATE_LIMIT
        if not (1 <= args.rate <= rate_limit and 1 <= args.seconds <= 3600):
            parser.error(f"Use up to {rate_limit} requests per second for up to one hour")
        if args.failover_at and not 5 <= args.failover_at <= args.seconds - 15:
            parser.error("Schedule failover within the offered workload")
        with args.observations.open("x", buffering=1) as out:
            Load(gateway, json.loads(args.credentials.read_text()), out).run(
                args.rate, args.seconds, args.failover_at,
            )


if __name__ == "__main__":
    main()
