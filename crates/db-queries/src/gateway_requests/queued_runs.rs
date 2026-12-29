use chrono::{DateTime, Utc};
use sqlx::PgPool;

pub struct ClaimedQueuePoll {
    pub request_id: String,
    pub trace_id: Option<String>,
    pub admission_span_id: Option<String>,
    pub adapter: String,
    pub binding_digest: String,
    pub upstream_model: String,
    pub handle: String,
    pub expected_outputs: i16,
    pub duration_seconds: Option<i16>,
    pub image_width: Option<i32>,
    pub image_height: Option<i32>,
    pub image_background: Option<String>,
    pub image_format: Option<String>,
    pub image_animation: Option<serde_json::Value>,
    pub workload: Option<serde_json::Value>,
    pub applied_aspect_ratio: Option<String>,
    pub lease: DateTime<Utc>,
    pub credential_version: Option<i32>,
    pub result_observed: bool,
    pub charge_recorded: bool,
}

pub struct PollBindings<'a> {
    pub connectors: &'a [String],
}

pub const MAX_PROVIDER_POLL_CLAIM: usize = 8;

pub async fn claim_queue_polls(
    pool: &PgPool,
    bindings: PollBindings<'_>,
    available: usize,
) -> sqlx::Result<Vec<ClaimedQueuePoll>> {
    if available == 0 || bindings.connectors.is_empty() {
        return Ok(Vec::new());
    }
    claim_queue_polls_on(pool.acquire().await?, bindings, available).await
}

/// Let the scheduler size the claim after checkout. As in the pool wrapper,
/// callers transfer a pool checkout rather than a surrounding transaction.
pub async fn claim_queue_polls_on(
    connection: sqlx::pool::PoolConnection<sqlx::Postgres>,
    bindings: PollBindings<'_>,
    available: usize,
) -> sqlx::Result<Vec<ClaimedQueuePoll>> {
    claim_queue_polls_with_return(connection, bindings, available, drop).await
}

/// Offer only a fully consumed, successful autocommit poll claim.
pub async fn claim_queue_polls_with_return(
    mut connection: sqlx::pool::PoolConnection<sqlx::Postgres>,
    bindings: PollBindings<'_>,
    available: usize,
    after_commit: impl FnOnce(sqlx::pool::PoolConnection<sqlx::Postgres>),
) -> sqlx::Result<Vec<ClaimedQueuePoll>> {
    let limit = available.min(MAX_PROVIDER_POLL_CLAIM) as i64;
    if limit == 0 || bindings.connectors.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query_as!(
        ClaimedQueuePoll,
        r#"SELECT result_request_id AS "request_id!", result_adapter AS "adapter!",
                  result_binding_digest AS "binding_digest!", result_upstream_model AS "upstream_model!",
                  result_handle AS "handle!", result_expected_outputs AS "expected_outputs!",
                  result_duration_seconds AS "duration_seconds?", result_image_width AS "image_width?",
                  result_image_height AS "image_height?", result_image_background AS "image_background?",
                  result_image_format AS "image_format?", result_image_animation AS "image_animation?",
                  result_lease AS "lease!", result_workload AS "workload?",
                  result_applied_aspect_ratio AS "applied_aspect_ratio?", result_trace_id AS "trace_id?",
                  result_admission_span_id AS "admission_span_id?", result_credential_version AS "credential_version?",
                  result_observed AS "result_observed!", result_charge_recorded AS "charge_recorded!"
           FROM public.gateway_claim_provider_polls($1, $2)"#,
        bindings.connectors,
        limit,
    )
    .fetch_all(&mut *connection)
    .await?;
    if !rows.is_empty() {
        after_commit(connection);
    }
    Ok(rows)
}

/// The accepted-handle index also covers the generic queue connector.
pub fn is_handle_conflict(error: &sqlx::Error) -> bool {
    error.as_database_error().is_some_and(|error| {
        error.is_unique_violation()
            && error.constraint() == Some("gateway_fal_accepted_handle_idx")
    })
}

