"""Bound the first connector probe in the private, reversible schema-249 experiment."""
from hashlib import sha256
from textwrap import dedent, indent

from replay import MIGRATION
from trial import guarded_change

SIGNATURE = "public.gateway_claim_provider_batch(text[],text[],text[],bigint)"


def definitions():
    raw = (MIGRATION.parent / "0247_retry_connector_claim_prefix.sql").read_bytes()
    if sha256(raw).hexdigest() != "53b41549c1ae4c245f4a3bc3cd9cd15a4fbaff5f1d43b4d99ab6bac33878f55b":
        raise ValueError("Recheck the connector selector against the migration")
    reference = raw.decode()
    # Carry the pending row through eligibility instead of looking up each id again.
    # Keep the separate locked recheck at the very end, after fair ranking.
    header, rest = reference.split("), eligible AS NOT MATERIALIZED (")
    eligibility, rest = rest.split("), prefix AS MATERIALIZED (")
    eligibility = eligibility.replace("FROM pending r JOIN gateway_provider_runs p ON p.request_id = r.id",
                                      "FROM gateway_provider_runs p")
    eligibility = eligibility.replace("WHERE p.binding_digest", "WHERE p.request_id = r.id AND p.binding_digest")
    eligibility = indent(dedent(eligibility).strip(), " " * 18)
    # Give the planner a single ordered path with a limit above eligibility.
    # An extra OFFSET barrier around the pending rows can sort a whole project.
    prefix, tail = rest.split("            ), ranked AS (")
    prefix = prefix.split("                FROM (")[0] + f"""                FROM pending r
                CROSS JOIN LATERAL (
{eligibility} OFFSET 0
                ) e
                WHERE r.project_id = head.project_id
                ORDER BY r.dispatch_after, r.sid LIMIT probe_depth
              ) e
"""
    # Unseen rows have a larger project_position than every returned row. A
    # short result must widen before publishing any claim. Leave singleton
    # ordering, general fallback, scope exclusion and mutations intact.
    header = header.replace("probe_depth bigint := p_limit;", "probe_depth bigint := ceil(p_limit / 2.0);")
    tail = tail.replace("IF probe_depth = p_limit THEN", """IF probe_depth < p_limit THEN
                probe_depth := p_limit;
            ELSIF probe_depth = p_limit THEN""")
    tail = tail.replace("                  FOR UPDATE OF r, p SKIP LOCKED",
                        "                  LIMIT 1 FOR UPDATE OF r, p SKIP LOCKED", 1)
    return reference, header + "), prefix AS MATERIALIZED (" + prefix + "            ), ranked AS (" + tail


def transaction(*, revert=False):
    return guarded_change(SIGNATURE, definitions(), "", revert)


def combined(*, revert=False):
    """Install or reverse both guarded changes atomically on a fresh, idle branch."""
    import trial
    chat = trial.transaction(revert=revert)
    connector = transaction(revert=revert)
    if not chat.endswith("COMMIT;") or not connector.startswith("BEGIN;"):
        raise ValueError("Unexpected transaction boundaries")
    return (chat.removesuffix("COMMIT;") + "DROP TABLE pg_temp.trial_before;\n" +
            connector.removeprefix("BEGIN;"))
