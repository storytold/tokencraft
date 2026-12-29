use chrono::{DateTime, Utc};
use sqlx::PgExecutor;

use super::RequestScope;

const CREDENTIAL_WINDOWS: &str = "credential_windows";

pub struct UsageFilter<'a> {
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    pub provider: Option<&'a str>,
    pub model: Option<&'a str>,
    pub alternate_model: Option<&'a str>,
    pub app_ref: Option<&'a str>,
    pub api_key_ref: Option<&'a str>,
    pub credential_id: Option<&'a str>,
    pub group_by: &'a str,
    pub secondary_group_by: Option<&'a str>,
    pub after: Option<(Option<&'a str>, Option<&'a str>)>,
    pub classification: Option<UsageClassification<'a>>,
}

#[derive(Clone, Copy)]
pub struct UsageClassification<'a> {
    pub classifier: &'a str,
    pub revision: i32,
    pub labels: &'a serde_json::Value,
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
pub struct UsageRow {
    pub observed_at: DateTime<Utc>,
    pub group_key: Option<String>,
    pub key_label: Option<String>,
    pub secondary_group_key: Option<String>,
    pub secondary_key_label: Option<String>,
    pub is_total: bool,
    pub requests: i64,
    pub succeeded: i64,
    pub canceled: i64,
    pub failed: i64,
    pub awaiting_reconciliation: i64,
    pub in_progress: i64,
    pub provider_requests: i64,
    pub completed_outputs: i64,
    pub estimated_usd_nanos: String,
    pub in_progress_estimated_usd_nanos: String,
    pub mock_reported_usd_nanos: String,
    pub provider_reported_usd_nanos: Option<String>,
    pub provider_reports_missing_cost: i64,
    pub provider_charges: sqlx::types::Json<Vec<UsageChargeTotal>>,
    pub supplier_settled_usd_nanos: Option<String>,
    pub supplier_settled_requests: i64,
    pub provider_input_tokens: Option<i64>,
    pub provider_output_tokens: Option<i64>,
    pub provider_reasoning_tokens: Option<i64>,
    pub cached_input_tokens: Option<i64>,
    pub cache_write_input_tokens: Option<i64>,
    pub prompt_cache_requests: i64,
    pub avg_success_latency_ms: Option<i64>,
    pub latency_sum_ms: Option<String>,
    pub funding: Option<serde_json::Value>,
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
pub struct UsageChargeTotal {
    pub provider: String,
    pub unit: String,
    pub quantity: String,
    pub observations: i64,
}

/// Compute overlapping UTC windows from one indexed lifetime receipt cohort.
pub async fn report_credential_usage<'e>(
    exec: impl PgExecutor<'e>, scope: RequestScope<'_>, credential_id: &str,
) -> sqlx::Result<Vec<UsageRow>> {
    report_usage(exec, scope, UsageFilter {
        // Credential windows take both bounds from the database statement clock.
        from: DateTime::UNIX_EPOCH,
        to: DateTime::UNIX_EPOCH,
        provider: None,
        model: None,
        alternate_model: None,
        app_ref: None,
        api_key_ref: None,
        credential_id: Some(credential_id),
        group_by: CREDENTIAL_WINDOWS,
        secondary_group_by: None,
        after: None,
        classification: None,
    }, 5).await
}

