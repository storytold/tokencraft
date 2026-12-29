-- Ordinary fenced submissions can commit their send permit in one exchange.
-- Use the existing transaction path to resolve rejections and unusual sessions.
CREATE FUNCTION public.gateway_fenced_connector_send_permit(
    p_request text, p_lease timestamptz, p_org_revision integer, p_project_revision integer,
    p_offer text, p_alternate_estimate bigint, p_lock_account text,
    p_cooldown_project text, p_cooldown_binding text, p_cooldown_model text
) RETURNS TABLE (attempt smallint, lease_until timestamptz)
LANGUAGE plpgsql VOLATILE ROWS 1
SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    IF current_setting('transaction_isolation') <> 'read committed' THEN
        RAISE EXCEPTION 'connector send permit requires the explicit transaction path' USING ERRCODE = 'TCA09';
    END IF;

    SELECT d.connector_attempt, d.connector_lease INTO attempt, lease_until
    FROM public.gateway_authorize_fenced_connector_submission(
        p_request, p_lease, p_org_revision, p_project_revision, p_offer,
        p_alternate_estimate, p_lock_account, p_cooldown_project, p_cooldown_binding, p_cooldown_model
    ) d;
    IF NOT FOUND THEN
        RETURN;
    END IF;
    IF attempt IS NULL OR lease_until IS NULL THEN
        -- Raising undoes any partial authorization before the explicit path
        -- checks the current state and handles a rejection or a temporary hold.
        RAISE EXCEPTION 'connector send permit requires the explicit transaction path' USING ERRCODE = 'TCA09';
    END IF;
    RETURN NEXT;
END
$$;

REVOKE EXECUTE ON FUNCTION public.gateway_fenced_connector_send_permit(
    text, timestamptz, integer, integer, text, bigint, text, text, text, text
) FROM PUBLIC;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (233, 232);
