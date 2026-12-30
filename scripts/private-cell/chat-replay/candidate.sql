-- Experiment only. The runner binds the same arrays and limit as the baseline.
-- Read at most one eligible batch per project before applying the global rank.
WITH RECURSIVE pending AS NOT MATERIALIZED (
    SELECT r.* FROM gateway_requests r
    WHERE cardinality(p_requests) = 0
      AND current_setting('tokencraft.queue_claim_lane', true) = 'provider_submit'
      AND r.adapter = 'openai_compatible_chat'
      AND r.dispatched_at IS NULL AND r.canceled_at IS NULL AND r.failed_at IS NULL
      AND r.dispatch_after <= statement_timestamp()
      AND r.dispatch_after > statement_timestamp() - interval '15 minutes'
      AND r.created_at > statement_timestamp() - interval '15 minutes'
), projects AS (
    (SELECT project_id FROM pending ORDER BY project_id, dispatch_after, sid LIMIT 1)
    UNION ALL
    SELECT next_project.project_id
    FROM projects h CROSS JOIN LATERAL (
        SELECT project_id FROM pending r WHERE r.project_id > h.project_id
        ORDER BY r.project_id, r.dispatch_after, r.sid LIMIT 1
    ) next_project
), prefix AS MATERIALIZED (
    SELECT head.* FROM projects h CROSS JOIN LATERAL (
        -- Preserve index order while checking eligibility. Pauses, offer holds
        -- and missing payloads must not consume a slot in the prefix.
        SELECT ordered.id, ordered.project_id, eligible.binding_digest, ordered.dispatch_after, ordered.sid
        FROM (
            SELECT r.* FROM pending r WHERE r.project_id = h.project_id
            ORDER BY r.dispatch_after, r.sid OFFSET 0
        ) ordered
        CROSS JOIN LATERAL (
            SELECT p.binding_digest FROM gateway_provider_runs p
            WHERE p.request_id = ordered.id
            AND p.binding_digest = ANY(p_chat_bindings) AND p.request_payload IS NOT NULL
            AND NOT EXISTS (
                SELECT 1 FROM gateway_dispatch_controls c WHERE c.account_id = ordered.account_id
                  AND (c.pause_all OR ordered.provider = ANY(c.paused_providers))
            )
            AND NOT EXISTS (
                SELECT 1 FROM gateway_dispatch_offer_holds h WHERE h.account_id = ordered.account_id
                  AND h.offer_id = coalesce(p.route_retries->-1->'decision'->>'next_offer_id', ordered.offer_id)
                  AND (h.project_id IS NULL OR h.project_id = ordered.project_id)
                  AND h.resume_at > statement_timestamp()
            )
            OFFSET 0
        ) eligible
        ORDER BY ordered.dispatch_after, ordered.sid LIMIT p_limit
    ) head
), targets AS MATERIALIZED (
    SELECT r.id, r.binding_digest, r.dispatch_after, r.sid, coalesce(q.turn, prior.turn, 0) AS turn,
           CASE WHEN p_limit = 1 THEN 1 ELSE
             row_number() OVER (PARTITION BY r.project_id ORDER BY r.dispatch_after, r.sid)
           END AS project_position
    FROM prefix r
    LEFT JOIN gateway_queue_turns q ON q.project_id = r.project_id AND q.lane = 'provider_chat_submit'
    LEFT JOIN gateway_queue_turns prior ON prior.project_id = r.project_id AND prior.lane = 'provider_submit'
        AND q.turn IS NULL
    ORDER BY project_position, turn, r.dispatch_after, r.sid
    -- Leave room for three other workers holding one batch each.
    -- The lateral row lock must run before the actual batch limit.
    LIMIT CASE WHEN p_limit = 1 THEN 1 ELSE 4 * p_limit END
), locked AS MATERIALIZED (
    SELECT t.* FROM targets t
    CROSS JOIN LATERAL (
        SELECT r.id FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id
        WHERE r.id = t.id AND r.dispatched_at IS NULL AND r.canceled_at IS NULL AND r.failed_at IS NULL
          AND r.adapter = 'openai_compatible_chat' AND r.dispatch_after = t.dispatch_after
          AND p.binding_digest = t.binding_digest AND p.request_payload IS NOT NULL
        LIMIT 1 FOR UPDATE OF r, p SKIP LOCKED
    ) matched
    ORDER BY t.project_position, t.turn, t.dispatch_after, t.sid
    LIMIT p_limit
), decision AS MATERIALIZED (
    -- For multi-job batches, every job outside a project prefix has a
    -- strictly higher project_position. Once the ordered locks fill the
    -- batch, a skipped row cannot promote an unseen job ahead of them.
    -- Single-job claims have no position tiebreak. Retain the old fallback.
    SELECT count(*) < p_limit AND count(*) < (SELECT count(*) FROM targets) AS retry
    FROM locked
), fallback AS MATERIALIZED (
    SELECT * FROM ( /* baseline */ ) full_scan WHERE (SELECT retry FROM decision)
)
SELECT id, project_position, turn, dispatch_after, sid
FROM locked WHERE NOT (SELECT retry FROM decision)
UNION ALL
SELECT id, project_position, turn, dispatch_after, sid FROM fallback
