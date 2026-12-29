use super::WorkerScope;

pub async fn expire_runs<'e>(exec: impl sqlx::PgExecutor<'e>, scope: Option<WorkerScope<'_>>) -> sqlx::Result<()> {
    sqlx::query!(
        r#"WITH due AS (
            SELECT id FROM workflow_runs
            WHERE status IN ('queued', 'running', 'reconciling') AND deadline <= statement_timestamp()
              AND ($1::text IS NULL OR (account_id = $1 AND project_id = $2))
            ORDER BY deadline, id
            LIMIT 64 FOR UPDATE SKIP LOCKED
        )
        UPDATE workflow_runs AS run
        SET status = 'expired', lease = run.lease + 1, revision = run.revision + 1,
            next_at = run.deadline, updated_at = statement_timestamp()
        FROM due WHERE run.id = due.id"#,
        scope.map(|scope| scope.account.as_str()),
        scope.map(|scope| scope.project.as_str()),
    )
    .execute(exec)
    .await
    .map(|_| ())
}
