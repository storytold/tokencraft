use chrono::{DateTime, Utc};
use sqlx::PgPool;

use super::{provider_runs::finish_provider_run_in, RunOutcome};

pub struct Lookup {
    pub request_id: String,
    pub binding_digest: String,
    pub attempt: i16,
    pub lease: DateTime<Utc>,
    pub trace_id: Option<String>,
    pub admission_span_id: Option<String>,
}

pub async fn claim<'e>(exec: impl sqlx::PgExecutor<'e>, bindings: &[String]) -> sqlx::Result<Option<Lookup>> {
    sqlx::query_as!(
        Lookup,
        r#"WITH candidate AS (
             SELECT r.id FROM gateway_provider_runs p JOIN gateway_requests r ON r.id = p.request_id
             WHERE p.binding_digest = ANY($1) AND r.adapter = 'connector_queue'
               AND p.connector_attempt IS NOT NULL AND p.request_payload IS NOT NULL
               AND p.upstream_handle IS NULL AND p.accepted_at IS NULL
               AND p.lease_until <= statement_timestamp() AND p.poll_deadline > statement_timestamp()
               AND num_nonnulls(r.succeeded_at, r.failed_at, r.canceled_at, r.uncertain_at, r.content_removed_at) = 0
             ORDER BY p.lease_until, p.request_id LIMIT 1 FOR UPDATE OF r, p SKIP LOCKED
         )
         UPDATE gateway_provider_runs p SET lease_until = clock_timestamp() + interval '12 seconds'
         FROM candidate JOIN gateway_requests r ON r.id = candidate.id
         WHERE p.request_id = candidate.id
         RETURNING p.request_id, p.binding_digest, p.connector_attempt AS "attempt!",
                   p.lease_until AS "lease!", r.trace_id, r.admission_span_id"#,
        bindings,
    ).fetch_optional(exec).await
}

pub async fn defer(pool: &PgPool, request: &str, lease: DateTime<Utc>, delay_ms: i32) -> sqlx::Result<()> {
    sqlx::query!(
        "UPDATE gateway_provider_runs SET lease_until = least(poll_deadline,
             clock_timestamp() + $3::integer * interval '1 millisecond')
         WHERE request_id = $1 AND lease_until = $2 AND lease_until > clock_timestamp()
           AND connector_attempt IS NOT NULL AND poll_deadline IS NOT NULL AND upstream_handle IS NULL",
        request, lease, delay_ms,
    ).execute(pool).await?;
    Ok(())
}

/// Only a durable, attempt-specific connector fence authorizes this transition.
pub async fn close_unaccepted(pool: &PgPool, lookup: &Lookup) -> sqlx::Result<()> {
    let mut tx = pool.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await?;
    let Some(requeue) = sqlx::query_scalar!(
        r#"SELECT (p.connector_attempt = 1
                  AND least(r.created_at, r.dispatch_after) > statement_timestamp() - interval '15 minutes') AS "requeue!"
           FROM gateway_requests r JOIN gateway_provider_runs p ON p.request_id = r.id
           WHERE r.id = $1 AND p.binding_digest = $2 AND p.lease_until = $3 AND p.lease_until > clock_timestamp()
             AND p.connector_attempt = $4 AND p.poll_deadline > clock_timestamp()
             AND r.adapter = 'connector_queue' AND r.guarded_dispatch_at = r.dispatched_at
             AND p.request_payload IS NOT NULL
             AND num_nonnulls(r.succeeded_at, r.failed_at, r.canceled_at, r.uncertain_at,
                              r.content_removed_at, p.accepted_at, p.upstream_handle) = 0
           FOR UPDATE OF r, p"#,
        &lookup.request_id, &lookup.binding_digest, lookup.lease, lookup.attempt,
    ).fetch_optional(&mut *tx).await? else { return Ok(()) };
    sqlx::query!(
        "UPDATE gateway_requests SET provider_submit_started_at = NULL, connector_submit_started_at = NULL,
             billable_dispatch_at = NULL, dispatched_at = CASE WHEN $2 THEN NULL ELSE dispatched_at END,
             guarded_dispatch_at = CASE WHEN $2 THEN NULL ELSE guarded_dispatch_at END
         WHERE id = $1",
        &lookup.request_id, requeue,
    ).execute(&mut *tx).await?;
    if requeue {
        sqlx::query!(
            "UPDATE gateway_provider_runs SET connector_attempt = 2, lease_until = NULL, poll_deadline = NULL
             WHERE request_id = $1",
            &lookup.request_id,
        ).execute(&mut *tx).await?;
    } else if !finish_provider_run_in(&mut tx, &lookup.request_id, lookup.lease,
        RunOutcome::Rejected("connector_submission_closed_before_acceptance"), Default::default(),
    ).await? {
        return Ok(());
    }
    tx.commit().await
}
