use std::net::IpAddr;

use ids::{AccountId, GatewayPrincipalId, GatewayProjectId, GatewayProjectKeyId};
use sqlx::PgExecutor;

use super::CredentialScope;

pub async fn find_credential<'e, E: PgExecutor<'e>>(
    exec: E,
    hash: &str,
) -> sqlx::Result<Option<CredentialScope>> {
    Ok(find_credential_with_network(exec, hash, None).await?.map(|(key, _)| key))
}

/// Check the key and source against one live account snapshot. Keep a network
/// denial distinct from an unknown credential so callers can return 403 vs 401.
pub async fn find_credential_with_network<'e, E: PgExecutor<'e>>(
    exec: E,
    hash: &str,
    source: Option<IpAddr>,
) -> sqlx::Result<Option<(CredentialScope, bool)>> {
    let row = sqlx::query!(
        r#"SELECT k.id AS "key_id: GatewayProjectKeyId",
             p.account_id AS "account_id: AccountId", p.project_id AS "project_id: GatewayProjectId",
             p.id AS "principal_id: GatewayPrincipalId", p.scopes, p.client_ref,
             p.name AS label, k.created_at, k.expires_at,
             (cardinality(a.gateway_key_networks) = 0
               OR coalesce($2::text::inet <<= ANY(a.gateway_key_networks), false)) AS "allowed!"
           FROM gateway_project_keys k JOIN gateway_service_principals p
             ON p.account_id = k.account_id AND p.project_id = k.project_id AND p.id = k.principal_id
           JOIN accounts a ON a.id = k.account_id
           WHERE k.key_hash = $1 AND k.revoked_at IS NULL AND p.revoked_at IS NULL AND k.expires_at > now()
             AND a.status = 'active' AND a.deleted_at IS NULL
             AND public.gateway_key_lifetime_permits(a.gateway_key_lifetime_days, k.created_at, k.expires_at)"#,
        hash, source.map(|ip| ip.to_string()),
    ).fetch_optional(exec).await?;
    Ok(row.map(|row| (CredentialScope {
        key_id: row.key_id,
        account_id: row.account_id,
        project_id: row.project_id,
        principal_id: row.principal_id,
        scopes: row.scopes,
        client_ref: row.client_ref,
        label: row.label,
        created_at: row.created_at,
        expires_at: row.expires_at,
    }, row.allowed)))
}
