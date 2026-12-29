-- Check current retention without fetching or locking stored output.
CREATE FUNCTION public.gateway_chat_content_availability(
    p_request text, p_account text, p_project text, p_client text
) RETURNS TABLE (removed boolean, expired boolean)
LANGUAGE sql VOLATILE ROWS 1
SET search_path = pg_catalog, public, pg_temp AS $$
    SELECT r.content_removed_at IS NOT NULL,
           CASE WHEN r.succeeded_at IS NOT NULL THEN
               p.response_payload IS NULL OR p.result_expires_at IS NULL
                   OR p.result_expires_at <= clock_timestamp()
           ELSE
               coalesce(r.failed_at, r.uncertain_at, r.canceled_at, 'infinity'::timestamptz)
                   <= clock_timestamp() - interval '1 hour'
           END
    FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id
    WHERE r.id = p_request AND r.account_id = p_account AND r.project_id = p_project
      AND (p_client IS NULL OR r.client_ref = p_client)
      AND r.adapter IN ('openrouter_chat', 'openai_compatible_chat')
$$;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (222, 221);
