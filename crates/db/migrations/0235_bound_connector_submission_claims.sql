-- Seek the earliest eligible jobs within each active connector project.
-- A partial index keeps the probe independent of completed receipt history.
CREATE INDEX gateway_connector_pending_project_idx
    ON public.gateway_requests (project_id, dispatch_after, sid)
    WHERE adapter = 'connector_queue' AND dispatched_at IS NULL
       AND canceled_at IS NULL AND failed_at IS NULL;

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
    use_project_prefix boolean := coalesce(p_limit BETWEEN 2 AND 12 AND cardinality(p_chat_bindings) = 0, false);
    needs_full_scan boolean;
    caller_plan_cache_mode text;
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
        IF use_project_prefix THEN
            -- The ordered per-project probe uses the same index path for every
            -- bounded batch. Reuse that plan and restore the caller's policy.
            caller_plan_cache_mode := current_setting('plan_cache_mode');
            PERFORM set_config('plan_cache_mode', 'force_generic_plan', true);
            WITH RECURSIVE pending AS NOT MATERIALIZED (
              SELECT r.id, r.project_id, r.account_id, r.adapter, r.provider, r.offer_id, r.dispatch_after, r.sid
              FROM gateway_requests r
              WHERE r.dispatched_at IS NULL AND r.canceled_at IS NULL AND r.failed_at IS NULL
                AND r.dispatch_after <= statement_timestamp()
                AND r.dispatch_after > statement_timestamp() - interval '15 minutes'
                AND r.created_at > statement_timestamp() - interval '15 minutes'
            ), project_heads AS (
              (SELECT r.project_id FROM pending r
               WHERE r.adapter = 'connector_queue'
               ORDER BY r.project_id, r.dispatch_after, r.sid LIMIT 1)
              UNION ALL
              SELECT next_project.project_id
              FROM project_heads head
              CROSS JOIN LATERAL (
                SELECT r.project_id FROM pending r
                WHERE r.adapter = 'connector_queue' AND r.project_id > head.project_id
                ORDER BY r.project_id, r.dispatch_after, r.sid LIMIT 1
              ) next_project
            ), eligible AS NOT MATERIALIZED (
              SELECT r.id, r.project_id, p.binding_digest, scope.lock_key, r.adapter, r.dispatch_after, r.sid,
                     coalesce(q.turn, prior.turn, 0) AS turn
              FROM pending r JOIN gateway_provider_runs p ON p.request_id = r.id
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
            ), prefix AS MATERIALIZED (
          -- Preserve index order through the per-row eligibility probe.
          -- The outer limit stops probing once the project has enough candidates.
              SELECT e.*, row_number() OVER (PARTITION BY e.project_id ORDER BY e.dispatch_after, e.sid) AS project_position
              FROM project_heads head
              CROSS JOIN LATERAL (
                SELECT e.*
                FROM (
                  SELECT r.id, r.dispatch_after, r.sid FROM pending r
                  WHERE r.project_id = head.project_id AND r.adapter = 'connector_queue'
                  ORDER BY r.dispatch_after, r.sid OFFSET 0
                ) ordered
                CROSS JOIN LATERAL (
                  SELECT * FROM eligible e WHERE e.id = ordered.id OFFSET 0
                ) e
                ORDER BY ordered.dispatch_after, ordered.sid LIMIT p_limit
              ) e
            ), ranked AS (
              SELECT * FROM prefix
            ), ready AS MATERIALIZED (
              SELECT ranked.id, ranked.lock_key, ranked.project_position, ranked.turn, ranked.dispatch_after, ranked.sid
              FROM (
                  SELECT * FROM ranked ORDER BY project_position, turn, dispatch_after, sid
              ) ranked
              CROSS JOIN LATERAL (
                  SELECT r.id FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id
                  WHERE r.id = ranked.id AND r.dispatched_at IS NULL AND r.canceled_at IS NULL
                    AND r.failed_at IS NULL AND r.dispatch_after = ranked.dispatch_after
                    AND r.adapter = ranked.adapter AND p.binding_digest = ranked.binding_digest
                    AND p.request_payload IS NOT NULL
                  FOR UPDATE OF r, p SKIP LOCKED
              ) locked
              ORDER BY ranked.project_position, ranked.turn, ranked.dispatch_after, ranked.sid
              LIMIT p_limit
            ),
            prefix_shortfall AS MATERIALIZED (
                SELECT use_project_prefix AND (SELECT count(*) FROM ready) < p_limit
                    AND EXISTS (SELECT 1 FROM prefix WHERE project_position = p_limit) AS needs_full_scan
            ),
            checked AS MATERIALIZED (
                SELECT id, lock_key, project_position, turn, dispatch_after, sid,
                       CASE WHEN lock_key IS NULL THEN true ELSE pg_try_advisory_xact_lock_shared(lock_key)
                       END AS unblocked
                FROM ready WHERE NOT (SELECT prefix_shortfall.needs_full_scan FROM prefix_shortfall)
            )
            SELECT coalesce(array_agg(id ORDER BY project_position, turn, dispatch_after, sid)
                                FILTER (WHERE unblocked), ARRAY[]::text[]),
                   coalesce(array_agg(lock_key) FILTER (WHERE lock_key IS NOT NULL), ARRAY[]::bigint[]),
                   (SELECT prefix_shortfall.needs_full_scan FROM prefix_shortfall)
            INTO selected_requests, selected_scopes, needs_full_scan
            FROM checked;
            PERFORM set_config('plan_cache_mode', caller_plan_cache_mode, true);
        ELSE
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
        END IF;

        -- The first p_limit eligible rows per project contain every row
        -- through round p_limit. Search later rounds only if locks made
        -- that prefix too short to fill the batch.
        IF use_project_prefix AND needs_full_scan THEN
            use_project_prefix := false;
            CONTINUE;
        END IF;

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
VALUES (235, 234);
