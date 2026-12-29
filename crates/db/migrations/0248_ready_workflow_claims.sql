-- Accelerate ready-only refills between full workflow claims.
CREATE INDEX workflow_runs_ready_only_idx ON public.workflow_runs(next_at,id)
WHERE status IN ('queued','running','reconciling')
  AND waiting_request_lease IS DISTINCT FROM lease;

CREATE OR REPLACE FUNCTION public.gateway_wake_waiting_workflow() RETURNS trigger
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
          AND w.deadline > statement_timestamp()
        FOR UPDATE SKIP LOCKED
    )
    UPDATE public.workflow_runs w SET next_at = LEAST(w.next_at, statement_timestamp()),
        waiting_request_id = NULL, waiting_request_lease = NULL
    FROM waiting WHERE w.id = waiting.id;
    RETURN NULL;
END
$$;


-- A schema-247 worker always runs the full reconciliation query.
INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (248, 247);