pub async fn report_usage<'e, E: PgExecutor<'e>>(
    exec: E,
    scope: RequestScope<'_>,
    filter: UsageFilter<'_>,
    limit: i64,
) -> sqlx::Result<Vec<UsageRow>> {
    // Keep client and project credential equality visible to generic prepared plans.
    macro_rules! select_usage {
        ($client_filter:literal, $credential_filter:literal) => {
            sqlx::query_as!(
                UsageRow,
                r#"WITH scoped_requests AS NOT MATERIALIZED (
            SELECT r.id, r.account_id, r.provider, r.model, r.client_ref, r.app_ref, r.actor_id, r.adapter,
                   r.estimated_usd_nanos, r.created_at, r.succeeded_at, r.canceled_at, r.failed_at, r.uncertain_at,
                   CASE WHEN $8::text = 'credential_windows' THEN r.quote #>> '{funding,mode}' END AS funding_mode
            FROM gateway_requests r
            WHERE r.account_id = $1 AND r.project_id = $2
              AND r.created_at >= CASE WHEN $8 = 'credential_windows' THEN '-infinity'::timestamptz ELSE $3::timestamptz END
              AND r.created_at < CASE WHEN $8 = 'credential_windows' THEN statement_timestamp() ELSE $4::timestamptz END
              AND "# + $client_filter + r#"
              AND ($6::text IS NULL OR r.provider = $6)
              AND ($7::text IS NULL OR r.model IN ($7, $12::text))
              AND ($11::text IS NULL OR r.app_ref = $11)
              AND ($13::text IS NULL OR r.actor_id = $13)
              AND "# + $credential_filter + r#"
              AND ($18::text IS NULL OR (r.content_removed_at IS NULL AND EXISTS (
                  SELECT 1 FROM gateway_classifications a
                  JOIN gateway_requests child ON (child.id, child.account_id, child.project_id) =
                      (a.request_id, a.account_id, a.project_id) AND child.client_ref IS NOT DISTINCT FROM r.client_ref
                  JOIN gateway_classification_labels live ON live.request_id = child.id
                  JOIN gateway_content_history source ON source.request_id = r.id
                  WHERE (a.account_id, a.project_id, a.parent_id, a.slug, a.revision) =
                        (r.account_id, r.project_id, r.id, $18, $19::int)
                    AND child.succeeded_at IS NOT NULL AND child.content_removed_at IS NULL
                    AND live.expires_at > statement_timestamp() AND source.expires_at > statement_timestamp()
                    AND source.purge_requested_at IS NULL AND live.labels @> $20::jsonb
              )))
          ), settlement_probe AS MATERIALIZED (
            -- Small ledgers can be read once. A full probe keeps the indexed lookup per request.
            SELECT s.request_id, s.revision, s.amount_usd_nanos
            FROM gateway_supplier_settlements s JOIN scoped_requests r ON r.id = s.request_id
            LIMIT 1024
          ), settlement_probe_full AS MATERIALIZED (
            SELECT count(*) = 1024 AS use_index FROM settlement_probe
          ), latest_settlement AS (
            SELECT DISTINCT ON (s.request_id) s.request_id, s.amount_usd_nanos
            FROM settlement_probe s WHERE NOT (SELECT use_index FROM settlement_probe_full)
            ORDER BY s.request_id, s.revision DESC
          ), grouped_requests AS MATERIALIZED (
            -- Reuse the scoped receipt projection for the independent report totals.
            SELECT r.id, r.provider, r.funding_mode, r.estimated_usd_nanos,
                r.adapter <> 'mock' AS provider_request,
                r.succeeded_at IS NOT NULL AS succeeded,
                r.canceled_at IS NOT NULL AS canceled,
                r.failed_at IS NOT NULL AS failed,
                r.uncertain_at IS NOT NULL AS awaiting_reconciliation,
                num_nonnulls(r.succeeded_at, r.canceled_at, r.failed_at, r.uncertain_at) = 0 AS in_progress,
                extract(epoch FROM r.succeeded_at - r.created_at) * 1000 AS success_latency_ms,
                CASE $8::text
                    WHEN 'provider' THEN r.provider
                    WHEN 'model' THEN r.model
                    WHEN 'client' THEN r.client_ref
                    WHEN 'app' THEN r.app_ref
                    WHEN 'api_key' THEN CASE WHEN left(r.actor_id, 4) IN ('svc_', 'key_') THEN r.actor_id END
                    WHEN 'day' THEN to_char(r.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD')
                    WHEN 'credential_windows' THEN windows.period
                END AS group_key,
                CASE $16::text
                    WHEN 'provider' THEN r.provider
                    WHEN 'model' THEN r.model
                    WHEN 'client' THEN r.client_ref
                    WHEN 'app' THEN r.app_ref
                    WHEN 'api_key' THEN CASE WHEN left(r.actor_id, 4) IN ('svc_', 'key_') THEN r.actor_id END
                    WHEN 'day' THEN to_char(r.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD')
                END AS secondary_group_key
            FROM scoped_requests r
            CROSS JOIN LATERAL (
                SELECT NULL::text AS period WHERE $8 <> 'credential_windows'
                UNION ALL
                SELECT period FROM (VALUES
                    ('daily', date_trunc('day', statement_timestamp(), 'UTC')),
                    ('weekly', date_trunc('week', statement_timestamp(), 'UTC')),
                    ('monthly', date_trunc('month', statement_timestamp(), 'UTC')),
                    ('lifetime', '-infinity'::timestamptz)
                ) calendar(period, starts_at)
                WHERE $8 = 'credential_windows' AND r.created_at >= starts_at
            ) windows
          ), cohort_shape AS MATERIALIZED (
            -- Bound the probe. Small reports use receipt index lookups even on a large ledger.
            SELECT count(*) = 4096 AS wide FROM (SELECT 1 FROM grouped_requests LIMIT 4096) probe
          ), report_observations AS NOT MATERIALIZED (
            SELECT account_id, request_id, attempt_number, source, amount_usd_nanos, output_count,
                   input_tokens, output_tokens, reasoning_tokens, cached_input_tokens, cache_write_input_tokens,
                   charge_unit, charge_quantity
            FROM gateway_usage_observations
          ), small_cohort_observations AS MATERIALIZED (
            -- A compact interval of request IDs can be read in one index scan.
            -- Always join back to the scoped rows. IDs need not be time ordered.
            WITH bounds AS MATERIALIZED (
                SELECT min(id) AS lo, max(id) AS hi,
                       -- At most 4,095 grouped rows. For 256 or more, try two observations per row plus one overflow sentinel.
                       count(*) * 2 + 1 AS cap
                FROM grouped_requests
                WHERE NOT (SELECT wide FROM cohort_shape)
                  AND $8 = 'provider' AND $16::text IS NULL
                  AND $5::text IS NULL AND $6::text IS NULL AND $7::text IS NULL
                  AND $11::text IS NULL AND $13::text IS NULL AND $14::text IS NULL
                  AND $18::text IS NULL
            ), probe AS MATERIALIZED (
                SELECT o.* FROM report_observations o
                WHERE o.account_id = $1 AND o.request_id BETWEEN
                    (SELECT lo FROM bounds) AND (SELECT hi FROM bounds)
                  AND (SELECT cap FROM bounds) > 512
                LIMIT (SELECT cap FROM bounds)
            ), full_scan AS MATERIALIZED (
                SELECT (SELECT cap FROM bounds) > 512
                    AND count(*) < (SELECT cap FROM bounds) AS complete FROM probe
            )
            SELECT o.*, r.group_key, r.secondary_group_key, r.provider
            FROM grouped_requests r JOIN probe o ON o.request_id = r.id
            WHERE (SELECT complete FROM full_scan)
            UNION ALL
            SELECT observed.*, r.group_key, r.secondary_group_key, r.provider
            FROM grouped_requests r
            CROSS JOIN LATERAL (
                SELECT o.* FROM report_observations o
                WHERE o.account_id = $1 AND o.request_id = r.id
                OFFSET 0
            ) observed
            WHERE NOT (SELECT wide FROM cohort_shape) AND NOT (SELECT complete FROM full_scan)
          ), scoped_observations AS NOT MATERIALIZED (
            SELECT * FROM small_cohort_observations
            UNION ALL
            SELECT o.*, r.group_key, r.secondary_group_key, r.provider
            FROM grouped_requests r
            JOIN report_observations o ON o.account_id = $1 AND o.request_id = r.id
            WHERE (SELECT wide FROM cohort_shape)
          ), usage_totals AS (
            -- Aggregate usage at the report dimensions. Joining a per-receipt
            -- usage aggregate to the same receipts again costs a second wide join.
            SELECT group_key, secondary_group_key, GROUPING(group_key) = 1 AS is_total,
                 sum(amount_usd_nanos) FILTER (WHERE source = 'mock_provider')::text AS mock_reported_usd_nanos,
                 sum(amount_usd_nanos) FILTER (WHERE source NOT IN ('mock_provider', 'connector_charge'))::text
                    AS provider_reported_usd_nanos,
                 count(*) FILTER (WHERE source NOT IN ('mock_provider', 'connector_charge')
                     AND amount_usd_nanos IS NULL) AS provider_reports_missing_cost,
                 sum(output_count) FILTER (WHERE source <> 'connector_charge') AS completed_outputs,
                 sum(input_tokens) FILTER (WHERE source <> 'connector_charge') AS provider_input_tokens,
                 sum(output_tokens) FILTER (WHERE source <> 'connector_charge') AS provider_output_tokens,
                 sum(reasoning_tokens) FILTER (WHERE source = 'local_chat_report') AS provider_reasoning_tokens,
                 sum(cached_input_tokens) FILTER (WHERE source = 'local_chat_report') AS cached_input_tokens,
                 sum(cache_write_input_tokens) FILTER (WHERE source = 'local_chat_report') AS cache_write_input_tokens,
                 -- A receipt can have multiple observations and can enter each credential window once.
                 CASE WHEN $8 = 'credential_windows' THEN count(DISTINCT (request_id, group_key))
                    FILTER (WHERE source = 'local_chat_report'
                        AND (cached_input_tokens IS NOT NULL OR cache_write_input_tokens IS NOT NULL))
                 ELSE count(DISTINCT request_id) FILTER (WHERE source = 'local_chat_report'
                     AND (cached_input_tokens IS NOT NULL OR cache_write_input_tokens IS NOT NULL)) END AS prompt_cache_requests
            FROM scoped_observations
            GROUP BY GROUPING SETS ((), (group_key, secondary_group_key))
          ), activity AS NOT MATERIALIZED (
            SELECT r.*,
                CASE WHEN (SELECT use_index FROM settlement_probe_full) THEN (
                    SELECT amount_usd_nanos FROM gateway_supplier_settlements
                    WHERE request_id = r.id ORDER BY revision DESC LIMIT 1
                ) ELSE settled.amount_usd_nanos END AS supplier_settled
            FROM grouped_requests r
            LEFT JOIN latest_settlement settled ON settled.request_id = r.id
          ), totals AS (
            SELECT group_key, secondary_group_key, GROUPING(group_key) = 1 AS is_total,
              count(*) AS requests,
              count(*) FILTER (WHERE succeeded) AS succeeded,
              count(*) FILTER (WHERE canceled) AS canceled,
              count(*) FILTER (WHERE failed) AS failed,
              count(*) FILTER (WHERE awaiting_reconciliation) AS awaiting_reconciliation,
              count(*) FILTER (WHERE in_progress) AS in_progress,
              count(*) FILTER (WHERE provider_request) AS provider_requests,
              coalesce(sum(estimated_usd_nanos), 0)::text AS estimated_usd_nanos,
              coalesce(sum(estimated_usd_nanos)
                FILTER (WHERE in_progress), 0)::text AS in_progress_estimated_usd_nanos,
              sum(supplier_settled)::text AS supplier_settled_usd_nanos,
              count(supplier_settled) AS supplier_settled_requests,
              sum(success_latency_ms)::text AS latency_sum_ms,
              round(avg(success_latency_ms))::bigint AS avg_success_latency_ms
            FROM activity GROUP BY GROUPING SETS ((), (group_key, secondary_group_key))
          ), page AS (
            SELECT * FROM totals
            WHERE is_total OR NOT $15::boolean
               OR ($9::text IS NULL AND group_key IS NOT NULL) OR group_key COLLATE "C" > $9
               OR (group_key IS NOT DISTINCT FROM $9 AND (
                    ($17::text IS NULL AND secondary_group_key IS NOT NULL)
                    OR secondary_group_key COLLATE "C" > $17))
            ORDER BY is_total DESC, group_key COLLATE "C" NULLS FIRST,
                     secondary_group_key COLLATE "C" NULLS FIRST LIMIT $10
          ), charge_observations AS NOT MATERIALIZED (
            SELECT provider, group_key, secondary_group_key, charge_unit, charge_quantity
            FROM small_cohort_observations
            WHERE source = 'connector_charge' AND attempt_number = 1
            UNION ALL
            SELECT r.provider, r.group_key, r.secondary_group_key, o.charge_unit, o.charge_quantity
            FROM grouped_requests r
            JOIN report_observations o ON o.account_id = $1 AND o.request_id = r.id
               AND o.source = 'connector_charge' AND o.attempt_number = 1
            WHERE (SELECT wide FROM cohort_shape)
          ), charges_by_unit AS (
            -- Keep every charge in the grand total and build breakdowns for this page.
            SELECT page.group_key, page.secondary_group_key, GROUPING(page.group_key) = 1 AS is_total,
                   a.provider, a.charge_unit,
                   sum(a.charge_quantity)::text AS quantity, count(*) AS observations
            FROM charge_observations a
            LEFT JOIN page ON NOT page.is_total
              AND (page.group_key IS NULL) = (a.group_key IS NULL)
              AND coalesce(page.group_key, '') = coalesce(a.group_key, '')
              AND (page.secondary_group_key IS NULL) = (a.secondary_group_key IS NULL)
              AND coalesce(page.secondary_group_key, '') = coalesce(a.secondary_group_key, '')
            GROUP BY GROUPING SETS ((a.provider, a.charge_unit),
                                    (page.group_key, page.secondary_group_key, page.is_total, a.provider, a.charge_unit))
            HAVING GROUPING(page.group_key) = 1 OR page.is_total IS FALSE
          ), charges AS (
            SELECT group_key, secondary_group_key, is_total,
                   jsonb_agg(jsonb_build_object('provider', provider, 'unit', charge_unit,
                     'quantity', quantity, 'observations', observations) ORDER BY provider, charge_unit) AS metrics
            FROM charges_by_unit GROUP BY group_key, secondary_group_key, is_total
          ), funding_buckets AS (
            SELECT group_key, CASE WHEN funding_mode IN ('managed_credits', 'provider_account') THEN funding_mode
                                   ELSE 'unclassified' END AS funding_mode,
                count(*) AS requests, sum(estimated_usd_nanos)::text AS estimated_usd_nanos
            FROM grouped_requests WHERE $8 = 'credential_windows'
            GROUP BY group_key, 2
          ), funding AS (
            SELECT group_key, jsonb_object_agg(funding_mode, jsonb_build_object(
                'requests', requests, 'estimated_usd_nanos', estimated_usd_nanos
            )) AS metrics FROM funding_buckets GROUP BY group_key
            HAVING bool_or(funding_mode <> 'unclassified')
          )
          SELECT statement_timestamp() AS "observed_at!",
            totals.group_key AS "group_key?", totals.is_total AS "is_total!", requests AS "requests!",
            totals.secondary_group_key AS "secondary_group_key?",
            CASE WHEN $8 = 'api_key' THEN coalesce(
              (SELECT name FROM gateway_service_principals WHERE account_id = $1 AND project_id = $2 AND id = totals.group_key),
              (SELECT title FROM api_keys WHERE account_id = $1 AND id = totals.group_key)
            ) END AS key_label,
            CASE WHEN $16 = 'api_key' THEN coalesce(
              (SELECT name FROM gateway_service_principals WHERE account_id = $1 AND project_id = $2 AND id = totals.secondary_group_key),
              (SELECT title FROM api_keys WHERE account_id = $1 AND id = totals.secondary_group_key)
            ) END AS secondary_key_label,
            succeeded AS "succeeded!", canceled AS "canceled!", failed AS "failed!",
            awaiting_reconciliation AS "awaiting_reconciliation!", in_progress AS "in_progress!",
            provider_requests AS "provider_requests!",
            coalesce(u.completed_outputs, 0) AS "completed_outputs!",
            estimated_usd_nanos AS "estimated_usd_nanos!",
            in_progress_estimated_usd_nanos AS "in_progress_estimated_usd_nanos!",
            coalesce(u.mock_reported_usd_nanos, '0') AS "mock_reported_usd_nanos!",
            u.provider_reported_usd_nanos, coalesce(u.provider_reports_missing_cost, 0) AS "provider_reports_missing_cost!",
            coalesce(charges.metrics, '[]'::jsonb) AS "provider_charges!: sqlx::types::Json<Vec<UsageChargeTotal>>",
            supplier_settled_usd_nanos, supplier_settled_requests AS "supplier_settled_requests!",
            u.provider_input_tokens, u.provider_output_tokens, u.provider_reasoning_tokens, u.cached_input_tokens,
            u.cache_write_input_tokens, coalesce(u.prompt_cache_requests, 0) AS "prompt_cache_requests!",
            avg_success_latency_ms, latency_sum_ms, funding.metrics AS funding
          FROM page totals
          LEFT JOIN usage_totals u ON u.is_total = totals.is_total
            AND u.group_key IS NOT DISTINCT FROM totals.group_key
            AND u.secondary_group_key IS NOT DISTINCT FROM totals.secondary_group_key
          LEFT JOIN charges ON charges.is_total = totals.is_total
            AND charges.group_key IS NOT DISTINCT FROM totals.group_key
            AND charges.secondary_group_key IS NOT DISTINCT FROM totals.secondary_group_key
          LEFT JOIN funding ON funding.group_key = totals.group_key
          ORDER BY totals.is_total DESC, totals.group_key COLLATE "C" NULLS FIRST,
                   totals.secondary_group_key COLLATE "C" NULLS FIRST"#,
                scope.account.as_str(),
                scope.project.as_str(),
                filter.from,
                filter.to,
                scope.client_ref,
                filter.provider,
                filter.model,
                filter.group_by,
                filter.after.and_then(|(key, _)| key),
                limit,
                filter.app_ref,
                filter.alternate_model,
                filter.api_key_ref,
                filter.credential_id,
                filter.after.is_some(),
                filter.secondary_group_by,
                filter.after.and_then(|(_, key)| key),
                filter.classification.map(|selection| selection.classifier),
                filter.classification.map(|selection| selection.revision),
                filter.classification.map(|selection| selection.labels),
            )
            .fetch_all(exec)
            .await
        };
    }
    // Legacy account keys are the request actor, even on rows without an admitting key ID.
    let project_credential = filter
        .credential_id
        .is_some_and(|id| !id.starts_with("key_"));
    match (scope.client_ref.is_some(), project_credential) {
        (true, true) => select_usage!("r.client_ref = $5", "r.admitting_key_id = $14"),
        (false, true) => select_usage!("$5::text IS NULL", "r.admitting_key_id = $14"),
        (false, false) if filter.group_by == CREDENTIAL_WINDOWS => select_usage!("$5::text IS NULL", "r.actor_id = $14"),
        (true, false) => select_usage!(
            "r.client_ref = $5",
            "($14::text IS NULL OR r.actor_id = $14)"
        ),
        (false, false) => select_usage!(
            "$5::text IS NULL",
            "($14::text IS NULL OR r.actor_id = $14)"
        ),
    }
}
