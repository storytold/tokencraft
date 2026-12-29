CREATE FUNCTION public.gateway_wake_waiting_workflow() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog, public, pg_temp AS $$
BEGIN
    -- A workflow can already hold its row while admitting a child. If it does,
    -- leave its checkpoint and the existing scheduled claim to pick up the result.
    WITH waiting AS (
        SELECT w.id
        FROM public.workflow_runs w
        WHERE w.id = NEW.actor_id
          AND w.account_id = NEW.account_id AND w.project_id = NEW.project_id
          AND NEW.client_ref IS NOT DISTINCT FROM
              coalesce(w.client_ref, CASE WHEN w.version IS NOT NULL THEN w.actor_id END)
          AND w.waiting_request_id = NEW.id AND w.waiting_request_lease = w.lease
          AND w.status IN ('queued', 'running', 'reconciling')
          AND w.deadline > statement_timestamp() AND w.next_at > statement_timestamp()
        FOR UPDATE SKIP LOCKED
    )
    UPDATE public.workflow_runs w SET next_at = statement_timestamp()
    FROM waiting WHERE w.id = waiting.id;
    RETURN NULL;
END
$$;

CREATE TRIGGER gateway_wake_waiting_workflow
AFTER UPDATE OF succeeded_at, failed_at, canceled_at, uncertain_at ON public.gateway_requests
FOR EACH ROW WHEN (
    left(NEW.actor_id, 4) = 'wfr_'
    AND num_nonnulls(OLD.succeeded_at, OLD.failed_at, OLD.canceled_at, OLD.uncertain_at) = 0
    AND num_nonnulls(NEW.succeeded_at, NEW.failed_at, NEW.canceled_at, NEW.uncertain_at) > 0
) EXECUTE FUNCTION public.gateway_wake_waiting_workflow();

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (227, 225);
