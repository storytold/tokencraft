-- Pending child receipts are a scheduling hint for the worker that parked
-- the run. An older worker's next claim advances the lease and invalidates it.
ALTER TABLE public.workflow_runs
    ADD COLUMN waiting_request_id text,
    ADD COLUMN waiting_request_lease bigint;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (225, 224);
