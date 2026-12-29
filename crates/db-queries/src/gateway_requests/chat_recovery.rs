use chrono::{DateTime, Utc};
use sqlx::{PgPool, Postgres, Transaction};

use super::{provider_runs::finish_provider_run_in, ClaimedProviderRun, RunOutcome};

pub const DEFAULT_WINDOW_SECONDS: u16 = 120;
pub const MAX_WINDOW_SECONDS: u16 = 1800;

pub struct Lookup {
    pub request_id: String,
    pub binding_digest: String,
    pub upstream_model: String,
    pub attempt: String,
    pub parameters: Vec<u8>,
    pub lease: DateTime<Utc>,
}

#[derive(Clone, Copy)]
pub struct Arm<'a> {
    pub attempt: &'a str,
    pub parameters: &'a [u8],
    pub window_seconds: u16,
}

pub(super) async fn arm(
    tx: &mut Transaction<'_, Postgres>, run: &ClaimedProviderRun, recovery: Arm<'_>,
) -> sqlx::Result<bool> {
    let result = sqlx::query!(
        "WITH live AS (
             SELECT r.id FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id
             WHERE r.id = $1 AND p.lease_until = $2 AND p.lease_until > clock_timestamp()
               AND r.adapter = 'openai_compatible_chat' AND r.provider_submit_started_at >= r.dispatched_at
               AND num_nonnulls(r.succeeded_at, r.failed_at, r.canceled_at, r.uncertain_at, r.content_removed_at) = 0
               AND p.chat_recovery_attempt IS NULL AND p.request_payload IS NOT NULL
             FOR UPDATE OF r, p
         )
         UPDATE gateway_provider_runs p SET chat_recovery_attempt = $3, chat_recovery_parameters = $4,
             poll_deadline = clock_timestamp() + $5::int * interval '1 second'
         FROM live WHERE p.request_id = live.id",
        &run.request_id, run.lease, recovery.attempt, recovery.parameters, i32::from(recovery.window_seconds),
    ).execute(&mut **tx).await?;
    Ok(result.rows_affected() == 1)
}

pub async fn claim<'e>(exec: impl sqlx::PgExecutor<'e>, bindings: &[String]) -> sqlx::Result<Option<Lookup>> {
    sqlx::query_as!(
        Lookup,
        r#"WITH candidate AS (
             SELECT r.id FROM gateway_provider_runs p JOIN gateway_requests r ON r.id = p.request_id
             WHERE p.binding_digest = ANY($1::text[]) AND r.adapter = 'openai_compatible_chat'
               AND p.chat_recovery_attempt IS NOT NULL AND p.chat_recovery_parameters IS NOT NULL
               AND p.lease_until <= statement_timestamp() AND p.poll_deadline > statement_timestamp()
               AND num_nonnulls(r.succeeded_at, r.failed_at, r.canceled_at, r.uncertain_at, r.content_removed_at) = 0
             ORDER BY p.lease_until, r.id LIMIT 1 FOR UPDATE OF r, p SKIP LOCKED
         )
         UPDATE gateway_provider_runs p SET lease_until = clock_timestamp() + interval '15 seconds'
         FROM candidate WHERE p.request_id = candidate.id
         RETURNING p.request_id, p.binding_digest, p.upstream_model, p.chat_recovery_attempt AS "attempt!",
                   p.chat_recovery_parameters AS "parameters!", p.lease_until AS "lease!""#,
        bindings,
    ).fetch_optional(exec).await
}

pub struct Prefix {
    pub handle: Option<String>,
    pub deltas: Vec<Vec<u8>>,
}

pub async fn prefix(pool: &PgPool, lookup: &Lookup) -> sqlx::Result<Option<Prefix>> {
    sqlx::query_as!(
        Prefix,
        r#"SELECT p.upstream_handle AS "handle?", ARRAY(
               SELECT d.payload FROM gateway_chat_deltas d
               WHERE d.request_id = p.request_id ORDER BY d.ordinal
           ) AS "deltas!"
           FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id
           WHERE r.id = $1 AND p.lease_until = $2 AND p.lease_until > clock_timestamp()
             AND p.chat_recovery_attempt = $3
             AND num_nonnulls(r.succeeded_at, r.failed_at, r.canceled_at, r.uncertain_at, r.content_removed_at) = 0"#,
        &lookup.request_id, lookup.lease, &lookup.attempt,
    ).fetch_optional(pool).await
}

pub async fn defer(pool: &PgPool, request: &str, lease: DateTime<Utc>, attempt: &str) -> sqlx::Result<()> {
    sqlx::query!(
        "UPDATE gateway_provider_runs SET lease_until = clock_timestamp() + interval '2 seconds'
         WHERE request_id = $1 AND lease_until = $2 AND lease_until > clock_timestamp()
           AND chat_recovery_attempt = $3",
        request, lease, attempt,
    ).execute(pool).await?;
    Ok(())
}

/// Apply the connector's durable fence for an attempt that never started. The
/// original receipt can be queued once. Its next claim authorizes a new attempt.
pub async fn close_unaccepted(pool: &PgPool, lookup: &Lookup) -> sqlx::Result<bool> {
    let mut tx = pool.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await?;
    let Some(state) = sqlx::query!(
        r#"SELECT (NOT p.chat_recovery_requeued AND p.route_retries = '[]'::jsonb
                    AND least(r.created_at, r.dispatch_after) > statement_timestamp() - interval '15 minutes') AS "requeue!",
                  (p.route_retries = '[]'::jsonb
                    AND r.billable_dispatch_at IS NOT DISTINCT FROM r.provider_submit_started_at) AS "clear_billable!"
           FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id
           WHERE r.id = $1 AND p.lease_until = $2 AND p.lease_until > clock_timestamp()
             AND p.chat_recovery_attempt = $3 AND p.poll_deadline > statement_timestamp()
             AND p.request_payload IS NOT NULL AND r.guarded_dispatch_at = r.dispatched_at
             AND num_nonnulls(r.succeeded_at, r.failed_at, r.canceled_at, r.uncertain_at, r.content_removed_at,
                              p.accepted_at, p.upstream_handle, p.stream_started_at) = 0
           FOR UPDATE OF r, p"#,
        &lookup.request_id, lookup.lease, &lookup.attempt,
    ).fetch_optional(&mut *tx).await? else { return Ok(false) };
    sqlx::query!(
        "UPDATE gateway_requests SET provider_submit_started_at = NULL, chat_submission_pending = false,
             billable_dispatch_at = CASE WHEN $2 THEN NULL ELSE billable_dispatch_at END,
             dispatched_at = CASE WHEN $3 THEN NULL ELSE dispatched_at END,
             guarded_dispatch_at = CASE WHEN $3 THEN NULL ELSE guarded_dispatch_at END
         WHERE id = $1",
        &lookup.request_id, state.clear_billable, state.requeue,
    ).execute(&mut *tx).await?;
    if state.requeue {
        sqlx::query!(
            "UPDATE gateway_provider_runs SET lease_until = NULL, chat_recovery_requeued = true
             WHERE request_id = $1",
            &lookup.request_id,
        ).execute(&mut *tx).await?;
    } else if !finish_provider_run_in(&mut tx, &lookup.request_id, lookup.lease,
        RunOutcome::Rejected("provider_submission_closed_before_acceptance"), Default::default(),
    ).await? {
        return Ok(false);
    }
    tx.commit().await?;
    Ok(true)
}
