use sqlx::PgExecutor;

use super::RequestScope;

pub struct Route {
    pub offer_id: String,
    pub provider: String,
    pub binding_digest: String,
    pub upstream_model: String,
    pub concrete_model: Option<String>,
}

pub async fn get<'e>(
    exec: impl PgExecutor<'e>,
    scope: RequestScope<'_>,
    credential: &str,
    digest: &str,
) -> sqlx::Result<Option<Route>> {
    sqlx::query_as!(
        Route,
        r#"SELECT route.offer_id, route.provider, route.binding_digest, route.upstream_model,
                  receipt.model AS "concrete_model?"
           FROM gateway_chat_session_routes route
           LEFT JOIN gateway_requests receipt ON receipt.id = route.successful_request_id
             AND receipt.account_id = route.account_id AND receipt.project_id = route.project_id
             AND receipt.client_ref IS NOT DISTINCT FROM route.client_ref
             AND receipt.admitting_key_id = route.credential_id AND receipt.succeeded_at = route.succeeded_at
           WHERE (route.account_id, route.project_id, route.credential_id, route.session_digest) = ($1, $2, $3, $4)
             AND route.client_ref IS NOT DISTINCT FROM $5 AND route.expires_at > statement_timestamp()"#,
        scope.account.as_str(), scope.project.as_str(), credential, digest, scope.client_ref,
    )
    .fetch_optional(exec)
    .await
}

pub async fn prune<'e>(exec: impl PgExecutor<'e>) -> sqlx::Result<()> {
    sqlx::query!(
        "DELETE FROM gateway_chat_session_routes r USING (
            SELECT account_id, project_id, session_digest FROM gateway_chat_session_routes
            WHERE expires_at <= statement_timestamp() ORDER BY expires_at LIMIT 512
            FOR UPDATE SKIP LOCKED
         ) expired WHERE (r.account_id, r.project_id, r.session_digest) =
                         (expired.account_id, expired.project_id, expired.session_digest)",
    )
    .execute(exec)
    .await?;
    Ok(())
}
