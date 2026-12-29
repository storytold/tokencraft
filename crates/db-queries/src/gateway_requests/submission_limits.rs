use std::net::IpAddr;

use chrono::{DateTime, Utc};
use ids::{AccountId, GatewayRequestId, UserId, WorkflowRunId};
use sqlx::{PgConnection, PgPool};

use super::RequestScope;

#[derive(sqlx::FromRow)]
pub struct Limit {
    pub requests_per_minute: i32,
    pub burst: i32,
    pub next_self_service_limit: Option<i32>,
    pub next_self_service_at: Option<DateTime<Utc>>,
    pub operator_managed: bool,
}

pub async fn get(pool: &PgPool, account: &AccountId) -> sqlx::Result<Limit> {
    sqlx::query_as("SELECT * FROM gateway_submission_limit($1)")
        .bind(account.as_str())
        .fetch_one(pool)
        .await
}

pub async fn consume(conn: &mut PgConnection, account: &AccountId) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT gateway_consume_submission_credit($1)")
        .bind(account.as_str())
        .fetch_one(conn)
        .await
}

/// A missing result means the parent lease ended. Roll back this admission.
pub async fn consume_workflow_child(
    conn: &mut PgConnection,
    scope: RequestScope<'_>,
    run: &WorkflowRunId,
    lease: i64,
) -> sqlx::Result<Option<i64>> {
    sqlx::query_scalar!(
        r#"SELECT public.gateway_consume_workflow_child_credit($1, $2, $3, $4, $5) AS "retry_after?""#,
        scope.account.as_str(), scope.project.as_str(), scope.client_ref, run.as_str(), lease,
    ).fetch_one(conn).await
}

pub enum RequestCredit {
    ProjectKey(Option<IpAddr>),
    WorkflowChild(i64),
}

impl RequestCredit {
    pub(super) fn staging_fields(self) -> (&'static str, Option<String>, Option<i64>) {
        match self {
            Self::ProjectKey(source) => ("project_key", source.map(|ip| ip.to_string()), None),
            Self::WorkflowChild(lease) => ("workflow_child", None, Some(lease)),
        }
    }
}

pub async fn stage_request_credit(
    conn: &mut PgConnection,
    request: &GatewayRequestId,
    client_ref: Option<&str>,
    deadline: Option<DateTime<Utc>>,
    credit: RequestCredit,
) -> sqlx::Result<()> {
    let (kind, source, lease) = credit.staging_fields();
    sqlx::query("SELECT public.gateway_stage_submission_credit($1,$2,$3,NULL,$4::text::inet,$5,$6,false)")
        .bind(request.as_str())
        .bind(kind)
        .bind(client_ref)
        .bind(source)
        .bind(lease)
        .bind(deadline)
        .execute(conn)
        .await?;
    Ok(())
}

pub async fn increase(
    pool: &PgPool,
    account: &AccountId,
    user: &UserId,
    expected: i32,
    requested: i32,
) -> sqlx::Result<String> {
    sqlx::query_scalar("SELECT gateway_increase_submission_limit($1, $2, $3, $4)")
        .bind(account.as_str())
        .bind(user.as_str())
        .bind(expected)
        .bind(requested)
        .fetch_one(pool)
        .await
}
