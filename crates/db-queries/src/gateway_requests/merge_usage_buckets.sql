    WITH parts AS MATERIALIZED (
        SELECT row->>'group_key' AS group_key, (row->>'is_total')::boolean AS is_total, row AS metrics
        FROM jsonb_array_elements($1::jsonb) AS source(report)
        CROSS JOIN LATERAL jsonb_array_elements(source.report) AS output(row)
    ), totals AS (
        SELECT group_key, is_total,
        sum((metrics->>'requests')::bigint)::bigint AS requests,
        sum((metrics->>'succeeded')::bigint)::bigint AS succeeded,
        sum((metrics->>'canceled')::bigint)::bigint AS canceled,
        sum((metrics->>'failed')::bigint)::bigint AS failed,
        sum((metrics->>'awaiting_reconciliation')::bigint)::bigint AS awaiting_reconciliation,
        sum((metrics->>'in_progress')::bigint)::bigint AS in_progress,
        sum((metrics->>'provider_requests')::bigint)::bigint AS provider_requests,
        sum((metrics->>'completed_outputs')::bigint)::bigint AS completed_outputs,
        sum((metrics->>'provider_reports_missing_cost')::bigint)::bigint AS provider_reports_missing_cost,
        sum((metrics->>'supplier_settled_requests')::bigint)::bigint AS supplier_settled_requests,
        sum((metrics->>'provider_input_tokens')::bigint)::bigint AS provider_input_tokens,
        sum((metrics->>'provider_output_tokens')::bigint)::bigint AS provider_output_tokens,
        sum((metrics->>'provider_reasoning_tokens')::bigint)::bigint AS provider_reasoning_tokens,
        sum((metrics->>'cached_input_tokens')::bigint)::bigint AS cached_input_tokens,
        sum((metrics->>'cache_write_input_tokens')::bigint)::bigint AS cache_write_input_tokens,
        sum((metrics->>'prompt_cache_requests')::bigint)::bigint AS prompt_cache_requests,
        sum((metrics->>'estimated_usd_nanos')::numeric)::text AS estimated_usd_nanos,
        sum((metrics->>'in_progress_estimated_usd_nanos')::numeric)::text AS in_progress_estimated_usd_nanos,
        sum((metrics->>'mock_reported_usd_nanos')::numeric)::text AS mock_reported_usd_nanos,
        sum((metrics->>'provider_reported_usd_nanos')::numeric)::text AS provider_reported_usd_nanos,
        sum((metrics->>'supplier_settled_usd_nanos')::numeric)::text AS supplier_settled_usd_nanos,
        sum((metrics->>'latency_sum_ms')::numeric)::text AS latency_sum_ms
        FROM parts GROUP BY group_key, is_total
    ), charges_by_unit AS (
        SELECT group_key, is_total, charge->>'provider' AS provider, charge->>'unit' AS unit,
            sum((charge->>'quantity')::numeric)::text AS quantity,
            sum((charge->>'observations')::bigint)::bigint AS observations
        FROM parts
        CROSS JOIN LATERAL jsonb_array_elements(metrics->'provider_charges') AS events(charge)
        GROUP BY group_key, is_total, 3, 4
    ), charges AS (
        SELECT group_key, is_total,
            jsonb_agg(jsonb_build_object('provider', provider, 'unit', unit,
                         'quantity', quantity, 'observations', observations) ORDER BY provider, unit) AS metrics
        FROM charges_by_unit GROUP BY group_key, is_total
    ), page AS (
        SELECT totals.*, jsonb_build_object(
            'secondary_group_key', NULL, 'secondary_key_label', NULL, 'key_label', NULL, 'funding', NULL,
            'observed_at', transaction_timestamp(),
            'avg_success_latency_ms', round(latency_sum_ms::numeric / nullif(succeeded, 0))::bigint,
            'provider_charges', coalesce(charges.metrics, '[]'::jsonb)
        ) AS additional
        FROM totals LEFT JOIN charges ON charges.group_key IS NOT DISTINCT FROM totals.group_key
            AND charges.is_total = totals.is_total
        ORDER BY totals.is_total DESC, totals.group_key COLLATE "C" NULLS FIRST
        LIMIT $2::bigint
    )
    SELECT jsonb_agg((to_jsonb(page) - 'additional') || additional ORDER BY is_total DESC, group_key COLLATE "C" NULLS FIRST)
        AS "report!: sqlx::types::Json<Vec<UsageRow>>"
    FROM page