// Lock the request first on paths that already require it. Check time against the
// materialized provider row after its lock is granted. A lock-only waiter can
// outlive its lease without a row update that would force predicate rechecking.
pub async fn acknowledge_queue<'e>(
    exec: impl sqlx::PgExecutor<'e>,
    id: &str,
    lease: DateTime<Utc>,
    handle: &str,
    adapter: &str,
) -> sqlx::Result<()> {
    sqlx::query!(
        "WITH eligible AS (
             SELECT id, quote #>> '{input,workload,operation}' = 'chat_batch' AS provider_batch
             FROM gateway_requests WHERE id = $1 AND adapter = $4
               AND num_nonnulls(succeeded_at, failed_at, uncertain_at, canceled_at) = 0
             FOR UPDATE
         ),
         locked AS MATERIALIZED (
             SELECT eligible.*, held.lease_until AS held_until
             FROM eligible JOIN gateway_provider_runs held ON held.request_id = eligible.id
             WHERE held.lease_until = $2 AND held.lease_until > clock_timestamp()
             FOR UPDATE OF held
         ), acknowledged AS (
             UPDATE gateway_provider_runs p SET upstream_handle = $3, accepted_at = clock_timestamp(),
                 request_payload = NULL, lease_until = NULL,
                 poll_after = clock_timestamp(),
                 poll_deadline = clock_timestamp() + CASE WHEN locked.provider_batch
                    THEN interval '25 hours' ELSE interval '15 minutes' END,
                 poll_retry_after = NULL,
                 queue_state = 'in_queue'
             FROM locked WHERE p.request_id = locked.id AND p.lease_until = $2
               AND locked.held_until > clock_timestamp()
             RETURNING p.request_id
         )
         UPDATE gateway_connector_completions c SET next_lookup_at = NULL
         FROM acknowledged WHERE c.request_id = acknowledged.request_id AND c.next_lookup_at IS NOT NULL",
        id,
        lease,
        handle,
        adapter,
    )
    .execute(exec)
    .await?;
    Ok(())
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderCharge {
    pub unit: String,
    pub quantity: String,
}

pub async fn record_result_observed<'e>(
    exec: impl sqlx::PgExecutor<'e>,
    task: &ClaimedQueuePoll,
    charge: Option<&ProviderCharge>,
) -> sqlx::Result<bool> {
    sqlx::query_scalar!(
        r#"WITH locked AS MATERIALIZED (
             SELECT request_id, lease_until, poll_deadline FROM gateway_provider_runs
             WHERE request_id = $1 AND lease_until = $2 AND upstream_handle = $3
               AND lease_until > clock_timestamp() AND poll_deadline > clock_timestamp()
             FOR UPDATE
         ), observed AS (
             UPDATE gateway_provider_runs p SET
                 result_observed_at = coalesce(p.result_observed_at, clock_timestamp()), queue_state = 'completed'
             FROM locked WHERE p.request_id = locked.request_id AND p.lease_until = $2 AND p.upstream_handle = $3
               AND locked.lease_until > clock_timestamp() AND locked.poll_deadline > clock_timestamp()
             RETURNING p.request_id
         ), charged AS (
             INSERT INTO gateway_usage_observations
               (account_id, request_id, attempt_number, source, output_count, reported_at, charge_unit, charge_quantity)
             SELECT r.account_id, observed.request_id, 1, 'connector_charge', 0, clock_timestamp(), $4, $5::text::numeric
             FROM observed JOIN gateway_requests r ON r.id = observed.request_id
             WHERE $4::text IS NOT NULL
             ON CONFLICT (account_id, request_id, attempt_number, source) DO NOTHING
         )
         SELECT EXISTS (SELECT 1 FROM observed) AS "recorded!""#,
        task.request_id,
        task.lease,
        task.handle,
        charge.map(|charge| charge.unit.as_str()),
        charge.map(|charge| charge.quantity.as_str()),
    )
    .fetch_one(exec)
    .await
}

