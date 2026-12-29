ALTER TABLE public.gateway_provider_runs
    ADD COLUMN chat_recovery_attempt text,
    ADD COLUMN chat_recovery_parameters bytea,
    ADD COLUMN chat_recovery_requeued boolean NOT NULL DEFAULT false;

CREATE FUNCTION public.gateway_clear_chat_recovery() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    NEW.chat_recovery_attempt := NULL;
    NEW.chat_recovery_parameters := NULL;
    NEW.poll_deadline := NULL;
    RETURN NEW;
END
$$;

-- Completion, expiration, cancellation and offer fallback already release the
-- lease or clear its payload. Preserve the marker when a lookup yields its lease.
CREATE TRIGGER gateway_clear_chat_recovery
BEFORE UPDATE OF lease_until, request_payload, poll_deadline ON public.gateway_provider_runs
FOR EACH ROW WHEN (OLD.chat_recovery_attempt IS NOT NULL AND (
    NEW.lease_until IS NULL OR NEW.request_payload IS NULL OR NEW.poll_deadline IS NULL
)) EXECUTE FUNCTION public.gateway_clear_chat_recovery();

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (226, 225);
