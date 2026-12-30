"""Compare a candidate chat selector with the schema 249 selector on local PostgreSQL 17."""
from __future__ import annotations

import argparse
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import re
import statistics
import subprocess
import tempfile

HERE = Path(__file__).resolve().parent
MIGRATION = HERE.parents[2] / "crates/db/migrations/0243_cache_provider_claim_plan.sql"
BASELINE_SHA = "3660c2c8c1bc447465c406638827a40ee61e210ac0c53b32abbbf3e95501c2a4"
INDEX = """CREATE INDEX chat_pending ON gateway_requests(project_id, dispatch_after, sid)
           WHERE adapter = 'openai_compatible_chat' AND dispatched_at IS NULL
             AND canceled_at IS NULL AND failed_at IS NULL;"""
BINDINGS = "ARRAY[" + ",".join(f"'binding-{i}'" for i in range(8)) + "]"
ORDER = "ORDER BY project_position, turn, dispatch_after, sid"


def selectors():
    raw = MIGRATION.read_bytes()
    if hashlib.sha256(raw).hexdigest() != BASELINE_SHA:
        raise ValueError("Recheck the reference selector against the migration")
    reference = "WITH ranked_chat AS (" + raw.decode().split("WITH ranked_chat AS (")[1].split(
        "), selected AS (")[0] + ") SELECT * FROM ready_chat"
    candidate = (HERE / "candidate.sql").read_text().replace("/* baseline */", reference)
    return reference, candidate


def prepare(query):
    sql = query.replace("p_requests", "$1").replace("p_chat_bindings", "$2").replace("p_limit", "$3")
    return f"""SET tokencraft.queue_claim_lane = 'provider_submit';
    SET plan_cache_mode = force_generic_plan;
    SET statement_timeout = '5s';
    PREPARE pick(text[],text[],bigint) AS SELECT id FROM ({sql}) chosen {ORDER};
    """


@contextmanager
def isolated_database(pg):
    """Only the new private socket can be used. Never inherit a database URL or target."""
    env = {"PATH": os.environ["PATH"], "LC_ALL": "C", "TZ": "UTC", "PGCONNECT_TIMEOUT": "3"}
    with tempfile.TemporaryDirectory(prefix="tc-chat-", dir="/tmp") as tmp:
        root = Path(tmp).resolve()
        env.update(PGHOST=str(root), PGUSER="bench", PGDATABASE="postgres")
        ctl = [pg / "pg_ctl", "-D", root / "data"]
        psql = [pg / "psql", "-XqAt", "-v", "ON_ERROR_STOP=1"]

        def run(args, **options):
            return subprocess.run(args, cwd=root, env=env, check=True, text=True,
                                  timeout=60, stdout=subprocess.PIPE, **options).stdout.strip()

        def sql(statement):
            return run(psql, input=statement)

        def hold(ids, table):
            assert table in ("r", "p", "r,p") and ids
            assert all(re.fullmatch("job-[0-9]+", key) for key in ids)
            values = ",".join(f"'{key}'" for key in ids)
            return pending(f"""SELECT r.id FROM gateway_requests r JOIN gateway_provider_runs p
                ON p.request_id=r.id WHERE r.id IN ({values}) FOR UPDATE OF {table};""", len(ids))

        @contextmanager
        def pending(statement, size):
            with subprocess.Popen(psql, cwd=root, env=env, text=True, stdin=subprocess.PIPE,
                                  stdout=subprocess.PIPE) as session:
                try:
                    session.stdin.write(f"""BEGIN;
                        SET LOCAL idle_in_transaction_session_timeout='30s';
                        {statement}
                        SELECT 'held';\n""")
                    session.stdin.flush()
                    claimed = [session.stdout.readline().strip() for _ in range(size)]
                    assert all(re.fullmatch("job-[0-9]+", key) for key in claimed)
                    assert session.stdout.readline().strip() == "held"
                    yield claimed
                finally:
                    session.communicate("ROLLBACK;\n", timeout=10)
                    assert session.returncode == 0

        if not re.search(r"PostgreSQL\) 17\.", run([pg / "initdb", "--version"])):
            raise ValueError("Use the PostgreSQL 17 bin directory")
        run([pg / "initdb", "-D", root / "data", "-U", "bench", "--locale=C", "--encoding=UTF8",
             "--auth-local=trust", "--auth-host=reject", "--no-sync"])
        try:
            run([*ctl, "-l", root / "log", "-o",
                 f"-k {root} -c listen_addresses='' -c jit=off -c shared_buffers=128MB", "-w", "start"])
            assert sql("SHOW data_directory;") == str(root / "data")
            assert not sql("SHOW listen_addresses;")
            sql((HERE / "fixture.sql").read_text())
            yield sql, hold, pending
        finally:
            if (root / "data/postmaster.pid").exists():
                run([*ctl, "-w", "-m", "fast", "stop"])


