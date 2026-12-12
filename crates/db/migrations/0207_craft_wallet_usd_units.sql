-- Keep existing operation IDs and rescale reservations already accepted by Craft Wallet.
ALTER TABLE public.gateway_craft_wallet_jobs
    ALTER COLUMN amount_usd_nanos TYPE numeric USING amount_usd_nanos::numeric * 1000000000000000;
ALTER TABLE public.gateway_craft_wallet_jobs RENAME COLUMN amount_usd_nanos TO amount_usd_units;
ALTER TABLE public.gateway_craft_wallet_jobs ADD CONSTRAINT gateway_craft_wallet_whole_usd_units
    CHECK (scale(amount_usd_units) = 0 AND amount_usd_units < 100000000000000000000000000000000000000);

-- Old snapshots predate exact pricing. New snapshots must use the canonical integer string.
CREATE FUNCTION public.gateway_craft_wallet_quote_units(quote jsonb, estimate_nanos bigint)
RETURNS numeric LANGUAGE sql IMMUTABLE PARALLEL SAFE SET search_path = pg_catalog AS $$
    SELECT CASE
        WHEN quote #> '{funding,managed_wallet_amount_usd_units}' IS NULL
            THEN estimate_nanos::numeric * 1000000000000000
        WHEN jsonb_typeof(quote #> '{funding,managed_wallet_amount_usd_units}') = 'string'
            AND (quote #>> '{funding,managed_wallet_amount_usd_units}') ~ '^[1-9][0-9]{0,37}$'
            THEN (quote #>> '{funding,managed_wallet_amount_usd_units}')::numeric
    END
$$;

CREATE OR REPLACE FUNCTION public.gateway_credit_guard_provider_send()
RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER
SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM gateway_craft_wallet_jobs WHERE request_id = NEW.id) THEN
        IF NOT EXISTS (
            SELECT 1 FROM gateway_craft_wallet_jobs
            WHERE request_id = NEW.id AND state = 'held' AND amount_usd_units = public.gateway_craft_wallet_quote_units(NEW.quote, NEW.estimated_usd_nanos)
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

CREATE OR REPLACE FUNCTION public.gateway_craft_wallet_guard_claim() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM gateway_craft_wallet_jobs WHERE request_id = NEW.id
        AND (state <> 'held' OR amount_usd_units IS DISTINCT FROM
            public.gateway_craft_wallet_quote_units(NEW.quote, NEW.estimated_usd_nanos))) THEN
        RAISE EXCEPTION 'Shared wallet dispatch requires a confirmed funding hold';
    END IF;
    RETURN NEW;
END;
$$;
INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema) VALUES (207, 207);
