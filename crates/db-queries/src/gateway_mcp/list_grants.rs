use ids::{GatewayMcpGrantId, GatewayProjectId, UserId};
use sqlx::PgExecutor;

use super::Connection;

pub async fn list_grants<'e, E: PgExecutor<'e>>(
    exec: E, user: &UserId, resource: &str,
) -> sqlx::Result<Vec<Connection>> {
    sqlx::query_as!(
        Connection,
        r#"SELECT g.id AS "id: GatewayMcpGrantId", g.project_id AS "project_id: GatewayProjectId",
                  g.oauth_client_id, g.scopes
           FROM gateway_mcp_grants g
           JOIN users u ON u.id = g.user_id AND u.session_version = g.session_version
           WHERE g.user_id = $1 AND g.resource = $2 AND g.revoked_at IS NULL AND g.expires_at > now()
             AND u.deleted_at IS NULL AND (g.access_hash IS NOT NULL OR g.code_expires_at > now())
             AND NOT EXISTS (SELECT 1 FROM craft_identity_accounts link
                             WHERE link.user_id = g.user_id AND link.linked_at >= g.created_at)
           ORDER BY g.created_at DESC"#,
        user.as_str(), resource,
    ).fetch_all(exec).await
}