def measure(sql, query, size):
    # Separate transactions make the locks and subsequent release part of each trial.
    # EXPLAIN execution time covers the selector, excluding BEGIN and ROLLBACK.
    plan = f"""BEGIN; EXPLAIN (ANALYZE, BUFFERS, TIMING OFF, FORMAT JSON)
    EXECUTE pick('{{}}', {BINDINGS}, {size}); ROLLBACK;\n"""
    raw = sql(prepare(query) + plan * 23)
    samples = []
    decoder = json.JSONDecoder()
    while raw:
        doc, offset = decoder.raw_decode(raw)
        assert doc[0]["Plan"]["Actual Rows"] == size
        samples.append(doc[0])
        raw = raw[offset:].lstrip()
    assert len(samples) == 23
    times = sorted(v["Execution Time"] for v in samples[3:])
    return {"median_ms": round(statistics.median(times), 3), "p95_ms": times[18],
            "median_buffer_hits": statistics.median(v["Plan"]["Shared Hit Blocks"] for v in samples[3:])}


def validate(sql, hold, queries, adapter="openai_compatible_chat"):
    checks = 0

    def compare(size, count, change="", bindings=BINDINGS, excluded=()):
        nonlocal checks
        change = change.replace("openai_compatible_chat", adapter)
        results = [sql(prepare(query) + "BEGIN;" + change +
                       f"EXECUTE pick('{{}}',{bindings},{size});ROLLBACK;").splitlines() for query in queries]
        assert results[0] == results[1], (size, change, results)
        assert count == len(results[0]) == len(set(results[0]))
        assert not set(excluded).intersection(results[0])
        checks += 1
        return results[0]

    for size in (1, 2, 4, 8, 12):
        heads = compare(size, size)
        compare(size, size, bindings="ARRAY['binding-1']")
        compare(size, 0, bindings="'{}'")
        compare(size, 0, "SET LOCAL tokencraft.queue_claim_lane='other';")
        compare(size, size, "UPDATE gateway_queue_turns SET turn=0;")
        compare(size, size, "UPDATE gateway_provider_runs SET request_payload=NULL WHERE request_id IN "
                "(SELECT id FROM gateway_requests WHERE sid<=16);")
        compare(size, min(2, size), "UPDATE gateway_requests SET failed_at=now() "
                "WHERE adapter='openai_compatible_chat' AND dispatched_at IS NULL AND sid>2;")
        compare(size, size, "UPDATE gateway_requests SET canceled_at=now() WHERE sid<=8;")
        compare(size, size, "UPDATE gateway_requests SET created_at=now()-interval '16 minutes' WHERE sid<=8;")
        compare(size, size, """UPDATE gateway_provider_runs SET
                route_retries='[{"decision":{"next_offer_id":"paused"}}]'::jsonb
                WHERE request_id IN (SELECT id FROM gateway_requests WHERE sid<=8);
                INSERT INTO gateway_dispatch_offer_holds SELECT DISTINCT account_id,project_id,'paused',
                now()+interval '1 hour' FROM gateway_requests WHERE sid<=8;""")
        for age in ("-16 minutes", "1 minute"):
            compare(size, 0, f"UPDATE gateway_requests SET dispatch_after=now()+interval '{age}' "
                    "WHERE adapter='openai_compatible_chat' AND dispatched_at IS NULL;")
        for state in ("true, '{}'::text[]", "false, ARRAY['test']"):
            compare(size, 0, "INSERT INTO gateway_dispatch_controls "
                    f"SELECT DISTINCT account_id,{state} FROM gateway_requests WHERE sid<=8;")
        for scope in ("NULL::text", "project_id"):
            compare(size, 0, "INSERT INTO gateway_dispatch_offer_holds "
                    f"SELECT DISTINCT account_id,{scope},offer_id,now()+interval '1 hour' "
                    "FROM gateway_requests WHERE sid<=8;")
        if size in (1, 4, 12):
            for table in ("r", "p", "r,p"):
                for n in sorted({1, size}):
                    with hold(heads[:n], table):
                        compare(size, size, excluded=heads[:n])
        if size in (2, 4, 8, 12):
            # All four workers may reach the same heads before commit.
            # A short prefix or a single hot project can still need fallback.
            ordered = compare(4 * size + 1, 4 * size + 1)
            for n in (size * 2, size * 3, size * 3 + 1):
                with hold(ordered[:n], "r,p"):
                    compare(size, size, excluded=ordered[:n])
            with hold(heads[:1], "r"):
                compare(size, size, bindings="ARRAY['binding-7']", excluded=heads[:1])
    return checks


def main(pg):
    if not __debug__:
        raise RuntimeError("Assertions must be enabled")
    reference, candidate = selectors()
    results = {}
    with isolated_database(pg.resolve(strict=True)) as (sql, hold, _):
        for label, query in (("original", reference), ("index_only", reference), ("prefix", candidate)):
            if label == "index_only":
                sql(INDEX)
            results[label] = {n: measure(sql, query, n) for n in (1, 4, 8, 12)}
        results["ordered_checks"] = validate(sql, hold, (reference, candidate))
    print(json.dumps(results, indent=2))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("pg_bin", type=Path, help="PostgreSQL 17 bin directory")
    main(parser.parse_args().pg_bin)
