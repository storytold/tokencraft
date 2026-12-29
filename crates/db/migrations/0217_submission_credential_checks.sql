-- Keep the debit and final credential check in one round trip. The two
-- statements in each volatile function still use separate READ COMMITTED
-- snapshots, so the credential check sees changes made during a quota wait.
CREATE FUNCTION public.gateway_lock_project_credential(
    p_account text, p_project text, p_client text, p_principal text, p_key text,
    p_permission text, p_source inet, p_debit boolean
) RETURNS TABLE (expires_at timestamptz, source_allowed boolean, retry_after bigint)
LANGUAGE plpgsql VOLATILE ROWS 1
SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    wait_seconds bigint := 0;
BEGIN
    IF p_debit THEN
        wait_seconds := public.gateway_consume_submission_credit(p_account);
    END IF;

    RETURN QUERY
    SELECT k.expires_at,
           a.status = 'active' AND a.deleted_at IS NULL AND
               (cardinality(a.gateway_key_networks) = 0 OR
                coalesce(p_source <<= ANY(a.gateway_key_networks), false)),
           wait_seconds
    FROM public.gateway_project_keys k
    JOIN public.gateway_service_principals p
      ON (p.account_id, p.project_id, p.id) = (k.account_id, k.project_id, k.principal_id)
    JOIN public.accounts a ON a.id = k.account_id
    WHERE k.id = p_key AND k.account_id = p_account AND k.project_id = p_project
      AND k.principal_id = p_principal AND k.revoked_at IS NULL AND p.revoked_at IS NULL
      AND public.gateway_key_lifetime_permits(a.gateway_key_lifetime_days, k.created_at, k.expires_at)
      AND p_permission = ANY(p.scopes) AND p.client_ref IS NOT DISTINCT FROM p_client
    FOR SHARE OF k, p;
END
$$;

CREATE FUNCTION public.gateway_lock_workflow_credential(
    p_account text, p_project text, p_workflow text, p_app text, p_key text,
    p_source inet, p_debit boolean
) RETURNS TABLE (expires_at timestamptz, scopes text[], source_allowed boolean, retry_after bigint)
LANGUAGE plpgsql VOLATILE ROWS 1
SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    wait_seconds bigint := 0;
BEGIN
    IF p_debit THEN
        wait_seconds := public.gateway_consume_submission_credit(p_account);
    END IF;

    RETURN QUERY
    SELECT k.expires_at, a.scopes,
           ac.status = 'active' AND ac.deleted_at IS NULL AND
               (cardinality(ac.gateway_key_networks) = 0 OR
                coalesce(p_source <<= ANY(ac.gateway_key_networks), false)),
           wait_seconds
    FROM public.workflow_keys k
    JOIN public.workflow_apps a ON (a.account_id, a.project_id, a.workflow_id, a.id)
                                 = (k.account_id, k.project_id, k.workflow_id, k.app_id)
    JOIN public.accounts ac ON ac.id = k.account_id
    WHERE k.account_id = p_account AND k.project_id = p_project AND k.workflow_id = p_workflow
      AND k.app_id = p_app AND k.id = p_key AND k.revoked_at IS NULL
    FOR SHARE OF k, a;
END
$$;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (217, 216);
