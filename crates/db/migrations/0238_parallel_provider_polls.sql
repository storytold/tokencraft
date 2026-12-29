-- Claim only existing provider handles. Submission and result publication keep their own lease guards.
CREATE FUNCTION public.gateway_claim_provider_polls(p_bindings text[], p_limit bigint)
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
LANGUAGE plpgsql VOLATILE ROWS 8
SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    poll_lane constant text := 'provider_poll';
    batch_size constant bigint := least(greatest(p_limit, 0), 8);
BEGIN
    IF batch_size = 0 OR coalesce(cardinality(p_bindings), 0) = 0 THEN
        RETURN;
    END IF;
    -- Legacy poll claims hold the same lane exclusively during a rollout.
    IF NOT pg_try_advisory_xact_lock_shared(hashtext('gateway_queue_claim'), hashtext(poll_lane)) THEN
        RETURN;
    END IF;
    -- The indexed prefix is sufficient when it contains the whole due queue.
    -- When saturated, include projects outside the prefix in the fairness order.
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
    ), eligible AS (
      SELECT p.request_id, p.poll_after, r.project_id, r.sid
      FROM prefix p
      CROSS JOIN LATERAL (
          SELECT r.project_id, r.sid FROM gateway_requests r
          WHERE r.id = p.request_id AND r.adapter = 'connector_queue'
            AND num_nonnulls(r.succeeded_at, r.failed_at, r.canceled_at) = 0
            AND (r.uncertain_at IS NULL OR p.recheck_requested_at IS NOT NULL)
          LIMIT 1
      ) r
      WHERE NOT (SELECT full_queue FROM saturated)
      UNION ALL
      SELECT p.request_id, p.poll_after, r.project_id, r.sid
      FROM gateway_provider_runs p JOIN gateway_requests r ON r.id = p.request_id
      WHERE (SELECT full_queue FROM saturated)
        AND r.adapter = 'connector_queue' AND p.binding_digest = ANY(p_bindings)
        AND p.poll_after IS NOT NULL
        AND greatest(p.poll_after, p.poll_retry_after, p.lease_until) <= statement_timestamp()
        AND p.poll_deadline > statement_timestamp()
        AND num_nonnulls(r.succeeded_at, r.failed_at, r.canceled_at) = 0
        AND (r.uncertain_at IS NULL OR p.recheck_requested_at IS NOT NULL)
    ), ranked AS (
      SELECT eligible.*, coalesce(q.turn, 0) AS turn,
             row_number() OVER (PARTITION BY eligible.project_id ORDER BY poll_after, sid) AS project_position
      FROM eligible
      LEFT JOIN gateway_queue_turns q ON q.project_id = eligible.project_id AND q.lane = poll_lane
      ORDER BY project_position, turn, poll_after, sid
    ), ready AS (
      SELECT candidate.id, p.project_id, p.project_position, p.turn, p.poll_after, p.sid
      FROM ranked p
      CROSS JOIN LATERAL (
          SELECT r.id FROM gateway_requests r
          JOIN gateway_provider_runs run ON run.request_id = r.id
          WHERE r.id = p.request_id AND r.adapter = 'connector_queue'
            AND run.binding_digest = ANY(p_bindings) AND run.poll_after IS NOT NULL
            AND greatest(run.poll_after, run.poll_retry_after, run.lease_until) <= statement_timestamp()
            AND run.poll_deadline > statement_timestamp()
            AND num_nonnulls(r.succeeded_at, r.failed_at, r.canceled_at) = 0
            AND (r.uncertain_at IS NULL OR run.recheck_requested_at IS NOT NULL)
          LIMIT 1 FOR UPDATE OF r, run SKIP LOCKED
      ) candidate
      ORDER BY p.project_position, p.turn, p.poll_after, p.sid
      LIMIT batch_size
    ), numbered AS (
      SELECT ready.*, row_number() OVER (ORDER BY project_position, turn, poll_after, sid) AS position
      FROM ready
    ), leased AS (
      UPDATE gateway_provider_runs p SET lease_until = clock_timestamp() + interval '20 seconds',
          poll_retry_after = NULL
      FROM numbered WHERE p.request_id = numbered.id AND p.binding_digest = ANY(p_bindings)
        AND p.poll_after IS NOT NULL
        AND greatest(p.poll_after, p.poll_retry_after, p.lease_until) <= clock_timestamp()
        AND p.poll_deadline > clock_timestamp()
      RETURNING p.request_id, p.binding_digest, p.upstream_model, p.upstream_handle, p.lease_until,
                p.result_observed_at, numbered.project_id, numbered.position
    ), served_projects AS (
      SELECT project_id, max(position) AS last_position FROM leased GROUP BY project_id
    ), served AS (
      -- Turn accounting cannot delay a lease for another receipt in that project.
      INSERT INTO gateway_queue_turns (project_id, lane)
      SELECT project_id, poll_lane FROM served_projects
      WHERE pg_try_advisory_xact_lock(hashtextextended('gateway_provider_poll_turn:' || project_id, 0))
      ORDER BY last_position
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
    FROM leased p JOIN gateway_requests r ON r.id = p.request_id ORDER BY p.position;
END
$$;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (238, 237);
