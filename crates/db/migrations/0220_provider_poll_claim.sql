-- Poll work has already been accepted by the provider. Claim and commit its
-- lease in one exchange. The nonblocking lane lock still serializes fairness
-- updates. VOLATILE gives the claim a fresh snapshot after locking.
CREATE FUNCTION public.gateway_claim_provider_poll(p_bindings text[])
RETURNS TABLE (
    result_request_id text,
    result_adapter text,
    result_binding_digest text,
    result_upstream_model text,
    result_handle text,
    result_expected_outputs smallint,
    result_duration_seconds smallint,
    result_image_width integer,
    result_image_height integer,
    result_image_background text,
    result_image_format text,
    result_image_animation jsonb,
    result_lease timestamptz,
    result_workload jsonb,
    result_applied_aspect_ratio text,
    result_trace_id text,
    result_admission_span_id text,
    result_credential_version integer,
    result_observed boolean,
    result_charge_recorded boolean
)
LANGUAGE plpgsql VOLATILE ROWS 1
SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    poll_lane constant text := 'provider_poll';
BEGIN
    IF NOT pg_try_advisory_xact_lock(hashtext('gateway_queue_claim'), hashtext(poll_lane)) THEN
        RETURN;
    END IF;
    -- Probe the indexed prefix during short bursts. If it fills, rank the
    -- complete eligible set to retain fairness across projects.
    RETURN QUERY
    WITH prefix AS MATERIALIZED (
      SELECT p.request_id, p.poll_after, p.recheck_requested_at
      FROM gateway_provider_runs p
      WHERE p.binding_digest = ANY(p_bindings) AND p.poll_after IS NOT NULL
        AND greatest(p.poll_after, p.poll_retry_after, p.lease_until) <= statement_timestamp()
        AND p.poll_deadline > statement_timestamp()
      ORDER BY p.binding_digest, greatest(p.poll_after, p.poll_retry_after, p.lease_until), p.request_id
      LIMIT 1024
    ), saturated AS MATERIALIZED (
      SELECT count(*) = 1024 AS full_queue FROM prefix
    ), ranked_prefix AS (
      SELECT p.request_id, p.poll_after, r.sid,
             coalesce(q.turn, 0) AS turn
      FROM prefix p
      CROSS JOIN LATERAL (
          SELECT r.project_id, r.sid FROM gateway_requests r
          WHERE r.id = p.request_id AND r.adapter = 'connector_queue'
            AND num_nonnulls(r.succeeded_at, r.failed_at, r.canceled_at) = 0
            AND (r.uncertain_at IS NULL OR p.recheck_requested_at IS NOT NULL)
          LIMIT 1
      ) r
      LEFT JOIN gateway_queue_turns q ON q.project_id = r.project_id AND q.lane = poll_lane
      WHERE NOT (SELECT full_queue FROM saturated)
      ORDER BY coalesce(q.turn, 0), p.poll_after, r.sid
    ), ready_prefix AS (
      SELECT candidate.id, candidate.project_id
      FROM ranked_prefix p
      CROSS JOIN LATERAL (
          SELECT r.id, r.project_id FROM gateway_requests r
          JOIN gateway_provider_runs run ON run.request_id = r.id
          WHERE r.id = p.request_id AND r.adapter = 'connector_queue'
            AND num_nonnulls(r.succeeded_at, r.failed_at, r.canceled_at) = 0
            AND (r.uncertain_at IS NULL OR run.recheck_requested_at IS NOT NULL)
          LIMIT 1 FOR UPDATE OF r, run SKIP LOCKED
      ) candidate
      ORDER BY p.turn, p.poll_after, p.sid LIMIT 1
    ), ready_full AS (
      SELECT r.id, r.project_id
      FROM gateway_provider_runs p JOIN gateway_requests r ON r.id = p.request_id
      LEFT JOIN gateway_queue_turns q ON q.project_id = r.project_id AND q.lane = poll_lane
      WHERE (SELECT full_queue FROM saturated)
        AND r.adapter = 'connector_queue' AND p.binding_digest = ANY(p_bindings)
        AND p.poll_after IS NOT NULL
        AND greatest(p.poll_after, p.poll_retry_after, p.lease_until) <= statement_timestamp()
        AND p.poll_deadline > statement_timestamp()
        AND num_nonnulls(r.succeeded_at, r.failed_at, r.canceled_at) = 0
        AND (r.uncertain_at IS NULL OR p.recheck_requested_at IS NOT NULL)
      ORDER BY coalesce(q.turn, 0), p.poll_after, r.sid
      LIMIT 1 FOR UPDATE OF r, p SKIP LOCKED
    ), ready AS (
      SELECT id, project_id FROM ready_prefix
      UNION ALL
      SELECT id, project_id FROM ready_full
    ), leased AS (
      UPDATE gateway_provider_runs p SET lease_until = clock_timestamp() + interval '20 seconds',
          poll_retry_after = NULL
      FROM ready WHERE p.request_id = ready.id AND p.binding_digest = ANY(p_bindings)
        AND p.poll_after IS NOT NULL
        AND greatest(p.poll_after, p.poll_retry_after, p.lease_until) <= clock_timestamp()
        AND p.poll_deadline > clock_timestamp()
      RETURNING p.request_id, p.binding_digest, p.upstream_model, p.upstream_handle, p.lease_until,
                p.result_observed_at, ready.project_id
    ), served AS (
      INSERT INTO gateway_queue_turns (project_id, lane)
      SELECT project_id, poll_lane FROM leased
      ON CONFLICT (project_id, lane) DO UPDATE SET turn = excluded.turn
    )
    SELECT p.request_id AS request_id, r.adapter AS adapter, p.binding_digest AS binding_digest,
              p.upstream_model AS upstream_model, p.upstream_handle AS handle,
              coalesce((r.quote #>> '{input,workload,count}')::smallint, 1::smallint) AS expected_outputs,
              (r.quote #>> '{input,workload,duration_seconds}')::smallint AS duration_seconds,
              (r.quote #>> '{candidates,0,output_size,width}')::integer AS image_width,
              (r.quote #>> '{candidates,0,output_size,height}')::integer AS image_height,
              r.quote #>> '{candidates,0,applied_output,background}' AS image_background,
              r.quote #>> '{candidates,0,applied_output,format}' AS image_format,
              r.quote #> '{candidates,0,applied_output,animation}' AS image_animation,
              p.lease_until AS lease,
              r.quote #> '{input,workload}' AS workload,
              r.quote #>> '{candidates,0,applied_aspect_ratio}' AS applied_aspect_ratio,
              r.trace_id AS trace_id, r.admission_span_id AS admission_span_id,
              r.provider_credential_version AS credential_version,
              (p.result_observed_at IS NOT NULL) AS result_observed,
              (p.result_observed_at IS NOT NULL AND EXISTS (
                  SELECT 1 FROM gateway_usage_observations u
                  WHERE u.account_id = r.account_id AND u.request_id = p.request_id
                    AND u.attempt_number = 1 AND u.source = 'connector_charge'
              )) AS charge_recorded
    FROM leased p JOIN gateway_requests r ON r.id = p.request_id;
END
$$;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (220, 219);
