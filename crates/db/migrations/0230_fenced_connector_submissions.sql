ALTER TABLE public.gateway_provider_runs
    ADD COLUMN connector_attempt smallint CHECK (connector_attempt IN (1, 2));

CREATE INDEX gateway_provider_connector_recovery_idx
    ON public.gateway_provider_runs (binding_digest, lease_until, request_id)
    WHERE connector_attempt IS NOT NULL AND upstream_handle IS NULL AND poll_deadline IS NOT NULL;

-- Arm in the same database exchange and transaction as dispatch authorization.
-- The shorter lease leaves room for the connector's longest submission timeout.
CREATE FUNCTION public.gateway_authorize_fenced_connector_submission(
    p_request text, p_lease timestamptz, p_org_revision integer, p_project_revision integer,
    p_offer text, p_alternate_estimate bigint, p_lock_account text,
    p_cooldown_project text, p_cooldown_binding text, p_cooldown_model text
) RETURNS TABLE (ready boolean, key_available boolean, approval_valid boolean, funding_available boolean,
    connector_attempt smallint, connector_lease timestamptz)
LANGUAGE plpgsql VOLATILE ROWS 1
SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    SELECT d.ready, d.key_available, d.approval_valid, d.funding_available
    INTO ready, key_available, approval_valid, funding_available
    FROM public.gateway_authorize_provider_submission(
        p_request, p_lease, p_org_revision, p_project_revision, p_offer,
        p_alternate_estimate, p_lock_account, p_cooldown_project, p_cooldown_binding, p_cooldown_model
    ) d;
    IF NOT FOUND THEN
        RETURN;
    END IF;

    IF ready AND key_available AND approval_valid AND funding_available THEN
        UPDATE public.gateway_provider_runs p SET connector_attempt = coalesce(p.connector_attempt, 1),
            lease_until = clock_timestamp() + interval '15 seconds',
            poll_deadline = clock_timestamp() + interval '2 minutes'
        FROM public.gateway_requests r
        WHERE r.id = p_request AND p.request_id = r.id
          AND p.lease_until = p_lease AND p.lease_until > clock_timestamp()
          AND r.adapter = 'connector_queue' AND r.provider_submit_started_at >= r.dispatched_at
          AND num_nonnulls(r.succeeded_at, r.failed_at, r.canceled_at, r.uncertain_at, r.content_removed_at) = 0
          AND p.request_payload IS NOT NULL AND p.poll_deadline IS NULL
          AND p.upstream_handle IS NULL AND p.accepted_at IS NULL
        RETURNING p.connector_attempt, p.lease_until INTO connector_attempt, connector_lease;
    END IF;
    RETURN NEXT;
END
$$;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (230, 229);
