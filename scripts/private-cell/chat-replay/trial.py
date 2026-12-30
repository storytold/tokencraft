"""Build a reversible migration for the isolated schema-249 capacity trial.

This module opens no connections. The controller must prove the identity of
an idle disposable branch before using the generated transaction.
"""
from replay import INDEX, MIGRATION, selectors

SIGNATURE = "public.gateway_start_provider_claims(text[],text[],text[],bigint)"
TRIAL_INDEX = "gateway_chat_pending_project_trial_idx"


def definitions():
    _, candidate = selectors()  # verifies the entire reference migration first
    original, _ = MIGRATION.read_text().split("\nINSERT INTO public.gateway_schema_compatibility")
    header, query = original.split("    RETURN QUERY\n")
    _, tail = query.split("    ), selected AS (")
    mutations, _ = tail.split("\nEND;")
    optimized = header + f"""    IF cardinality(p_requests) = 0 AND cardinality(p_chat_bindings) > 0
       AND p_limit BETWEEN 1 AND 12 THEN
        RETURN QUERY
        WITH ready_chat AS MATERIALIZED (
{candidate}
        ), selected AS ({mutations}
        RETURN;
    END IF;
    RETURN QUERY
""" + query
    return original, optimized


def transaction(*, revert=False):
    index = (f"DROP INDEX public.{TRIAL_INDEX};" if revert else
             INDEX.replace("chat_pending ON gateway_requests", f"{TRIAL_INDEX} ON public.gateway_requests"))
    return guarded_change(SIGNATURE, definitions(), index, revert)


def guarded_change(signature, sources, index, revert):
    original, optimized = sources
    before, after = (optimized, original) if revert else (original, optimized)
    # CREATE OR REPLACE must preserve the existing invoker policy, owner and ACL.
    return f"""BEGIN;
SET LOCAL search_path = pg_catalog, public, pg_temp;
SET LOCAL lock_timeout = '2s';
SET LOCAL statement_timeout = '30s';
LOCK TABLE public.gateway_requests IN SHARE MODE NOWAIT;
CREATE TEMP TABLE trial_before ON COMMIT DROP AS
  SELECT oid, proowner, proacl, proconfig, prosecdef, prosrc FROM pg_proc
  WHERE oid = '{signature}'::regprocedure;
DO $check$
BEGIN
  IF NOT EXISTS (SELECT FROM pg_temp.trial_before WHERE NOT prosecdef AND
                 prosrc = $source${before.split('$$')[1]}$source$) THEN
    RAISE EXCEPTION 'unexpected claim function';
  END IF;
END;
$check$;
{index}
{after}
DO $check$
BEGIN
  IF NOT EXISTS (
    SELECT FROM pg_proc p JOIN pg_temp.trial_before b USING (oid, proowner, proconfig, prosecdef)
    WHERE p.proacl IS NOT DISTINCT FROM b.proacl
      AND p.prosrc = $source${after.split('$$')[1]}$source$
  ) THEN
    RAISE EXCEPTION 'claim function verification failed';
  END IF;
END;
$check$;
COMMIT;"""
