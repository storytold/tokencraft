-- Take the dispatch boundary, account, and request locks in the existing order.
-- Separate statements in each volatile routine retain the READ COMMITTED
-- snapshots taken after waiting on policy, control, and lease changes.
CREATE FUNCTION public.gateway_lock_provider_submission(p_account text, p_request text, p_lease timestamptz)
RETURNS boolean LANGUAGE plpgsql VOLATILE
SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    PERFORM pg_advisory_xact_lock_shared(hashtextextended('gateway_dispatch_boundary:' || p_account, 0));
    PERFORM a.id FROM public.accounts a WHERE a.id = p_account FOR SHARE;
    IF NOT FOUND THEN
        RETURN false;
    END IF;

    PERFORM r.id FROM public.gateway_requests r JOIN public.gateway_provider_runs p ON p.request_id = r.id
    WHERE r.id = p_request AND r.account_id = p_account
      AND p.lease_until = p_lease AND p.lease_until > clock_timestamp()
      AND r.dispatched_at IS NOT NULL AND p.request_payload IS NOT NULL
      AND num_nonnulls(r.succeeded_at, r.canceled_at, r.failed_at, r.uncertain_at) = 0
    FOR UPDATE OF r;
    RETURN FOUND;
END
$$;

-- An ordinary submission can take its locks and record send authorization in
-- one exchange. A caller with extra evidence already holds the same locks.
CREATE FUNCTION public.gateway_authorize_provider_submission(
    p_request text, p_lease timestamptz, p_org_revision integer, p_project_revision integer,
    p_offer text, p_alternate_estimate bigint, p_lock_account text,
    p_cooldown_project text, p_cooldown_binding text, p_cooldown_model text
) RETURNS TABLE (ready boolean, key_available boolean, approval_valid boolean, funding_available boolean)
LANGUAGE plpgsql VOLATILE ROWS 1
SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    IF p_lock_account IS NOT NULL THEN
        IF NOT public.gateway_lock_provider_submission(p_lock_account, p_request, p_lease) THEN
            RETURN;
        END IF;
        IF p_cooldown_binding IS NOT NULL THEN
            PERFORM pg_advisory_xact_lock_shared(hashtextextended('gateway_queue_cooldown:' ||
                jsonb_build_array(p_lock_account, p_cooldown_project, p_cooldown_binding, p_cooldown_model)::text, 0));
        END IF;
    END IF;

    RETURN QUERY
    WITH decision AS (
        SELECT r.id, NOT EXISTS (
            SELECT 1 FROM gateway_dispatch_controls c WHERE c.account_id = r.account_id
              AND (c.pause_all OR r.provider = ANY(c.paused_providers))
        ) AND NOT EXISTS (
            SELECT 1 FROM gateway_dispatch_offer_holds h WHERE h.account_id = r.account_id AND h.offer_id = $5
              AND (h.project_id IS NULL OR h.project_id = r.project_id)
              AND h.resume_at > clock_timestamp()
        ) AND (r.adapter <> 'connector_queue' OR NOT EXISTS (
            SELECT 1 FROM gateway_queue_cooldowns c WHERE c.account_id = r.account_id
              AND c.project_id = r.project_id AND c.binding_digest = p.binding_digest
              AND c.upstream_model = p.upstream_model AND c.available_after > clock_timestamp()
        )) AND $3 = coalesce((SELECT revision FROM gateway_routing_policies
            WHERE account_id = r.account_id AND project_id IS NULL ORDER BY revision DESC LIMIT 1), 0)
           AND $4 = coalesce((SELECT revision FROM gateway_routing_policies
            WHERE account_id = r.account_id AND project_id = r.project_id ORDER BY revision DESC LIMIT 1), 0)
        AS ready,
        send_boundary.submit_started_at,
        coalesce($6::bigint, r.estimated_usd_nanos) AS send_estimate,
        CASE WHEN r.offer_id = $5 THEN $6::bigint IS NULL ELSE coalesce(
            (r.quote #>> '{funding,mode}') IS NULL
            AND (r.quote->>'expires_at')::timestamptz > send_boundary.submit_started_at
            AND $6 BETWEEN 0 AND r.budget_reserved_usd_nanos
            AND (r.quote#>'{input,fallback_offer_ids}') ? $5
            AND EXISTS (
                SELECT 1 FROM jsonb_array_elements(r.quote->'candidates') AS candidate
                WHERE candidate->>'offer_id' = $5 AND candidate->>'reason' = 'eligible'
                  AND $6 <= (candidate->>'estimated_usd_nanos')::bigint
            ),
            false
        ) END AS approval_valid,
        r.provider_credential_version IS NULL OR EXISTS (
            SELECT 1 FROM gateway_provider_credentials c
            WHERE (c.account_id, c.scope_id, c.adapter, c.binding_slot, c.version) =
                  (r.account_id, r.provider_credential_scope_id, r.adapter,
                   r.provider_credential_binding_slot, r.provider_credential_version)
              AND c.binding_digest = p.binding_digest AND c.revoked_at IS NULL AND c.encrypted_key IS NOT NULL
        ) AS key_available,
        CASE
            WHEN r.quote #>> '{funding,mode}' IS DISTINCT FROM 'managed_credits' THEN true
            WHEN wallet.request_id IS NOT NULL THEN
                wallet.state = 'held' AND wallet.local_user_id IS NOT DISTINCT FROM r.actor_id
                AND wallet.amount_usd_units = public.gateway_craft_wallet_quote_units(r.quote, r.estimated_usd_nanos)
                AND (r.quote ->> 'currency') IS NOT DISTINCT FROM 'USD'
            ELSE EXISTS (
                SELECT 1 FROM gateway_credit_holds h
                WHERE h.request_id = r.id AND h.account_id = r.account_id AND h.project_id = r.project_id
                  AND h.offer_id = r.offer_id AND h.price_revision = (r.quote ->> 'catalog_revision')
                  AND h.currency = (r.quote ->> 'currency') AND h.amount_usd_nanos = r.estimated_usd_nanos
                  AND h.status = 'held'
            )
        END AS funding_available
        FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id
        LEFT JOIN gateway_craft_wallet_jobs wallet ON wallet.request_id = r.id
        CROSS JOIN LATERAL (SELECT greatest(r.dispatched_at, clock_timestamp()) AS submit_started_at) send_boundary
        WHERE r.id = $1 AND p.lease_until = $2 AND p.lease_until > clock_timestamp()
    ), boundary AS (
        UPDATE gateway_requests r
        SET dispatched_at = CASE WHEN decision.ready THEN r.dispatched_at END,
            chat_submission_pending = false,
            provider_submit_started_at = CASE WHEN decision.ready THEN decision.submit_started_at
                ELSE r.provider_submit_started_at END,
            estimated_usd_nanos = CASE WHEN decision.ready THEN decision.send_estimate ELSE r.estimated_usd_nanos END,
            billable_dispatch_at = CASE WHEN decision.ready AND decision.send_estimate > 0
                THEN coalesce(r.billable_dispatch_at, decision.submit_started_at) ELSE r.billable_dispatch_at END,
            connector_submit_started_at = CASE WHEN decision.ready AND r.adapter = 'connector_queue'
                THEN decision.submit_started_at ELSE r.connector_submit_started_at END
        FROM decision WHERE r.id = decision.id AND decision.approval_valid
          AND (NOT decision.ready OR (decision.key_available AND decision.funding_available))
        RETURNING r.id, r.account_id, r.project_id, r.client_ref, r.provider, r.model,
                  decision.ready, decision.submit_started_at
    ), released AS (
        UPDATE gateway_provider_runs p SET lease_until = NULL FROM boundary
        WHERE p.request_id = boundary.id AND p.lease_until = $2 AND NOT boundary.ready
    ), recorded AS (
        INSERT INTO gateway_provider_dispatch_evidence
            (account_id, project_id, request_id, client_ref, provider, offer_id, model, authorized_at)
        SELECT account_id, project_id, id, client_ref, provider, $5, model, submit_started_at
        FROM boundary WHERE boundary.ready
    )
    SELECT decision.ready, decision.key_available, decision.approval_valid, decision.funding_available FROM decision;
END
$$;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (218, 217);
