use ids::{GatewayRequestId, WorkflowRunId};

use super::claim_run::WORKFLOW_LEASE_SECONDS;

pub struct Checkpoint<'a> {
    pub id: &'a WorkflowRunId,
    pub lease: i64,
    pub status: &'a str,
    pub content: &'a [u8],
    pub delay_seconds: i32,
    pub waiting_request: Option<&'a GatewayRequestId>,
}

pub async fn checkpoint_run<'e, E: sqlx::PgExecutor<'e>>(
    exec: E,
    args: Checkpoint<'_>,
) -> sqlx::Result<bool> {
    write_checkpoint(exec, args, None).await.map(|revision| revision.is_some())
}

/// Save progress and keep the same live lease for a bounded continuation.
pub async fn checkpoint_run_continuation<'e>(
    exec: impl sqlx::PgExecutor<'e>,
    id: &WorkflowRunId,
    lease: i64,
    revision: i64,
    content: &[u8],
) -> sqlx::Result<Option<i64>> {
    write_checkpoint(exec, Checkpoint {
        id,
        lease,
        status: "running",
        content,
        delay_seconds: WORKFLOW_LEASE_SECONDS,
        waiting_request: None,
    }, Some(revision)).await
}

async fn write_checkpoint<'e>(
    exec: impl sqlx::PgExecutor<'e>,
    args: Checkpoint<'_>,
    expected_revision: Option<i64>,
) -> sqlx::Result<Option<i64>> {
    sqlx::query_scalar!(
        r#"UPDATE workflow_runs w SET status = $3, content = $4, revision = revision + 1, updated_at = clock_timestamp(),
         next_at = least(deadline, clock_timestamp() + CASE WHEN $6::text IS NOT NULL AND EXISTS (
             SELECT 1 FROM gateway_requests child
             WHERE child.id = $6 AND child.actor_id = w.id
               AND child.account_id = w.account_id AND child.project_id = w.project_id
               AND child.client_ref IS NOT DISTINCT FROM
                   coalesce(w.client_ref, CASE WHEN w.version IS NOT NULL THEN w.actor_id END)
               AND num_nonnulls(child.succeeded_at, child.failed_at, child.canceled_at, child.uncertain_at) > 0
         ) THEN 0 ELSE $5::int END * interval '1 second'),
         waiting_request_id = $6, waiting_request_lease = CASE WHEN $6::text IS NOT NULL THEN lease END
        WHERE id = $1 AND lease = $2 AND status IN ('queued','running','reconciling')
          AND next_at > clock_timestamp() AND deadline > clock_timestamp()
          AND ($7::bigint IS NULL OR revision = $7)
        RETURNING revision AS "revision!""#,
        args.id.as_str(), args.lease, args.status, args.content, args.delay_seconds,
        args.waiting_request.map(|id| id.as_str()), expected_revision,
    )
    .fetch_optional(exec)
    .await
}
