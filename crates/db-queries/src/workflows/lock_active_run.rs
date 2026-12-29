use chrono::{DateTime, Utc};
use ids::WorkflowRunId;

use crate::gateway_requests::RequestScope;

pub struct LockedRun {
    pub budget_month_start: Option<DateTime<Utc>>,
    pub application_id: Option<String>,
}

pub async fn lock_active_run<'e, E: sqlx::PgExecutor<'e>>(
    exec: E,
    run: &WorkflowRunId,
    lease: i64,
) -> sqlx::Result<Option<LockedRun>> {
    sqlx::query_as!(
        LockedRun,
        r#"SELECT budget_month_start, CASE WHEN version IS NOT NULL THEN actor_id END AS "application_id?"
        FROM workflow_runs WHERE id = $1 AND lease = $2 AND status IN ('queued','running','reconciling')
        AND next_at > clock_timestamp() AND deadline > clock_timestamp() FOR UPDATE"#,
        run.as_str(),
        lease
    )
    .fetch_optional(exec)
    .await
}

/// Take the policy barrier before locking the current child admission lease.
pub async fn lock_child_admission<'e>(
    exec: impl sqlx::PgExecutor<'e>,
    scope: RequestScope<'_>,
    run: &WorkflowRunId,
    lease: i64,
) -> sqlx::Result<Option<LockedRun>> {
    sqlx::query_as!(
        LockedRun,
        r#"WITH policy_barrier AS MATERIALIZED (
               SELECT id FROM accounts WHERE id = $1 FOR SHARE
           )
           SELECT w.budget_month_start, CASE WHEN w.version IS NOT NULL THEN w.actor_id END AS "application_id?"
           FROM workflow_runs w JOIN policy_barrier a ON a.id = w.account_id
           WHERE w.id = $2 AND w.lease = $3 AND w.project_id = $4
             AND $5::text IS NOT DISTINCT FROM coalesce(w.client_ref,
                 CASE WHEN w.version IS NOT NULL THEN w.actor_id END)
             AND w.status IN ('queued','running','reconciling')
             AND w.next_at > clock_timestamp() AND w.deadline > clock_timestamp()
           FOR UPDATE OF w"#,
        scope.account.as_str(), run.as_str(), lease, scope.project.as_str(), scope.client_ref,
    )
    .fetch_optional(exec)
    .await
}
