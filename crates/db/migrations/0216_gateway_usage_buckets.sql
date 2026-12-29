-- Exact summaries for closed buckets of the project-wide default Usage report.
-- A watch is committed before its visibility floor is recorded. A refresh
-- waits for transactions that could have missed the watch before publishing.
CREATE TABLE public.gateway_usage_buckets (
    account_id text NOT NULL,
    project_id text NOT NULL,
    bucket_start timestamptz NOT NULL,
    opened_by xid8 NOT NULL DEFAULT pg_current_xact_id(),
    ready_after xid8,
    captured_snapshot pg_snapshot,
    report_version smallint,
    report jsonb CHECK (jsonb_typeof(report) = 'array'),
    report_bytes integer GENERATED ALWAYS AS (octet_length(report::text)) STORED,
    PRIMARY KEY (account_id, project_id, bucket_start),
    FOREIGN KEY (account_id, project_id) REFERENCES public.gateway_projects (account_id, id) ON DELETE CASCADE,
    CHECK (num_nonnulls(captured_snapshot, report_version, report) IN (0, 3)),
    CHECK (captured_snapshot IS NULL OR ready_after IS NOT NULL)
);

-- A top-level transaction emits at most one marker per affected bucket.
CREATE TABLE public.gateway_usage_bucket_changes (
    account_id text NOT NULL,
    project_id text NOT NULL,
    bucket_start timestamptz NOT NULL,
    writer_xid xid8 NOT NULL,
    PRIMARY KEY (account_id, project_id, bucket_start, writer_xid)
);

CREATE INDEX gateway_usage_buckets_expiry_idx
    ON public.gateway_usage_buckets (bucket_start, account_id, project_id);
CREATE INDEX gateway_usage_bucket_changes_expiry_idx
    ON public.gateway_usage_bucket_changes (bucket_start, account_id, project_id, writer_xid);

CREATE FUNCTION public.gateway_usage_bucket_start(at timestamptz) RETURNS timestamptz
LANGUAGE sql IMMUTABLE STRICT
SET search_path = pg_catalog, pg_temp AS $$
    SELECT date_bin(interval '5 minutes', at, 'epoch'::timestamptz)
$$;

CREATE FUNCTION public.gateway_usage_bucket_fresh(account text, project text, bucket timestamptz, captured pg_snapshot)
RETURNS boolean LANGUAGE sql STABLE STRICT
SET search_path = pg_catalog, pg_temp AS $$
    SELECT NOT EXISTS (
        SELECT 1 FROM public.gateway_usage_bucket_changes c
        WHERE c.account_id = account AND c.project_id = project AND c.bucket_start = bucket
          AND c.writer_xid >= pg_snapshot_xmin(captured)
          AND NOT pg_visible_in_snapshot(c.writer_xid, captured)
    )
$$;

CREATE FUNCTION public.gateway_mark_usage_bucket(account text, project text, created timestamptz)
RETURNS void LANGUAGE sql VOLATILE STRICT
SET search_path = pg_catalog, pg_temp AS $$
    INSERT INTO public.gateway_usage_bucket_changes (account_id, project_id, bucket_start, writer_xid)
    SELECT account, project, b.at, pg_current_xact_id()
    FROM (SELECT public.gateway_usage_bucket_start(created) AS at) b
    -- A repeatable-read writer may have taken its snapshot before the watch
    -- existed, even when it acquired its write XID after the watch's floor.
    WHERE current_setting('transaction_isolation') <> 'read committed'
       OR EXISTS (
           SELECT 1 FROM public.gateway_usage_buckets w
           WHERE w.account_id = account AND w.project_id = project AND w.bucket_start = b.at
       )
    ON CONFLICT DO NOTHING
$$;

CREATE FUNCTION public.gateway_track_usage_receipt() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER
SET search_path = pg_catalog, pg_temp AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        PERFORM public.gateway_mark_usage_bucket(OLD.account_id, OLD.project_id, OLD.created_at);
        RETURN NULL;
    END IF;
    IF TG_OP = 'UPDATE' THEN
        IF ROW(OLD.account_id, OLD.project_id, OLD.created_at, OLD.id, OLD.provider, OLD.adapter,
               OLD.estimated_usd_nanos, OLD.succeeded_at, OLD.canceled_at, OLD.failed_at, OLD.uncertain_at)
           IS NOT DISTINCT FROM
           ROW(NEW.account_id, NEW.project_id, NEW.created_at, NEW.id, NEW.provider, NEW.adapter,
               NEW.estimated_usd_nanos, NEW.succeeded_at, NEW.canceled_at, NEW.failed_at, NEW.uncertain_at) THEN
            RETURN NULL;
        END IF;
        IF ROW(OLD.account_id, OLD.project_id, public.gateway_usage_bucket_start(OLD.created_at))
           IS DISTINCT FROM ROW(NEW.account_id, NEW.project_id, public.gateway_usage_bucket_start(NEW.created_at)) THEN
            PERFORM public.gateway_mark_usage_bucket(OLD.account_id, OLD.project_id, OLD.created_at);
        END IF;
    END IF;
    PERFORM public.gateway_mark_usage_bucket(NEW.account_id, NEW.project_id, NEW.created_at);
    RETURN NULL;
END
$$;

CREATE FUNCTION public.gateway_track_usage_evidence() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER
SET search_path = pg_catalog, pg_temp AS $$
DECLARE
    old_request text;
    new_request text;
BEGIN
    IF TG_OP <> 'INSERT' THEN old_request := OLD.request_id; END IF;
    IF TG_OP <> 'DELETE' THEN new_request := NEW.request_id; END IF;
    PERFORM public.gateway_mark_usage_bucket(r.account_id, r.project_id, r.created_at)
    FROM public.gateway_requests r WHERE r.id IN (old_request, new_request);
    RETURN NULL;
END
$$;

REVOKE ALL ON FUNCTION public.gateway_track_usage_receipt() FROM PUBLIC;
REVOKE ALL ON FUNCTION public.gateway_track_usage_evidence() FROM PUBLIC;

CREATE TRIGGER gateway_usage_bucket_receipt
    AFTER INSERT OR DELETE OR UPDATE OF id, account_id, project_id, created_at, provider, adapter,
        estimated_usd_nanos, succeeded_at, canceled_at, failed_at, uncertain_at
    ON public.gateway_requests FOR EACH ROW EXECUTE FUNCTION public.gateway_track_usage_receipt();

CREATE TRIGGER gateway_usage_bucket_observation
    AFTER INSERT OR UPDATE OR DELETE ON public.gateway_usage_observations
    FOR EACH ROW EXECUTE FUNCTION public.gateway_track_usage_evidence();

CREATE TRIGGER gateway_usage_bucket_settlement
    AFTER INSERT OR UPDATE OR DELETE ON public.gateway_supplier_settlements
    FOR EACH ROW EXECUTE FUNCTION public.gateway_track_usage_evidence();

-- The old runtime can keep writing while grants and new replicas roll out.
-- Tracking functions run as the migration owner and no backfill is required.
INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (216, 215);
