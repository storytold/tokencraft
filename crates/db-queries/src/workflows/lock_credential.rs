use std::net::IpAddr;

use chrono::{DateTime, Utc};
use ids::{WorkflowAppId, WorkflowKeyId};
use sqlx::{Postgres, Transaction};

use super::Scope;

pub struct LockedCredential {
    pub scopes: Vec<String>,
    pub source_allowed: bool,
    pub retry_after: i64,
}

impl LockedCredential {
    pub(super) fn current(
        expires_at: DateTime<Utc>, scopes: Vec<String>, source_allowed: bool, retry_after: i64,
    ) -> Option<Self> {
        (expires_at > Utc::now()).then_some(Self { scopes, source_allowed, retry_after })
    }
}

/// Hold the exact workflow credential through commit. The caller holds the active account.
pub async fn lock_credential(
    tx: &mut Transaction<'_, Postgres>,
    scope: Scope<'_>,
    app: &WorkflowAppId,
    key: &WorkflowKeyId,
    source: Option<IpAddr>,
    debit_submission: bool,
) -> sqlx::Result<Option<LockedCredential>> {
    let credential = sqlx::query!(
        r#"SELECT expires_at AS "expires_at!", scopes AS "scopes!",
                  source_allowed AS "source_allowed!", retry_after AS "retry_after!"
           FROM public.gateway_lock_workflow_credential($1, $2, $3, $4, $5, $6::text::inet, $7)"#,
        scope.account.as_str(),
        scope.project.as_str(),
        scope.workflow.as_str(),
        app.as_str(),
        key.as_str(),
        source.map(|ip| ip.to_string()),
        debit_submission,
    )
    .fetch_optional(&mut **tx)
    .await?;
    Ok(credential.and_then(|row| LockedCredential::current(
        row.expires_at, row.scopes, row.source_allowed, row.retry_after,
    )))
}
