-- Chat and connector batches use independent fairness turns and locks. Both
-- take the submission-control barrier shared. Mixed and older workers use
-- it exclusively, so rollout and dispatch-control writes keep their order.
ALTER TABLE public.gateway_queue_turns
    DROP CONSTRAINT gateway_queue_turns_lane_check,
    ADD CONSTRAINT gateway_queue_turns_lane_check CHECK (
        lane IN ('provider_submit', 'provider_chat_submit', 'provider_poll', 'mock_submit')
    );

CREATE OR REPLACE FUNCTION public.gateway_start_provider_claims(
    p_requests text[], p_recovery_bindings text[], p_chat_bindings text[], p_limit bigint
) RETURNS TABLE (
    claim_request_id text,
    claim_adapter text,
    claim_binding_digest text,
    claim_upstream_model text,
    claim_account_id text,
    claim_project_id text,
    claim_client_ref text,
    claim_provider text,
    claim_actor_id text,
    claim_model text,
    claim_admitting_key_id text,
    claim_offer_id text,
    claim_service_tier text,
    claim_reasoning_effort text,
    claim_reasoning_max_tokens text,
    claim_chat_workload jsonb,
    claim_effective_cost_max_estimate_usd_nanos bigint,
    claim_zero_rated boolean,
    claim_auto_code_max_estimate_usd_nanos bigint,
    claim_auto_code_coding_benchmark jsonb,
    claim_provider_batch_max_estimate_usd_nanos bigint,
    claim_data_requirements jsonb,
    claim_trace_id text,
    claim_admission_span_id text,
    claim_request_payload bytea,
    claim_lease timestamptz,
    claim_fallback_requested boolean,
    claim_credential_version integer,
    claim_claim_position bigint
) LANGUAGE sql VOLATILE ROWS 3
SET search_path = pg_catalog, public, pg_temp AS $$
    WITH ranked_chat AS (
      SELECT r.id, p.binding_digest, r.dispatch_after, r.sid, coalesce(q.turn, prior.turn, 0) AS turn,
             CASE WHEN p_limit = 1 THEN 1 ELSE
               row_number() OVER (PARTITION BY r.project_id ORDER BY r.dispatch_after, r.sid)
             END AS project_position
      FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id
      LEFT JOIN gateway_queue_turns q ON q.project_id = r.project_id AND q.lane = 'provider_chat_submit'
      LEFT JOIN gateway_queue_turns prior ON prior.project_id = r.project_id AND prior.lane = 'provider_submit'
          AND q.turn IS NULL
      WHERE cardinality(p_requests) = 0 AND current_setting('tokencraft.queue_claim_lane', true) = 'provider_submit'
        AND r.adapter = 'openai_compatible_chat' AND p.binding_digest = ANY(p_chat_bindings)
        AND r.dispatched_at IS NULL AND r.canceled_at IS NULL AND r.failed_at IS NULL
        AND r.dispatch_after <= statement_timestamp()
        AND r.dispatch_after > statement_timestamp() - interval '15 minutes'
        AND r.created_at > statement_timestamp() - interval '15 minutes'
        AND p.request_payload IS NOT NULL
        AND NOT EXISTS (
          SELECT 1 FROM gateway_dispatch_controls control WHERE control.account_id = r.account_id
            AND (control.pause_all OR r.provider = ANY(control.paused_providers))
        )
        AND NOT EXISTS (
          SELECT 1 FROM gateway_dispatch_offer_holds h WHERE h.account_id = r.account_id
            AND h.offer_id = coalesce(p.route_retries->-1->'decision'->>'next_offer_id', r.offer_id)
            AND (h.project_id IS NULL OR h.project_id = r.project_id)
            AND h.resume_at > statement_timestamp()
        )
    ), ready_chat AS MATERIALIZED (
      SELECT ranked.id, ranked.project_position, ranked.turn, ranked.dispatch_after, ranked.sid
      FROM ranked_chat ranked JOIN gateway_requests r ON r.id = ranked.id
      JOIN gateway_provider_runs p ON p.request_id = ranked.id
      WHERE r.dispatched_at IS NULL AND r.canceled_at IS NULL AND r.failed_at IS NULL
        AND r.adapter = 'openai_compatible_chat' AND r.dispatch_after = ranked.dispatch_after
        AND p.binding_digest = ranked.binding_digest AND p.request_payload IS NOT NULL
      ORDER BY ranked.project_position, ranked.turn, ranked.dispatch_after, ranked.sid
      LIMIT p_limit FOR UPDATE OF r, p SKIP LOCKED
    ), selected AS (
      SELECT id, position FROM unnest(p_requests) WITH ORDINALITY AS candidates(id, position)
      UNION ALL
      SELECT id, row_number() OVER (ORDER BY project_position, turn, dispatch_after, sid) FROM ready_chat
    ), started AS (
      UPDATE gateway_requests r SET dispatched_at = statement_timestamp(),
                                     guarded_dispatch_at = statement_timestamp(),
                                     chat_submission_pending = (r.adapter = 'openai_compatible_chat')
      FROM selected JOIN gateway_provider_runs p ON p.request_id = selected.id
      WHERE r.id = selected.id AND p.request_payload IS NOT NULL
        AND current_setting('tokencraft.queue_claim_lane', true) = 'provider_submit'
        AND NOT EXISTS (
          SELECT 1 FROM gateway_dispatch_offer_holds h WHERE h.account_id = r.account_id
            AND h.offer_id = coalesce(p.route_retries->-1->'decision'->>'next_offer_id', r.offer_id)
            AND (h.project_id IS NULL OR h.project_id = r.project_id)
            AND h.resume_at > statement_timestamp()
        )
        AND (r.adapter <> 'connector_queue' OR NOT EXISTS (
          SELECT 1 FROM gateway_queue_cooldowns c
          WHERE c.account_id = r.account_id AND c.project_id = r.project_id
            AND c.binding_digest = p.binding_digest AND c.upstream_model = p.upstream_model
            AND c.available_after > statement_timestamp()
        ))
      RETURNING r.id, r.account_id, r.project_id, r.client_ref, r.provider, r.adapter, r.provider_credential_version,
                selected.position,
                r.trace_id, r.admission_span_id, r.offer_id, r.actor_id, r.admitting_key_id, r.model,
                r.quote #>> '{input,service_tier}' AS service_tier,
                r.quote #>> '{input,reasoning_effort}' AS reasoning_effort,
                r.quote #>> '{input,reasoning_max_tokens}' AS reasoning_max_tokens,
                CASE WHEN r.adapter = 'openai_compatible_chat' THEN r.quote #> '{input,workload}' END AS chat_workload,
                CASE WHEN r.quote #>> '{provider_routing,sort}' = 'effective_cost'
                    THEN r.estimated_usd_nanos END AS effective_cost_max_estimate_usd_nanos,
                coalesce(r.quote #>> '{input,model}' = 'zero-rated', false) AS zero_rated,
                CASE WHEN r.quote #>> '{input,model}' = 'auto-code'
                    THEN r.estimated_usd_nanos END AS auto_code_max_estimate_usd_nanos,
                r.quote #> '{input,coding_benchmark}' AS auto_code_coding_benchmark,
                CASE WHEN r.quote #>> '{input,workload,operation}' = 'chat_batch'
                    THEN r.estimated_usd_nanos END AS provider_batch_max_estimate_usd_nanos,
                coalesce(r.quote #> '{input,fallback_offer_ids}' <> '[]'::jsonb, false) AS fallback_requested,
                r.quote #> '{routing,data_requirements}' AS data_requirements
    ), served AS (
      INSERT INTO gateway_queue_turns (project_id, lane)
      SELECT project_id, CASE WHEN adapter = 'openai_compatible_chat'
          THEN 'provider_chat_submit' ELSE 'provider_submit' END AS lane
      FROM started GROUP BY project_id, lane ORDER BY max(position)
      ON CONFLICT (project_id, lane) DO UPDATE SET turn = excluded.turn
    )
    UPDATE gateway_provider_runs p SET lease_until = clock_timestamp() + interval '40 seconds',
        connector_recovery_enabled = started.adapter = 'connector_queue'
            AND p.binding_digest = ANY(p_recovery_bindings)
    FROM started WHERE p.request_id = started.id
    RETURNING p.request_id, started.adapter, p.binding_digest, p.upstream_model,
              started.account_id, started.project_id,
              started.client_ref,
              started.provider,
              started.actor_id, started.model,
              started.admitting_key_id,
              coalesce(p.route_retries->-1->'decision'->>'next_offer_id', started.offer_id),
              started.service_tier,
              started.reasoning_effort,
              started.reasoning_max_tokens,
              started.chat_workload,
              started.effective_cost_max_estimate_usd_nanos,
              started.zero_rated,
              started.auto_code_max_estimate_usd_nanos,
              started.auto_code_coding_benchmark,
              started.provider_batch_max_estimate_usd_nanos,
              started.data_requirements,
              started.trace_id, started.admission_span_id,
              p.request_payload, p.lease_until,
              started.fallback_requested,
              started.provider_credential_version,
              started.position
$$;

-- The candidate selection probes connector cooldown scopes without waiting.
-- Applying the lease in a separate statement takes a fresh snapshot after
-- acquiring those scope locks, including any cooldown committed meanwhile.
CREATE OR REPLACE FUNCTION public.gateway_claim_provider_batch(
    p_chat_bindings text[], p_connector_bindings text[], p_recovery_bindings text[], p_limit bigint
) RETURNS TABLE (
    claim_request_id text,
    claim_adapter text,
    claim_binding_digest text,
    claim_upstream_model text,
    claim_account_id text,
    claim_project_id text,
    claim_client_ref text,
    claim_provider text,
    claim_actor_id text,
    claim_model text,
    claim_admitting_key_id text,
    claim_offer_id text,
    claim_service_tier text,
    claim_reasoning_effort text,
    claim_reasoning_max_tokens text,
    claim_chat_workload jsonb,
    claim_effective_cost_max_estimate_usd_nanos bigint,
    claim_zero_rated boolean,
    claim_auto_code_max_estimate_usd_nanos bigint,
    claim_auto_code_coding_benchmark jsonb,
    claim_provider_batch_max_estimate_usd_nanos bigint,
    claim_data_requirements jsonb,
    claim_trace_id text,
    claim_admission_span_id text,
    claim_request_payload bytea,
    claim_lease timestamptz,
    claim_fallback_requested boolean,
    claim_credential_version integer,
    claim_claim_position bigint
) LANGUAGE plpgsql VOLATILE ROWS 3
SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    deferred_scopes bigint[] := ARRAY[]::bigint[];
    selected_scopes bigint[];
    selected_requests text[];
BEGIN
    IF current_setting('tokencraft.queue_claim_lane', true) IS DISTINCT FROM 'provider_submit' THEN
        RETURN;
    END IF;

    IF cardinality(p_connector_bindings) = 0 THEN
        RETURN QUERY SELECT * FROM public.gateway_start_provider_claims(
            ARRAY[]::text[], p_recovery_bindings, p_chat_bindings, p_limit
        );
        RETURN;
    END IF;

    LOOP
        WITH ranked AS (
          SELECT r.id, p.binding_digest, scope.lock_key, r.adapter, r.dispatch_after, r.sid,
                 coalesce(q.turn, prior.turn, 0) AS turn,
                 CASE WHEN p_limit = 1 THEN 1 ELSE
                   row_number() OVER (PARTITION BY r.project_id ORDER BY r.dispatch_after, r.sid)
                 END AS project_position
          FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id
          LEFT JOIN gateway_queue_turns q ON q.project_id = r.project_id AND q.lane =
              CASE WHEN r.adapter = 'openai_compatible_chat' THEN 'provider_chat_submit' ELSE 'provider_submit' END
          LEFT JOIN gateway_queue_turns prior ON prior.project_id = r.project_id AND prior.lane = 'provider_submit'
              AND r.adapter = 'openai_compatible_chat' AND q.turn IS NULL
          CROSS JOIN LATERAL (
              SELECT CASE WHEN r.adapter = 'connector_queue' THEN
                  hashtextextended('gateway_queue_cooldown:' || jsonb_build_array(
                      r.account_id, r.project_id, p.binding_digest, p.upstream_model
                  )::text, 0)
              END AS lock_key
          ) scope
          WHERE current_setting('tokencraft.queue_claim_lane', true) = 'provider_submit'
            AND ((r.adapter = 'openai_compatible_chat' AND p.binding_digest = ANY(p_chat_bindings))
              OR (r.adapter = 'connector_queue' AND p.binding_digest = ANY(p_connector_bindings)))
            AND r.dispatched_at IS NULL AND r.canceled_at IS NULL AND r.failed_at IS NULL
            AND r.dispatch_after <= statement_timestamp()
            AND r.dispatch_after > statement_timestamp() - interval '15 minutes'
            AND r.created_at > statement_timestamp() - interval '15 minutes'
            AND p.request_payload IS NOT NULL
            AND (cardinality(deferred_scopes) = 0 OR scope.lock_key IS NULL OR scope.lock_key <> ALL(deferred_scopes))
            AND NOT EXISTS (
              SELECT 1 FROM gateway_dispatch_controls control WHERE control.account_id = r.account_id
                AND (control.pause_all OR r.provider = ANY(control.paused_providers))
            )
            AND NOT EXISTS (
              SELECT 1 FROM gateway_dispatch_offer_holds h WHERE h.account_id = r.account_id
                AND h.offer_id = coalesce(p.route_retries->-1->'decision'->>'next_offer_id', r.offer_id)
                AND (h.project_id IS NULL OR h.project_id = r.project_id)
                AND h.resume_at > statement_timestamp()
            )
            AND (r.adapter <> 'connector_queue' OR NOT EXISTS (
              SELECT 1 FROM gateway_queue_cooldowns c
              WHERE c.account_id = r.account_id AND c.project_id = r.project_id
                AND c.binding_digest = p.binding_digest AND c.upstream_model = p.upstream_model
                AND c.available_after > statement_timestamp()
            ))
        ), ready AS MATERIALIZED (
          SELECT ranked.id, ranked.lock_key, ranked.project_position, ranked.turn, ranked.dispatch_after, ranked.sid
          FROM ranked JOIN gateway_requests r ON r.id = ranked.id
          JOIN gateway_provider_runs p ON p.request_id = ranked.id
          WHERE r.dispatched_at IS NULL AND r.canceled_at IS NULL AND r.failed_at IS NULL
            AND r.dispatch_after = ranked.dispatch_after AND r.adapter = ranked.adapter
            AND p.binding_digest = ranked.binding_digest AND p.request_payload IS NOT NULL
          ORDER BY ranked.project_position, ranked.turn, ranked.dispatch_after, ranked.sid
          LIMIT p_limit FOR UPDATE OF r, p SKIP LOCKED
        ),
        checked AS MATERIALIZED (
            SELECT id, lock_key, project_position, turn, dispatch_after, sid,
                   CASE WHEN lock_key IS NULL THEN true ELSE pg_try_advisory_xact_lock_shared(lock_key)
                   END AS unblocked
            FROM ready
        )
        SELECT coalesce(array_agg(id ORDER BY project_position, turn, dispatch_after, sid)
                            FILTER (WHERE unblocked), ARRAY[]::text[]),
               coalesce(array_agg(lock_key) FILTER (WHERE lock_key IS NOT NULL), ARRAY[]::bigint[])
        INTO selected_requests, selected_scopes
        FROM checked;

        IF cardinality(selected_requests) > 0 THEN
            RETURN QUERY SELECT * FROM public.gateway_start_provider_claims(
                selected_requests, p_recovery_bindings, p_chat_bindings, p_limit
            );
            IF FOUND THEN
                RETURN;
            END IF;
        END IF;

        IF cardinality(selected_scopes) = 0 THEN
            RETURN;
        END IF;
        deferred_scopes := deferred_scopes || selected_scopes;
    END LOOP;
END
$$;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (231, 230);
