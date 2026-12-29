-- These functions run inside the caller's READ COMMITTED write transaction.
-- VOLATILE gives each post-lock query a fresh snapshot. Do not move the
-- reads outside the function into the outer SELECT, which predates the waits.
CREATE FUNCTION public.gateway_open_project_inputs(
    p_account text, p_project text, p_actor text, p_digest text, p_client text,
    p_principal text, p_key text, p_queue boolean
) RETURNS TABLE (
    outcome text, policy_revision integer, policy_body jsonb, policy_project text,
    principal_limit bigint, principal_period text, key_uncapped boolean,
    held_offer text, cooldown_binding text, cooldown_model text, control_until timestamptz
)
LANGUAGE plpgsql VOLATILE SECURITY INVOKER
SET search_path = pg_catalog, public, pg_temp
AS $$
DECLARE
    as_of timestamptz;
BEGIN
    outcome := public.gateway_open_key_admission(p_account, p_project, p_actor, p_digest, p_client);
    IF outcome IS DISTINCT FROM 'open' THEN
        RETURN NEXT;
        RETURN;
    END IF;

    -- The principal row is optional. Always emit one budget row, defaulting
    -- to capped, even when the principal, policies and routing holds are absent.
    as_of := clock_timestamp();
    RETURN QUERY
        SELECT outcome, NULL::integer, NULL::jsonb, NULL::text,
               p.monthly_budget_limit_usd_nanos, p.budget_period,
               EXISTS (
                   SELECT 1 FROM public.gateway_project_keys k
                   WHERE (k.account_id, k.project_id, k.principal_id, k.id) =
                         (p.account_id, p.project_id, p.id, p_key)
                     AND k.revoked_at IS NULL AND k.expires_at > clock_timestamp()
                     AND k.budget_limit_usd_nanos IS NULL
               ), NULL::text, NULL::text, NULL::text, NULL::timestamptz
        FROM (VALUES (1)) seed(n)
        LEFT JOIN public.gateway_service_principals p
          ON (p.account_id, p.project_id, p.id) = (p_account, p_project, p_principal)
         AND p.revoked_at IS NULL
        UNION ALL
        SELECT outcome, revision, policy, project_id, NULL, NULL, NULL, NULL, NULL, NULL, NULL
        FROM (
            (SELECT revision, policy, project_id FROM public.gateway_routing_policies
             WHERE account_id = p_account AND project_id IS NULL ORDER BY revision DESC LIMIT 1)
            UNION ALL
            (SELECT revision, policy, project_id FROM public.gateway_routing_policies
             WHERE account_id = p_account AND project_id = p_project ORDER BY revision DESC LIMIT 1)
        ) policies
        UNION ALL
        SELECT outcome, NULL, NULL, NULL, NULL, NULL, NULL, offer_id, NULL, NULL, max(resume_at)
        FROM public.gateway_dispatch_offer_holds
        WHERE account_id = p_account AND (project_id IS NULL OR project_id = p_project) AND resume_at > as_of
        GROUP BY offer_id
        UNION ALL
        SELECT outcome, NULL, NULL, NULL, NULL, NULL, NULL, NULL, binding_digest, upstream_model, available_after
        FROM public.gateway_queue_cooldowns
        WHERE p_queue AND account_id = p_account AND project_id = p_project AND available_after > as_of;
END
$$;

REVOKE EXECUTE ON FUNCTION public.gateway_open_project_inputs(text,text,text,text,text,text,text,boolean) FROM PUBLIC;

-- Plain app invocations only. The caller still checks app permissions on
-- replay, and the create-or-replay write rechecks credit and the active release.
CREATE FUNCTION public.gateway_open_workflow_app(
    p_account text, p_project text, p_workflow text, p_actor text, p_digest text
) RETURNS TABLE (
    outcome text, replay_id text, replay_version integer, replay_digest text,
    endpoint_paused boolean, selected_version integer, selected_revision bigint, selected_graph jsonb,
    org_revision integer, org_policy jsonb, project_revision integer, project_policy jsonb
)
LANGUAGE plpgsql VOLATILE SECURITY INVOKER
SET search_path = pg_catalog, public, pg_temp
AS $$
DECLARE
    is_paused boolean;
BEGIN
    PERFORM a.id FROM public.accounts a
    WHERE a.id = p_account AND a.status = 'active' AND a.deleted_at IS NULL FOR SHARE;
    IF NOT FOUND THEN
        outcome := 'missing';
        RETURN NEXT;
        RETURN;
    END IF;

    SELECT r.id, r.version, r.intent_digest INTO replay_id, replay_version, replay_digest
    FROM public.workflow_runs r
    WHERE (r.account_id, r.project_id, r.workflow_id, r.actor_id, r.idempotency_digest)
        = (p_account, p_project, p_workflow, p_actor, p_digest);
    IF FOUND THEN
        outcome := 'existing';
        RETURN NEXT;
        RETURN;
    END IF;

    LOCK TABLE public.gateway_admission_control IN ACCESS SHARE MODE;
    SELECT paused INTO STRICT is_paused FROM public.gateway_admission_control WHERE singleton;
    IF is_paused IS DISTINCT FROM FALSE THEN
        outcome := 'paused';
        RETURN NEXT;
        RETURN;
    END IF;

    SELECT w.paused, w.active_version, v.draft_revision, v.graph,
           org.revision, org.policy, project.revision, project.policy
      INTO endpoint_paused, selected_version, selected_revision, selected_graph,
           org_revision, org_policy, project_revision, project_policy
    FROM public.workflows w
    LEFT JOIN public.workflow_versions v ON NOT w.paused
      AND (v.account_id, v.project_id, v.workflow_id, v.version)
        = (w.account_id, w.project_id, w.id, w.active_version)
    LEFT JOIN LATERAL (
        SELECT revision, policy FROM public.gateway_routing_policies
        WHERE account_id = w.account_id AND project_id IS NULL ORDER BY revision DESC LIMIT 1
    ) org ON v.version IS NOT NULL
    LEFT JOIN LATERAL (
        SELECT revision, policy FROM public.gateway_routing_policies
        WHERE account_id = w.account_id AND project_id = w.project_id ORDER BY revision DESC LIMIT 1
    ) project ON v.version IS NOT NULL
    WHERE (w.account_id, w.project_id, w.id) = (p_account, p_project, p_workflow);
    outcome := CASE WHEN FOUND THEN 'open' ELSE 'missing' END;
    RETURN NEXT;
END
$$;

REVOKE EXECUTE ON FUNCTION public.gateway_open_workflow_app(text,text,text,text,text) FROM PUBLIC;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (249, 248);
