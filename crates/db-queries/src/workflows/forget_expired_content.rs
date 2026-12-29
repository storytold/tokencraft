use super::WorkerScope;

pub async fn forget_expired_content<'e, E: sqlx::PgExecutor<'e>>(exec: E, scope: Option<WorkerScope<'_>>) -> sqlx::Result<()> {
    sqlx::query!(
        r#"WITH expired AS (UPDATE workflow_runs SET content = NULL WHERE id IN (
        SELECT id FROM workflow_runs WHERE content IS NOT NULL AND status IN ('succeeded','failed','canceled','expired')
        AND updated_at < now() - interval '7 days'
        AND ($1::text IS NULL OR (account_id = $1 AND project_id = $2))
        ORDER BY updated_at LIMIT 128 FOR UPDATE SKIP LOCKED) RETURNING id)
        DELETE FROM workflow_tool_artifacts WHERE run_id IN (SELECT id FROM expired)"#,
        scope.map(|scope| scope.account.as_str()),
        scope.map(|scope| scope.project.as_str()),
    )
    .execute(exec)
    .await.map(|_| ())
}
