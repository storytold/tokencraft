-- Coalesce the opening checks for an ordinary project-key admission only.
-- The caller owns the READ COMMITTED transaction, checks replay authority
-- and enforces current key permissions and submission credit before commit.
CREATE FUNCTION public.gateway_open_key_admission(
    p_account text, p_project text, p_actor text, p_digest text, p_client text
) RETURNS text
LANGUAGE plpgsql VOLATILE SECURITY INVOKER
SET search_path = pg_catalog, public, pg_temp
AS $$
DECLARE
    is_paused boolean;
BEGIN
    -- Match lock_admission_key, including its cross-version lock identity.
    PERFORM pg_advisory_xact_lock(hashtextextended(
        'gateway_request_admission:' || jsonb_build_array(p_account, p_project, p_actor, p_digest)::text, 0));
    PERFORM id FROM public.accounts
    WHERE id = p_account AND status = 'active' AND deleted_at IS NULL FOR SHARE;
    IF NOT FOUND THEN
        RETURN 'inactive';
    END IF;

    -- Separate statements in a volatile function refresh the snapshot after
    -- each wait. A receipt can be replayed even while admissions are paused.
    IF EXISTS (
        SELECT 1 FROM public.gateway_requests
        WHERE account_id = p_account AND project_id = p_project AND actor_id = p_actor
          AND idempotency_digest = p_digest AND (p_client IS NULL OR client_ref = p_client)
    ) THEN
        RETURN 'existing';
    END IF;
    LOCK TABLE public.gateway_admission_control IN ACCESS SHARE MODE;
    SELECT paused INTO STRICT is_paused FROM public.gateway_admission_control WHERE singleton;
    IF is_paused IS FALSE THEN
        RETURN 'open';
    END IF;
    RETURN 'paused';
END
$$;

REVOKE EXECUTE ON FUNCTION public.gateway_open_key_admission(text, text, text, text, text) FROM PUBLIC;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (246, 245);