pub async fn renew_publication(
    pool: &PgPool,
    request: &str,
    lease: DateTime<Utc>,
) -> sqlx::Result<Option<DateTime<Utc>>> {
    sqlx::query_scalar!(
        r#"WITH eligible AS (
             SELECT id FROM gateway_requests WHERE id = $1 AND content_removed_at IS NULL
               AND num_nonnulls(succeeded_at, failed_at, canceled_at) = 0
             FOR UPDATE
         ),
         locked AS MATERIALIZED (
             SELECT eligible.*, held.lease_until AS held_until, held.poll_deadline
             FROM eligible JOIN gateway_provider_runs held ON held.request_id = eligible.id
             WHERE held.lease_until = $2 AND held.lease_until > clock_timestamp()
             FOR UPDATE OF held
         )
         UPDATE gateway_provider_runs p SET
             lease_until = least(clock_timestamp() + interval '20 seconds', p.poll_deadline)
         FROM locked WHERE p.request_id = locked.id AND p.lease_until = $2
           AND locked.held_until > clock_timestamp() AND locked.poll_deadline > clock_timestamp()
           AND p.result_observed_at IS NOT NULL
         RETURNING p.lease_until AS "lease!""#,
        request,
        lease,
    )
    .fetch_optional(pool)
    .await
}

pub async fn defer_queue_poll(
    pool: &PgPool,
    task: &ClaimedQueuePoll,
    retry: PollRetry<'_>,
) -> sqlx::Result<()> {
    let (state, delay_ms) = match retry {
        PollRetry::State(state) => (Some(state), None),
        PollRetry::Retry => (None, None),
        PollRetry::RetryAfter(delay_ms) => (None, Some(delay_ms)),
    };
    // Keep the full supplier delay so a later operator recheck can honor it.
    sqlx::query!(
        "WITH eligible AS (
             SELECT id, uncertain_at, quote #>> '{input,workload,operation}' = 'chat_batch' AS provider_batch
             FROM gateway_requests WHERE id = $1 AND adapter = $4
               AND num_nonnulls(succeeded_at, failed_at, canceled_at) = 0
             FOR UPDATE
         ),
         locked AS MATERIALIZED (
             SELECT eligible.*, held.lease_until AS held_until, held.poll_deadline
             FROM eligible JOIN gateway_provider_runs held ON held.request_id = eligible.id
             WHERE held.lease_until = $2 AND held.lease_until > clock_timestamp()
             FOR UPDATE OF held
         )
         UPDATE gateway_provider_runs p SET lease_until = NULL,
             poll_after = least(p.poll_deadline, greatest(
                 CASE WHEN p.result_observed_at IS NOT NULL THEN
                     clock_timestamp() + make_interval(secs =>
                         least(30, 2 << p.publication_retry_step) * (0.9 + 0.1 * random()))
                      WHEN locked.provider_batch THEN clock_timestamp() + interval '30 seconds'
                      WHEN $3::text IS NULL THEN clock_timestamp() + interval '2 seconds'
                      ELSE clock_timestamp() + interval '1 second' END,
                 statement_timestamp() + $5::integer * interval '1 millisecond'
             )),
             poll_retry_after = CASE WHEN $5 IS NOT NULL THEN
                 statement_timestamp() + $5::integer * interval '1 millisecond' END,
             publication_retry_step = CASE WHEN p.result_observed_at IS NOT NULL
                 THEN least(4, p.publication_retry_step + 1)
                 ELSE p.publication_retry_step END,
             queue_state = CASE WHEN p.result_observed_at IS NOT NULL THEN 'completed'
                                ELSE coalesce($3, p.queue_state) END
         FROM locked WHERE p.request_id = locked.id AND p.lease_until = $2
           AND (locked.uncertain_at IS NULL OR p.recheck_requested_at IS NOT NULL)
           AND locked.held_until > clock_timestamp() AND locked.poll_deadline > clock_timestamp()",
        task.request_id,
        task.lease,
        state,
        task.adapter,
        delay_ms,
    )
    .execute(pool)
    .await?;
    Ok(())
}

pub enum PollRetry<'a> {
    State(&'a str),
    Retry,
    RetryAfter(i32),
}
