-- Shared wallet funding is an optional sandbox queue. The request owns the
-- durable operation ID. Only a confirmed remote reservation unlocks dispatch.
CREATE TABLE public.gateway_craft_wallet_jobs (
    request_id text PRIMARY KEY REFERENCES public.gateway_requests(id),
    local_user_id text NOT NULL,
    linked_subject text NOT NULL,
    amount_usd_nanos bigint NOT NULL CHECK (amount_usd_nanos > 0),
    original_dispatch_after timestamptz NOT NULL,
    state text NOT NULL DEFAULT 'pending' CHECK (state IN ('pending', 'held', 'captured', 'released', 'declined')),
    updated_at timestamptz NOT NULL DEFAULT statement_timestamp(),
    retry_after timestamptz NOT NULL DEFAULT statement_timestamp(),
    lease bigint NOT NULL DEFAULT 0
);

CREATE INDEX gateway_craft_wallet_jobs_due ON public.gateway_craft_wallet_jobs(retry_after, request_id)
    WHERE state IN ('pending', 'held');

CREATE OR REPLACE FUNCTION public.gateway_credit_guard_provider_send()
RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER
SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM gateway_craft_wallet_jobs WHERE request_id = NEW.id) THEN
        IF NOT EXISTS (
            SELECT 1 FROM gateway_craft_wallet_jobs
            WHERE request_id = NEW.id AND state = 'held' AND amount_usd_nanos = NEW.estimated_usd_nanos
                AND (NEW.quote ->> 'currency') = 'USD'
        ) THEN
            RAISE EXCEPTION 'Shared wallet dispatch requires a confirmed funding hold';
        END IF;
    ELSIF NOT EXISTS (
        SELECT 1 FROM gateway_credit_holds h
        WHERE h.request_id = NEW.id AND h.account_id = NEW.account_id AND h.project_id = NEW.project_id
          AND h.offer_id = NEW.offer_id AND h.price_revision = (NEW.quote ->> 'catalog_revision')
          AND h.currency = (NEW.quote ->> 'currency')
          AND h.amount_usd_nanos = NEW.estimated_usd_nanos AND h.status = 'held'
    ) THEN
        RAISE EXCEPTION 'Managed provider send requires an active credit hold';
    END IF;
    RETURN NEW;
END;
$$;

CREATE FUNCTION public.gateway_craft_wallet_guard_claim() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM gateway_craft_wallet_jobs WHERE request_id = NEW.id
        AND (state <> 'held' OR amount_usd_nanos IS DISTINCT FROM NEW.estimated_usd_nanos)) THEN
        RAISE EXCEPTION 'Shared wallet dispatch requires a confirmed funding hold';
    END IF;
    RETURN NEW;
END;
$$;
REVOKE EXECUTE ON FUNCTION public.gateway_craft_wallet_guard_claim() FROM PUBLIC;

CREATE TRIGGER gateway_craft_wallet_guard_claim
BEFORE UPDATE OF guarded_dispatch_at ON public.gateway_requests
FOR EACH ROW WHEN (
    NEW.guarded_dispatch_at IS NOT NULL
    AND NEW.guarded_dispatch_at IS DISTINCT FROM OLD.guarded_dispatch_at
    AND NEW.quote #>> '{funding,mode}' = 'managed_credits'
) EXECUTE FUNCTION public.gateway_craft_wallet_guard_claim();

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema) VALUES (206, 205);
