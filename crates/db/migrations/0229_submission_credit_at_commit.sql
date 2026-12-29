-- This table holds one short-lived marker for an admission transaction. The
-- deferred check removes it before commit. Source addresses stay transaction-local.
CREATE TABLE public.gateway_submission_commit_checks (
    receipt_id text PRIMARY KEY
) WITH (autovacuum_vacuum_scale_factor = 0, autovacuum_vacuum_threshold = 1000);

CREATE FUNCTION public.gateway_stage_submission_credit(
    p_receipt text, p_kind text, p_client text, p_key text, p_source inet,
    p_parent_lease bigint, p_deadline timestamptz, p_reusing boolean
) RETURNS void LANGUAGE plpgsql VOLATILE
SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    IF nullif(current_setting('tokencraft.submission_commit', true), '') IS NOT NULL THEN
        RAISE EXCEPTION 'submission credit already staged in this transaction' USING ERRCODE = '55000';
    END IF;
    PERFORM set_config('tokencraft.submission_commit', jsonb_build_object(
        'id', p_receipt, 'kind', p_kind, 'client', p_client, 'key', p_key, 'source', p_source,
        'lease', p_parent_lease, 'deadline', p_deadline, 'reusing', p_reusing
    )::text, true);
    INSERT INTO public.gateway_submission_commit_checks (receipt_id) VALUES (p_receipt);
END
$$;

CREATE FUNCTION public.gateway_check_submission_credit_at_commit()
RETURNS trigger LANGUAGE plpgsql
SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    context jsonb := nullif(current_setting('tokencraft.submission_commit', true), '')::jsonb;
    receipt record;
    credential record;
    wait_seconds bigint;
BEGIN
    IF context->>'id' IS DISTINCT FROM NEW.receipt_id THEN
        RAISE EXCEPTION 'invalid submission credit context' USING ERRCODE = '55000';
    END IF;

    CASE context->>'kind'
        WHEN 'project_key' THEN
            SELECT account_id, project_id, actor_id, admitting_key_id INTO STRICT receipt
            FROM public.gateway_requests WHERE id = NEW.receipt_id;
            SELECT * INTO credential FROM public.gateway_lock_project_credential(
                receipt.account_id, receipt.project_id, context->>'client', receipt.actor_id,
                receipt.admitting_key_id, 'requests:submit', (context->>'source')::inet, true
            );
            IF NOT FOUND OR credential.expires_at <= clock_timestamp() THEN
                RAISE EXCEPTION 'invalid project credential' USING ERRCODE = 'TCA02';
            END IF;
            IF NOT credential.source_allowed THEN
                RAISE EXCEPTION 'organization key access is restricted' USING ERRCODE = 'TCA03';
            END IF;
            wait_seconds := credential.retry_after;
        WHEN 'workflow_child' THEN
            SELECT account_id, project_id, actor_id INTO STRICT receipt
            FROM public.gateway_requests WHERE id = NEW.receipt_id;
            wait_seconds := public.gateway_consume_workflow_child_credit(
                receipt.account_id, receipt.project_id, context->>'client', receipt.actor_id, (context->>'lease')::bigint
            );
            IF wait_seconds IS NULL THEN
                RAISE EXCEPTION 'workflow execution is no longer active' USING ERRCODE = 'TCA04';
            END IF;
        WHEN 'workflow_app' THEN
            SELECT account_id, project_id, workflow_id, actor_id INTO STRICT receipt
            FROM public.workflow_runs WHERE id = NEW.receipt_id AND version IS NOT NULL;
            SELECT * INTO credential FROM public.gateway_lock_workflow_credential(
                receipt.account_id, receipt.project_id, receipt.workflow_id, receipt.actor_id,
                context->>'key', (context->>'source')::inet, true
            );
            IF NOT FOUND OR credential.expires_at <= clock_timestamp() THEN
                RAISE EXCEPTION 'invalid workflow credential' USING ERRCODE = 'TCA06';
            END IF;
            IF NOT credential.source_allowed THEN
                RAISE EXCEPTION 'organization key access is restricted' USING ERRCODE = 'TCA03';
            END IF;
            IF NOT ('runs:submit' = ANY(credential.scopes)) THEN
                RAISE EXCEPTION 'requires runs:submit' USING ERRCODE = 'TCA07';
            END IF;
            IF (context->>'reusing')::boolean AND NOT ('runs:read' = ANY(credential.scopes)
                AND 'outputs:read' = ANY(credential.scopes)) THEN
                RAISE EXCEPTION 'reuse requires runs:read and outputs:read' USING ERRCODE = 'TCA08';
            END IF;
            wait_seconds := credential.retry_after;
        ELSE
            RAISE EXCEPTION 'invalid submission credit authority' USING ERRCODE = '55000';
    END CASE;

    IF (context->>'deadline')::timestamptz <= clock_timestamp() THEN
        RAISE EXCEPTION 'quote expired during admission' USING ERRCODE = 'TCA05';
    END IF;
    IF wait_seconds > 0 THEN
        RAISE EXCEPTION 'submission credit exhausted' USING ERRCODE = 'TCA01', DETAIL = wait_seconds::text;
    END IF;

    DELETE FROM public.gateway_submission_commit_checks WHERE receipt_id = NEW.receipt_id;
    RETURN NULL;
END
$$;

CREATE CONSTRAINT TRIGGER gateway_submission_credit_at_commit
AFTER INSERT ON public.gateway_submission_commit_checks
DEFERRABLE INITIALLY DEFERRED FOR EACH ROW
EXECUTE FUNCTION public.gateway_check_submission_credit_at_commit();

CREATE FUNCTION public.gateway_admit_workflow_run_at_commit(
    p_account text, p_project text, p_workflow text, p_run text, p_actor text,
    p_version integer, p_draft_revision bigint, p_idempotency_digest text,
    p_intent_digest text, p_graph jsonb, p_content bytea, p_application text,
    p_budget_reserved bigint, p_client text, p_workflow_cap bigint, p_application_cap bigint,
    p_key text, p_source inet, p_reusing boolean
) RETURNS TABLE (outcome text, replay_id text, replay_version integer, replay_intent text)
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
    IF outcome = 'created' AND p_key IS NOT NULL THEN
        PERFORM public.gateway_stage_submission_credit(
            p_run, 'workflow_app', NULL, p_key, p_source, NULL, NULL, p_reusing
        );
    END IF;
    RETURN NEXT;
END
$$;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (229, 228);
