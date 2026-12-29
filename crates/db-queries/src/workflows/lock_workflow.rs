use super::{Scope, Workflow};
use ids::WorkflowId;

pub async fn lock_workflow<'e, E: sqlx::PgExecutor<'e>>(
    exec: E,
    scope: Scope<'_>,
) -> sqlx::Result<Option<Workflow>> {
    sqlx::query_as!(Workflow,
        r#"SELECT id AS "id: WorkflowId", title, draft, revision, active_version, paused FROM workflows WHERE account_id = $1 AND project_id = $2 AND id = $3 FOR UPDATE"#,
        scope.account.as_str(), scope.project.as_str(), scope.workflow.as_str()
    )
    .fetch_optional(exec)
    .await
}

/// Admission holds this workflow row FOR NO KEY UPDATE through commit.
/// Concurrent receipt readers may share a lock. Read the actual receipt in
/// a subsequent READ COMMITTED statement, after any admitting writer finishes.
pub async fn lock_receipt_scope(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    scope: Scope<'_>,
) -> sqlx::Result<bool> {
    let found = sqlx::query_scalar!(
        r#"SELECT true AS "found!" FROM workflows
           WHERE account_id = $1 AND project_id = $2 AND id = $3 FOR SHARE"#,
        scope.account.as_str(), scope.project.as_str(), scope.workflow.as_str()
    ).fetch_optional(&mut **tx).await?;
    Ok(found.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflows::{create_workflow, NewWorkflow};
    use ids::{AccountId, GatewayProjectId};

    #[tokio::test]
    async fn receipt_reads_share_a_scope_but_wait_for_an_admission() {
        let pool = db::test_fixtures::create_test_pool().await;
        let account = AccountId::generate();
        let project = GatewayProjectId::generate();
        let workflow = WorkflowId::generate();
        let scope = Scope { account: &account, project: &project, workflow: &workflow };
        let mut setup = pool.begin().await.unwrap();
        sqlx::query("INSERT INTO accounts (id, placeholder_business_name, status) VALUES ($1, 'receipt', 'active')")
            .bind(account.as_str()).execute(&mut *setup).await.unwrap();
        sqlx::query("INSERT INTO gateway_projects (id, account_id, name) VALUES ($1, $2, 'receipt')")
            .bind(project.as_str()).bind(account.as_str()).execute(&mut *setup).await.unwrap();
        create_workflow(&mut *setup, NewWorkflow {
            scope, title: "receipt", draft: &serde_json::json!({}), actor: "fixture"
        }).await.unwrap();
        setup.commit().await.unwrap();
        let mut writer = pool.begin().await.unwrap();
        sqlx::query("SELECT id FROM workflows WHERE id = $1 FOR NO KEY UPDATE")
            .bind(workflow.as_str()).fetch_one(&mut *writer).await.unwrap();
        let mut blocked = pool.begin().await.unwrap();
        sqlx::query("SET LOCAL lock_timeout = '100ms'").execute(&mut *blocked).await.unwrap();
        let other = Scope { project: &GatewayProjectId::generate(), ..scope };
        assert!(!lock_receipt_scope(&mut blocked, other).await.unwrap());
        let error = lock_receipt_scope(&mut blocked, scope).await.unwrap_err();
        assert_eq!(error.as_database_error().unwrap().code().as_deref(), Some("55P03"));
        blocked.rollback().await.unwrap();
        writer.rollback().await.unwrap();
        let mut first = pool.begin().await.unwrap();
        let mut second = pool.begin().await.unwrap();
        sqlx::query("SET LOCAL lock_timeout = '1s'").execute(&mut *second).await.unwrap();
        assert!(lock_receipt_scope(&mut first, scope).await.unwrap());
        assert!(lock_receipt_scope(&mut second, scope).await.unwrap());
        second.rollback().await.unwrap();
        first.rollback().await.unwrap();
    }
}
