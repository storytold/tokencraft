"""Compare ordered media leases, lock footprints and warm PG17 execution times."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
import json
from pathlib import Path

from claims import BATCH, LANE, SETUP
from media import SIGNATURE, combined, definitions
from replay import BINDINGS, isolated_database, measure, validate
import trial

MEDIA = BATCH.replace("p_chat_bindings,p_requests,'{}'", "p_requests,p_chat_bindings,p_chat_bindings")
REFERENCE = MEDIA.replace("gateway_claim_provider_batch", "original_batch")


def claim(size):
    return ("SELECT id FROM (" + MEDIA.replace("p_requests", "'{}'").replace(
        "p_chat_bindings", BINDINGS).replace("p_limit", str(size)) + ") jobs ORDER BY project_position;")


def exercise(sql, hold, pending):
    original, _ = definitions()
    sql(SETUP + trial.definitions()[0] + original +
        original.replace("public.gateway_claim_provider_batch(", "public.original_batch(") +
        f"REVOKE ALL ON FUNCTION {SIGNATURE} FROM PUBLIC;" + """
        UPDATE gateway_requests SET adapter='connector_queue' WHERE sid<=434;
        UPDATE gateway_provider_runs SET upstream_model='test';
        UPDATE gateway_queue_turns SET lane='provider_submit';
        CREATE INDEX cooldowns ON gateway_queue_cooldowns(account_id,project_id,binding_digest,upstream_model);
        ANALYZE;""")
    sql(combined())
    checks = validate(sql, hold, (REFERENCE, MEDIA), "connector_queue")
    results = {"ordered_checks": checks}
    for size in (1, 4, 8, 12):
        with ExitStack() as workers:
            taken = []
            for busy in range(4):
                results[f"{size} jobs, {busy} busy"] = {
                    label: measure(sql, query, size)
                    for label, query in (("original", REFERENCE), ("trial", MEDIA))}
                # Singleton claims rank by turn without the round-robin row number.
                # Compare the same batch size against identical uncommitted locks.
                expected = sql(LANE + "BEGIN;" + claim(size).replace(
                    "gateway_claim_provider_batch", "original_batch") + "ROLLBACK;").splitlines()
                group = workers.enter_context(pending(LANE + claim(size), size))
                assert group == expected and not set(taken).intersection(group), (size, busy, group, expected)
                taken.extend(group)
                for table, key in (("gateway_requests", "id"), ("gateway_provider_runs", "request_id")):
                    locked = sql(f"""WITH free AS (
                        SELECT {key} FROM {table} WHERE {key} IN
                            (SELECT id FROM gateway_requests WHERE sid<=3366) FOR UPDATE SKIP LOCKED
                    ) SELECT id FROM gateway_requests WHERE sid<=3366 EXCEPT SELECT {key} FROM free;""")
                    assert set(locked.splitlines()) == set(taken), (table, busy, size, len(locked.splitlines()))
    assert not sql(LANE + """BEGIN;
        INSERT INTO gateway_queue_cooldowns
        SELECT DISTINCT account_id, project_id, binding_digest, upstream_model, now()+interval '1 hour'
        FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id=r.id WHERE r.sid<=8;
    """ + claim(8) + "ROLLBACK;")
    with pending("""SELECT 'job-1' FROM pg_advisory_xact_lock(hashtextextended(
        'gateway_queue_cooldown:' || jsonb_build_array('account-1','project-1','binding-1','test')::text,0));""", 1):
        for size in (1, 8, 12):
            assert not sql(LANE + "BEGIN;" + claim(size).replace(BINDINGS, "ARRAY['binding-1']") + "ROLLBACK;")
            ids = sql(LANE + "BEGIN;" + claim(size) + "ROLLBACK;").splitlines()
            assert ids and all(int(key[4:]) % 8 != 1 for key in ids)
    abandoned = sql(LANE + "BEGIN;" + claim(8))
    assert len(abandoned.splitlines()) == 8 and abandoned == sql(LANE + "BEGIN;" + claim(8) + "ROLLBACK;")
    with ThreadPoolExecutor(max_workers=4) as pool:
        groups = list(pool.map(lambda _: sql(LANE + claim(8)).splitlines(), range(4)))
    keys = {key for group in groups for key in group}
    assert all(len(group) == 8 for group in groups) and len(keys) == 32
    assert set(sql("""SELECT r.id FROM gateway_requests r JOIN gateway_provider_runs p ON r.id=p.request_id
        WHERE NOT r.chat_submission_pending AND r.dispatched_at = r.guarded_dispatch_at
        AND p.lease_until BETWEEN r.dispatched_at + interval '40s' AND r.dispatched_at + interval '45s'
        AND p.connector_recovery_enabled;""").splitlines()) == keys
    results["unique_recoverable"] = len(keys)
    sql(combined(revert=True))
    assert not set(sql(LANE + claim(8)).splitlines()).intersection(keys)
    return results


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Assertions must be enabled")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("pg_bin", type=Path)
    with isolated_database(parser.parse_args().pg_bin.resolve(strict=True)) as connection:
        print(json.dumps(exercise(*connection), indent=2))
