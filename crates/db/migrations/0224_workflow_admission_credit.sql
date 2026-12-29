-- A zero-budget application run can recheck its key and debit credit
-- immediately after the insert, while the existing admission locks are held.
CREATE FUNCTION public.gateway_admit_workflow_run_with_credit(
    p_account text, p_project text, p_workflow text, p_run text, p_actor text,
    p_version integer, p_draft_revision bigint, p_idempotency_digest text,
    p_intent_digest text, p_graph jsonb, p_content bytea, p_application text,
    p_budget_reserved bigint, p_client text, p_workflow_cap bigint, p_application_cap bigint,
    p_key text, p_source inet
) RETURNS TABLE (
    outcome text, replay_id text, replay_version integer, replay_intent text,
    expires_at timestamptz, scopes text[], source_allowed boolean, retry_after bigint
)
LANGUAGE plpgsql VOLATILE ROWS 1
SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    SELECT admission.outcome, admission.replay_id, admission.replay_version, admission.replay_intent
    INTO outcome, replay_id, replay_version, replay_intent
    FROM public.gateway_admit_workflow_run(
        p_account, p_project, p_workflow, p_run, p_actor, p_version, p_draft_revision,
        p_idempotency_digest, p_intent_digest, p_graph, p_content, p_application,
        p_budget_reserved, p_client, p_workflow_cap, p_application_cap
    ) admission;
    IF outcome = 'created' AND p_key IS NOT NULL AND p_application IS NOT NULL
       AND p_version IS NOT NULL AND p_budget_reserved = 0 THEN
        -- Match the existing debit-before-key-lock ordering. The caller must
        -- validate the returned credential and retry hint before committing.
        SELECT credential.expires_at, credential.scopes, credential.source_allowed, credential.retry_after
        INTO expires_at, scopes, source_allowed, retry_after
        FROM public.gateway_lock_workflow_credential(
            p_account, p_project, p_workflow, p_application, p_key, p_source, true
        ) credential;
    END IF;
    RETURN NEXT;
END
$$;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (224, 223);
