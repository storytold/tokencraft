"""Run the private trial migration and complete claim statements on synthetic PG17 tables."""
import argparse
from contextlib import ExitStack
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
from pathlib import Path

from replay import BINDINGS, MIGRATION, isolated_database, measure, selectors, validate
from trial import SIGNATURE, definitions, transaction

SETUP = """
ALTER TABLE gateway_requests ADD COLUMN guarded_dispatch_at timestamptz,
  ADD COLUMN chat_submission_pending boolean DEFAULT false, ADD COLUMN client_ref text,
  ADD COLUMN provider_credential_version integer, ADD COLUMN trace_id text,
  ADD COLUMN admission_span_id text, ADD COLUMN actor_id text, ADD COLUMN admitting_key_id text,
  ADD COLUMN model text, ADD COLUMN quote jsonb, ADD COLUMN estimated_usd_nanos bigint;
ALTER TABLE gateway_provider_runs ADD COLUMN upstream_model text, ADD COLUMN lease_until timestamptz,
  ADD COLUMN connector_recovery_enabled boolean;
CREATE SEQUENCE trial_turn START 100;
ALTER TABLE gateway_queue_turns ALTER COLUMN turn SET DEFAULT nextval('trial_turn');
CREATE TABLE gateway_queue_cooldowns (
  account_id text, project_id text, binding_digest text, upstream_model text, available_after timestamptz
);
ANALYZE;
"""
LANE = "SET tokencraft.queue_claim_lane='provider_submit'; SET statement_timeout='5s';"
# Use the outer batch function on the same empty connector lane as the chat worker.
BATCH = """SELECT claim_request_id AS id, claim_claim_position AS project_position,
                  0 AS turn, 0 AS dispatch_after, 0 AS sid
           FROM public.gateway_claim_provider_batch(p_chat_bindings,p_requests,'{}',p_limit)"""


def batch(size):
    return "SELECT id FROM (" + BATCH.replace("p_chat_bindings", BINDINGS).replace(
        "p_requests", "'{}'").replace("p_limit", str(size)) + ") claimed ORDER BY project_position;"


def clean(sql):
    assert sql("""SELECT count(*) FROM gateway_requests r JOIN gateway_provider_runs p
        ON r.id=p.request_id WHERE r.adapter='openai_compatible_chat'
        AND (r.dispatched_at IS NOT NULL OR r.guarded_dispatch_at IS NOT NULL
             OR r.chat_submission_pending OR p.lease_until IS NOT NULL);""") == "0"
    assert sql("SELECT max(turn) FROM gateway_queue_turns;") == "7"


def competing_workers(sql, pending):
    """Before commit, only the returned jobs should be unavailable to peers."""
    results = {}
    for size in (2, 4, 8, 12):
        ordered = sql(LANE + "BEGIN;" + batch(4 * size) + "ROLLBACK;").splitlines()
        with ExitStack() as workers:
            taken = []
            for _ in range(3):
                taken.extend(workers.enter_context(pending(LANE + batch(size), size)))
                assert taken == ordered[:len(taken)]
                for table, key in (("gateway_requests", "id"), ("gateway_provider_runs", "request_id")):
                    locked = sql(f"""WITH free AS (
                        SELECT {key} FROM {table} WHERE {key} IN
                            (SELECT id FROM gateway_requests WHERE sid<=434) FOR UPDATE SKIP LOCKED
                    ) SELECT id FROM gateway_requests WHERE sid<=434 EXCEPT SELECT {key} FROM free;""")
                    assert set(locked.splitlines()) == set(taken)
            assert sql(LANE + "BEGIN;" + batch(size) + "ROLLBACK;").splitlines() == ordered[len(taken):]
            results[size] = measure(sql, BATCH, size)
        clean(sql)
    return results


def exercise(sql, hold, pending):
    reference, _ = selectors()
    wrapper = (MIGRATION.parent / "0247_retry_connector_claim_prefix.sql").read_bytes()
    assert hashlib.sha256(wrapper).hexdigest() == "53b41549c1ae4c245f4a3bc3cd9cd15a4fbaff5f1d43b4d99ab6bac33878f55b"
    sql(SETUP + definitions()[0] + wrapper.decode() + f"REVOKE ALL ON FUNCTION {SIGNATURE} FROM PUBLIC;")
    result = {}
    for label in ("original", "trial"):
        if label == "trial":
            sql(transaction())
        result[label] = {n: measure(sql, BATCH, n) for n in (1, 4, 8, 12)}
        clean(sql)
    result["three_busy_workers"] = competing_workers(sql, pending)
    result["ordered_claim_checks"] = validate(sql, hold, (reference, BATCH))
    clean(sql)
    # Closing a worker connection before commit must return the same jobs.
    abandoned = sql(LANE + "BEGIN;" + batch(4))
    assert len(abandoned.splitlines()) == 4
    clean(sql)
    assert abandoned == sql(LANE + "BEGIN;" + batch(4) + "ROLLBACK;")
    result["disconnect_reclaimed"] = 4
    # Verify the unchanged, explicit-ID connector path and the out-of-range chat path.
    assert sql(LANE + """BEGIN;
        SELECT claim_request_id FROM public.gateway_start_provider_claims(
          ARRAY['job-435'],ARRAY['binding-3'],'{}',1);
        SELECT connector_recovery_enabled FROM gateway_provider_runs WHERE request_id='job-435';
        ROLLBACK;""").splitlines() == ["job-435", "t"]
    assert len(sql(LANE + "BEGIN;" + batch(13) + "ROLLBACK;").splitlines()) == 13
    clean(sql)
    with ThreadPoolExecutor(max_workers=4) as pool:
        groups = list(pool.map(lambda _: sql(LANE + batch(4)).splitlines(), range(4)))
    keys = {key for group in groups for key in group}
    assert all(len(group) == 4 for group in groups) and len(keys) == 16
    state = sql("""SELECT r.id FROM gateway_requests r JOIN gateway_provider_runs p ON r.id=p.request_id
        WHERE r.chat_submission_pending AND r.dispatched_at = r.guarded_dispatch_at
          AND p.lease_until BETWEEN r.dispatched_at + interval '40s' AND r.dispatched_at + interval '45s'
          AND NOT p.connector_recovery_enabled;""")
    assert set(state.splitlines()) == keys
    assert int(sql("SELECT count(*) FROM gateway_queue_turns WHERE turn>=100;")) > 0
    result["concurrent_unique_leases"] = len(keys)
    sql(transaction(revert=True))
    after = sql(LANE + batch(4)).splitlines()
    assert len(after) == 4 and not keys.intersection(after)
    result["reverted"] = True
    return result


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Assertions must be enabled")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("pg_bin", type=Path)
    with isolated_database(parser.parse_args().pg_bin.resolve(strict=True)) as connection:
        print(json.dumps(exercise(*connection), indent=2))
