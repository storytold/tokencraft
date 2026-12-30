-- Synthetic projection of the columns used for chat selection and locking.
CREATE TABLE gateway_requests AS
SELECT i AS sid, 'job-' || i AS id, 'project-' || i % 8 AS project_id,
       'account-' || i % 8 AS account_id, 'offer-' || i % 8 AS offer_id,
       'test'::text AS provider,
       CASE WHEN i <= 434 THEN 'openai_compatible_chat' ELSE 'connector_queue' END AS adapter,
       statement_timestamp() - interval '60 seconds' AS created_at,
       statement_timestamp() - interval '30 seconds' + i * interval '1 ms' AS dispatch_after,
       CASE WHEN i > 3366 THEN statement_timestamp() END AS dispatched_at,
       NULL::timestamptz AS canceled_at, NULL::timestamptz AS failed_at
FROM generate_series(1, 194902) i;
ALTER TABLE gateway_requests ADD PRIMARY KEY (id);
CREATE INDEX pending ON gateway_requests (dispatch_after, sid)
    WHERE dispatched_at IS NULL AND canceled_at IS NULL;
CREATE INDEX provider_pending ON gateway_requests (dispatch_after, sid)
    WHERE adapter <> 'mock' AND dispatched_at IS NULL AND canceled_at IS NULL;
CREATE INDEX connector_pending ON gateway_requests (project_id, dispatch_after, sid)
    WHERE adapter = 'connector_queue' AND dispatched_at IS NULL
      AND canceled_at IS NULL AND failed_at IS NULL;

CREATE TABLE gateway_provider_runs AS
SELECT id AS request_id, 'binding-' || sid % 8 AS binding_digest,
       NULL::jsonb AS route_retries, decode('00','hex') AS request_payload
FROM gateway_requests WHERE sid <= 22126;
ALTER TABLE gateway_provider_runs ADD PRIMARY KEY (request_id);
CREATE TABLE gateway_dispatch_controls (account_id text PRIMARY KEY, pause_all boolean, paused_providers text[]);
CREATE TABLE gateway_dispatch_offer_holds (account_id text, project_id text, offer_id text, resume_at timestamptz);
CREATE TABLE gateway_queue_turns (project_id text, lane text, turn bigint, PRIMARY KEY (project_id, lane));
INSERT INTO gateway_queue_turns
SELECT 'project-' || i, 'provider_chat_submit', 7 - i FROM generate_series(0, 7) i;
ANALYZE;
