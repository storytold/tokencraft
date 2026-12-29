CREATE OR REPLACE FUNCTION public.gateway_consume_submission_credit(p_account_id text)
RETURNS bigint LANGUAGE plpgsql
SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    bucket public.gateway_submission_limits%ROWTYPE;
    observed timestamptz;
    available bigint;
BEGIN
    -- Existing accounts can lock the bucket directly. Bootstrap is needed
    -- only for the first admission, including when two first admissions race.
    SELECT * INTO bucket FROM public.gateway_submission_limits
        WHERE account_id = p_account_id FOR UPDATE;
    IF NOT FOUND THEN
        INSERT INTO public.gateway_submission_limits (account_id) VALUES (p_account_id)
            ON CONFLICT DO NOTHING;
        SELECT * INTO STRICT bucket FROM public.gateway_submission_limits
            WHERE account_id = p_account_id FOR UPDATE;
    END IF;

    observed := greatest(clock_timestamp(), bucket.refilled_at);
    available := public.gateway_submission_credit(bucket.credit, bucket.requests_per_minute, observed - bucket.refilled_at);
    IF available < 60000000 THEN
        RETURN ceil((60000000 - available)::numeric / (bucket.requests_per_minute::bigint * 1000000))::bigint;
    END IF;

    UPDATE public.gateway_submission_limits SET credit = available - 60000000, refilled_at = observed
        WHERE account_id = p_account_id;
    RETURN 0;
END
$$;

CREATE FUNCTION public.gateway_consume_workflow_child_credit(
    p_account text, p_project text, p_client text, p_run text, p_lease bigint
) RETURNS bigint LANGUAGE plpgsql VOLATILE
SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    wait_seconds bigint;
BEGIN
    -- Admission already holds the parent row. Recheck the lease and deadline
    -- after the credit wait, without holding the bucket across another exchange.
    wait_seconds := public.gateway_consume_submission_credit(p_account);
    PERFORM 1 FROM public.workflow_runs
    WHERE id = p_run AND account_id = p_account AND project_id = p_project
      AND p_client IS NOT DISTINCT FROM coalesce(client_ref, CASE WHEN version IS NOT NULL THEN actor_id END)
      AND lease = p_lease AND status IN ('queued', 'running', 'reconciling')
      AND next_at > clock_timestamp() AND deadline > clock_timestamp()
    FOR UPDATE;
    IF NOT FOUND THEN
        RETURN NULL;
    END IF;
    RETURN wait_seconds;
END
$$;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (228, 227);
