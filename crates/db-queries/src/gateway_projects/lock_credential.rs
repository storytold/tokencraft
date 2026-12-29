use std::net::IpAddr;

use chrono::Utc;
use ids::{GatewayPrincipalId, GatewayProjectKeyId};
use sqlx::{Postgres, Transaction};

use crate::gateway_requests::RequestScope;

pub struct LockedCredential {
    pub source_allowed: bool,
    pub retry_after: i64,
}

/// Hold the exact key and principal after checking their current scope. The
/// caller holds the account, so its network policy is stable through commit.
pub async fn lock_credential(
    tx: &mut Transaction<'_, Postgres>,
    scope: RequestScope<'_>,
    key: &GatewayProjectKeyId,
    principal: &GatewayPrincipalId,
    permission: &str,
    source: Option<IpAddr>,
    debit_submission: bool,
) -> sqlx::Result<Option<LockedCredential>> {
    let credential = sqlx::query!(
        r#"SELECT expires_at AS "expires_at!", source_allowed AS "source_allowed!", retry_after AS "retry_after!"
           FROM public.gateway_lock_project_credential($1, $2, $3, $4, $5, $6, $7::text::inet, $8)"#,
        scope.account.as_str(),
        scope.project.as_str(),
        scope.client_ref,
        principal.as_str(),
        key.as_str(),
        permission,
        source.map(|ip| ip.to_string()),
        debit_submission,
    )
    .fetch_optional(&mut **tx)
    .await?;
    Ok(credential.filter(|row| row.expires_at > Utc::now()).map(|row| LockedCredential {
        source_allowed: row.source_allowed,
        retry_after: row.retry_after,
    }))
}
