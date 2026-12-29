-- Preserve five-minute summaries for existing readers. Recent one-minute
-- summaries use a separate watch and invalidation key.
CREATE TABLE public.gateway_usage_recent_buckets (
    LIKE public.gateway_usage_buckets INCLUDING ALL,
    FOREIGN KEY (account_id, project_id) REFERENCES public.gateway_projects (account_id, id) ON DELETE CASCADE
);

CREATE TABLE public.gateway_usage_recent_bucket_changes (
    LIKE public.gateway_usage_bucket_changes INCLUDING ALL
);

CREATE FUNCTION public.gateway_usage_recent_bucket_start(at timestamptz) RETURNS timestamptz
LANGUAGE sql IMMUTABLE STRICT
SET search_path = pg_catalog, pg_temp AS $$
    SELECT date_bin(interval '1 minute', at, 'epoch'::timestamptz)
$$;

CREATE FUNCTION public.gateway_usage_recent_bucket_fresh(account text, project text, bucket timestamptz, captured pg_snapshot)
RETURNS boolean LANGUAGE sql STABLE STRICT
SET search_path = pg_catalog, pg_temp AS $$
    SELECT NOT EXISTS (
        SELECT 1 FROM public.gateway_usage_recent_bucket_changes c
        WHERE c.account_id = account AND c.project_id = project AND c.bucket_start = bucket
          AND c.writer_xid >= pg_snapshot_xmin(captured)
          AND NOT pg_visible_in_snapshot(c.writer_xid, captured)
    )
$$;

CREATE OR REPLACE FUNCTION public.gateway_mark_usage_bucket(account text, project text, created timestamptz)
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
    ON CONFLICT DO NOTHING;

    INSERT INTO public.gateway_usage_recent_bucket_changes (account_id, project_id, bucket_start, writer_xid)
    SELECT account, project, b.at, pg_current_xact_id()
    FROM (SELECT public.gateway_usage_recent_bucket_start(created) AS at) b
    -- A repeatable-read writer may have taken its snapshot before the watch
    -- existed, even when it acquired its write XID after the watch's floor.
    WHERE current_setting('transaction_isolation') <> 'read committed'
       OR EXISTS (
           SELECT 1 FROM public.gateway_usage_recent_buckets w
           WHERE w.account_id = account AND w.project_id = project AND w.bucket_start = b.at
       )
    ON CONFLICT DO NOTHING
$$;

CREATE OR REPLACE FUNCTION public.gateway_track_usage_receipt() RETURNS trigger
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
        IF ROW(OLD.account_id, OLD.project_id, public.gateway_usage_recent_bucket_start(OLD.created_at))
           IS DISTINCT FROM ROW(NEW.account_id, NEW.project_id, public.gateway_usage_recent_bucket_start(NEW.created_at)) THEN
            PERFORM public.gateway_mark_usage_bucket(OLD.account_id, OLD.project_id, OLD.created_at);
        END IF;
    END IF;
    PERFORM public.gateway_mark_usage_bucket(NEW.account_id, NEW.project_id, NEW.created_at);
    RETURN NULL;
END
$$;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (242, 241);
