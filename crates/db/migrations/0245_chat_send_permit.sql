-- Authorize an ordinary, platform-key chat and arm optional recovery in
-- the same implicit transaction. No network call occurs under these locks.
CREATE FUNCTION public.gateway_chat_send_permit(
    p_request text, p_lease timestamptz, p_org_revision integer, p_project_revision integer,
    p_offer text, p_alternate_estimate bigint, p_account text, p_project text,
    p_attempt text, p_parameters bytea, p_window integer
) RETURNS boolean LANGUAGE plpgsql VOLATILE
SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    decision record;
BEGIN
    IF current_setting('transaction_isolation') <> 'read committed' THEN
        RAISE EXCEPTION 'chat permit requires explicit transaction' USING ERRCODE = 'TCA11';
    END IF;
    IF num_nonnulls(p_attempt, p_parameters, p_window) NOT IN (0, 3)
       OR p_window NOT BETWEEN 1 AND 1800 THEN
        RETURN false;
    END IF;
    IF NOT public.gateway_lock_provider_submission(p_account, p_request, p_lease) THEN
        RETURN false;
    END IF;
    -- This lock is held until commit. A second claimant for the same lease
    -- sees the first claimant's consumed pending flag after waiting.
    PERFORM 1 FROM public.gateway_requests r
    WHERE r.id = p_request AND r.account_id = p_account AND r.project_id = p_project
      AND r.adapter = 'openai_compatible_chat' AND r.provider_credential_version IS NULL
      AND r.chat_submission_pending AND r.content_removed_at IS NULL;
    IF NOT FOUND THEN
        RETURN false;
    END IF;

    SELECT * INTO decision FROM public.gateway_authorize_provider_submission(
        p_request, p_lease, p_org_revision, p_project_revision, p_offer,
        p_alternate_estimate, NULL, NULL, NULL, NULL
    );
    IF NOT FOUND THEN
        RETURN false;
    END IF;
    IF decision.approval_valid IS NOT TRUE OR
       (decision.ready AND (decision.key_available IS NOT TRUE OR decision.funding_available IS NOT TRUE)) THEN
        -- Roll back before the explicit path resolves a possible rejection.
        RAISE EXCEPTION 'chat permit requires explicit transaction' USING ERRCODE = 'TCA11';
    END IF;
    IF decision.ready IS NOT TRUE THEN
        -- Preserve the release on policy changes and temporary holds.
        RETURN false;
    END IF;

    IF p_attempt IS NOT NULL THEN
        -- Match chat_recovery::arm's lease, retention and marker checks.
        WITH live AS (
            SELECT r.id FROM public.gateway_requests r JOIN public.gateway_provider_runs p ON p.request_id = r.id
            WHERE r.id = p_request AND p.lease_until = p_lease AND p.lease_until > clock_timestamp()
              AND r.adapter = 'openai_compatible_chat' AND r.provider_submit_started_at >= r.dispatched_at
              AND num_nonnulls(r.succeeded_at, r.failed_at, r.canceled_at, r.uncertain_at, r.content_removed_at) = 0
              AND p.chat_recovery_attempt IS NULL AND p.request_payload IS NOT NULL
            FOR UPDATE OF r, p
        )
        UPDATE public.gateway_provider_runs p SET chat_recovery_attempt = p_attempt,
            chat_recovery_parameters = p_parameters, poll_deadline = clock_timestamp() + p_window * interval '1 second'
        FROM live WHERE p.request_id = live.id;
        IF NOT FOUND THEN
            RAISE EXCEPTION 'chat recovery marker unavailable' USING ERRCODE = 'TCA12';
        END IF;
    END IF;
    RETURN true;
END
$$;

REVOKE EXECUTE ON FUNCTION public.gateway_chat_send_permit(
    text, timestamptz, integer, integer, text, bigint, text, text, text, bytea, integer
) FROM PUBLIC;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (245, 244);
