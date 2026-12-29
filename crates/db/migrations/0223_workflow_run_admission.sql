-- Serialize admissions with endpoint edits. A separate statement inside
-- this volatile function sees admissions that committed while the lock waited.
CREATE FUNCTION public.gateway_admit_workflow_run(
    p_account text, p_project text, p_workflow text, p_run text, p_actor text,
    p_version integer, p_draft_revision bigint, p_idempotency_digest text,
    p_intent_digest text, p_graph jsonb, p_content bytea, p_application text,
    p_budget_reserved bigint, p_client text, p_workflow_cap bigint, p_application_cap bigint
) RETURNS TABLE (outcome text, replay_id text, replay_version integer, replay_intent text)
LANGUAGE plpgsql VOLATILE ROWS 1
SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    current_revision bigint;
    current_version integer;
    endpoint_paused boolean;
BEGIN
    SELECT w.revision, w.active_version, w.paused
    INTO current_revision, current_version, endpoint_paused
    FROM public.workflows w
    WHERE w.account_id = p_account AND w.project_id = p_project AND w.id = p_workflow
    FOR NO KEY UPDATE;
    IF NOT FOUND THEN
        outcome := 'missing';
        RETURN NEXT;
        RETURN;
    END IF;

    SELECT r.id, r.version, r.intent_digest
    INTO replay_id, replay_version, replay_intent
    FROM public.workflow_runs r
    WHERE r.account_id = p_account AND r.project_id = p_project AND r.workflow_id = p_workflow
      AND r.actor_id = p_actor AND r.idempotency_digest = p_idempotency_digest;
    IF FOUND THEN
        outcome := 'replayed';
        RETURN NEXT;
        RETURN;
    END IF;

    IF p_version IS NULL AND current_revision IS DISTINCT FROM p_draft_revision THEN
        outcome := 'draft_changed';
    ELSIF p_version IS NOT NULL AND endpoint_paused THEN
        outcome := 'paused';
    ELSIF p_version IS NOT NULL AND current_version IS DISTINCT FROM p_version THEN
        outcome := 'version_changed';
    ELSE
        WITH capacity AS (
            SELECT count(*) AS workflow,
                   count(*) FILTER (WHERE version IS NOT NULL AND actor_id = p_application) AS app
            FROM (
                SELECT version, actor_id FROM public.workflow_runs
                WHERE account_id = p_account AND project_id = p_project AND workflow_id = p_workflow
                  AND status IN ('queued', 'running', 'reconciling')
                LIMIT p_workflow_cap
            ) AS active
        )
        INSERT INTO public.workflow_runs (account_id, project_id, workflow_id, id, actor_id, version, draft_revision,
            idempotency_digest, intent_digest, graph, content, webhook_subscription_id,
            budget_month_start, budget_reserved_usd_nanos, budget_remaining_usd_nanos, client_ref)
        SELECT p_account, p_project, p_workflow, p_run, p_actor, p_version, p_draft_revision,
            p_idempotency_digest, p_intent_digest, p_graph, p_content,
            (SELECT id FROM public.gateway_webhook_subscriptions
             WHERE account_id = p_account AND project_id = p_project AND workflow_app_id = p_application
               AND revoked_at IS NULL FOR SHARE),
            date_trunc('month', now(), 'UTC'), p_budget_reserved, p_budget_reserved, p_client
        FROM capacity
        WHERE workflow < p_workflow_cap AND app < p_application_cap;
        outcome := CASE WHEN FOUND THEN 'created' ELSE 'capacity' END;
    END IF;
    RETURN NEXT;
END
$$;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (223, 222);
