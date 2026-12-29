-- Keep receipt, result, and usage transitions ordered inside the caller's
-- transaction. Inline completions need one exchange after BEGIN. Artifact
-- and classification writers can record usage after their dependent writes.
CREATE FUNCTION public.gateway_record_provider_completion_usage(
    p_account text, p_request text, p_adapter text, p_usage jsonb
) RETURNS void LANGUAGE sql VOLATILE
SET search_path = pg_catalog, public, pg_temp AS $$
    INSERT INTO public.gateway_usage_observations (
        account_id, request_id, attempt_number, source, amount_usd_nanos, output_count, reported_at,
        input_tokens, output_tokens, cached_input_tokens, cache_write_input_tokens, reasoning_tokens,
        input_image_tokens, input_text_tokens
    )
    SELECT p_account, p_request, 1, CASE
        WHEN p_adapter = 'openai_compatible_chat' AND usage.partial THEN 'local_chat_stream_partial'
        WHEN p_adapter = 'openai_compatible_chat' THEN 'local_chat_report'
        WHEN p_adapter = 'fal_queue' THEN 'fal_result'
        WHEN p_adapter = 'kinovi_queue' THEN 'kinovi_result'
        WHEN p_adapter = 'connector_queue' THEN 'connector_result'
        WHEN usage.partial THEN 'openrouter_stream_partial'
        ELSE 'openrouter_report' END,
        usage.amount_usd_nanos, usage.output_count, clock_timestamp(), usage.input_tokens, usage.output_tokens,
        usage.cached_input_tokens, usage.cache_write_input_tokens, usage.reasoning_tokens,
        usage.input_image_tokens, usage.input_text_tokens
    FROM jsonb_to_record(p_usage) AS usage (
        partial boolean, amount_usd_nanos bigint, output_count smallint, input_tokens integer, output_tokens integer,
        cached_input_tokens integer, cache_write_input_tokens integer, reasoning_tokens integer,
        input_image_tokens integer, input_text_tokens integer
    )
$$;

CREATE FUNCTION public.gateway_finish_provider_state(
    p_request text, p_lease timestamptz, p_state text, p_failure text, p_output bytea, p_has_media boolean,
    p_handle text, p_model text, p_provider text, p_finish_reason text,
    p_response_healing text, p_tool_quality text, p_inline_usage jsonb
) RETURNS TABLE (receipt_account text, receipt_adapter text, artifact_expiry timestamptz)
LANGUAGE plpgsql VOLATILE ROWS 1
SET search_path = pg_catalog, public, pg_temp AS $$
DECLARE
    finished_account text;
    finished_adapter text;
    previous_session text;
    expires timestamptz;
BEGIN
    UPDATE gateway_requests r SET
       chat_submission_pending = false,
       succeeded_at = CASE WHEN p_state::text = 'succeeded' THEN clock_timestamp() END,
       failed_at = CASE WHEN p_state = 'failed' THEN clock_timestamp() END,
       uncertain_at = CASE WHEN p_state = 'uncertain' THEN coalesce(r.uncertain_at, clock_timestamp()) END,
       budget_reserved_usd_nanos = CASE
           WHEN coalesce(r.quote #> '{input,fallback_offer_ids}' <> '[]'::jsonb, false)
               THEN r.estimated_usd_nanos ELSE r.budget_reserved_usd_nanos END
    FROM gateway_provider_runs p
    WHERE r.id = p_request AND p.request_id = r.id AND p.lease_until = p_lease
      AND p.lease_until > clock_timestamp()
      AND (p.poll_deadline IS NULL OR p.poll_deadline > clock_timestamp())
      AND num_nonnulls(r.succeeded_at, r.failed_at, r.canceled_at) = 0
      AND (r.uncertain_at IS NULL OR (p.recheck_requested_at IS NOT NULL AND p.poll_deadline IS NOT NULL))
    RETURNING r.account_id, r.adapter, p.chat_session_digest INTO finished_account, finished_adapter, previous_session;
    IF NOT FOUND THEN
        RETURN;
    END IF;

    IF p_output IS NOT NULL AND previous_session IS NOT NULL THEN
        INSERT INTO gateway_chat_session_routes AS current
           (account_id, project_id, client_ref, credential_id, session_digest, offer_id,
            provider, binding_digest, upstream_model, succeeded_at, expires_at, successful_request_id)
        SELECT r.account_id, r.project_id, r.client_ref, r.admitting_key_id, p.chat_session_digest,
               coalesce(p.route_retries->-1->'decision'->>'next_offer_id', r.offer_id),
               r.provider, p.binding_digest, p.upstream_model, r.succeeded_at,
               r.succeeded_at + interval '1 hour', r.id
        FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id
        WHERE r.id = p_request AND r.adapter = 'openai_compatible_chat' AND r.succeeded_at IS NOT NULL
          AND r.admitting_key_id IS NOT NULL AND p.chat_session_digest IS NOT NULL
        ON CONFLICT (account_id, project_id, session_digest) DO UPDATE SET
            offer_id = excluded.offer_id, provider = excluded.provider, binding_digest = excluded.binding_digest,
            upstream_model = excluded.upstream_model, succeeded_at = excluded.succeeded_at, expires_at = excluded.expires_at,
            successful_request_id = excluded.successful_request_id
        WHERE current.succeeded_at < excluded.succeeded_at;
    END IF;

    UPDATE gateway_provider_runs SET request_payload = NULL, lease_until = NULL, error_code = p_failure,
      chat_session_digest = NULL,
      response_payload = p_output, result_expires_at = CASE
        WHEN p_output::bytea IS NOT NULL THEN coalesce(
          (SELECT archive_at FROM gateway_content_history WHERE request_id = p_request),
          clock_timestamp() + CASE WHEN p_has_media THEN interval '24 hours' ELSE interval '1 hour' END) END,
      upstream_handle = coalesce(p_handle::text, upstream_handle), reported_model = p_model,
      reported_provider = p_provider, finish_reason = p_finish_reason, response_healing = p_response_healing, poll_after = NULL, poll_deadline = NULL,
      tool_quality_outcome = CASE WHEN tool_quality_cohort IS NOT NULL THEN coalesce(tool_quality_outcome, p_tool_quality::text) END,
      poll_retry_after = NULL,
      queue_state = CASE WHEN accepted_at IS NOT NULL AND p_state::text IN ('succeeded', 'failed')
          THEN 'completed' ELSE queue_state END
    WHERE request_id = p_request RETURNING coalesce(
      (SELECT expires_at FROM gateway_content_history WHERE request_id = p_request),
      result_expires_at) INTO STRICT expires;

    IF p_inline_usage IS NOT NULL THEN
        PERFORM public.gateway_record_provider_completion_usage(
            finished_account, p_request, finished_adapter, p_inline_usage
        );
    END IF;
    RETURN QUERY SELECT finished_account, finished_adapter, expires;
END
$$;

INSERT INTO public.gateway_schema_compatibility (migration_version, oldest_gateway_schema)
VALUES (219, 217);
