use std::{collections::BTreeMap, sync::Arc};

use axum::{extract::{Request, State}, middleware::Next, response::Response};
use chrono::{DateTime, Utc};
use db_queries::gateway_requests::RequestScope;
use ids::{AccountId, GatewayProjectId};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::provider_access::CatalogAccess;
use crate::error::ApiError;

const MEDIA: &str = "rehearsal/connector_queue/rehearsal-media";
const CHAT: &str = "rehearsal/openai_compatible_chat/rehearsal-chat";
const TENANT: &str = "TokenCraft synthetic rehearsal";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Scope {
    pub(super) account_id: AccountId,
    pub(super) project_id: GatewayProjectId,
    pub(super) expires_at: DateTime<Utc>,
}

impl Scope {
    pub(super) fn load(access: &BTreeMap<String, CatalogAccess>) -> anyhow::Result<Option<Arc<Self>>> {
        let scope = match Self::from_env()? {
            Some(scope) => scope,
            None => {
                anyhow::ensure!(!access.contains_key(CHAT) && !access.contains_key(MEDIA),
                    "synthetic catalog requires a configured rehearsal scope");
                return Ok(None);
            }
        };
        for id in [CHAT, MEDIA] {
            anyhow::ensure!(access.get(id).is_some_and(|entry| {
                entry.account == scope.account_id && entry.projects.as_ref()
                    .is_some_and(|projects| projects.len() == 1 && projects.contains(&scope.project_id))
            }), "synthetic provider bindings must match the rehearsal project");
        }
        Ok(Some(Arc::new(scope)))
    }

    pub(super) fn from_env() -> anyhow::Result<Option<Self>> {
        let raw = match std::env::var("TOKENCRAFT_REHEARSAL_SCOPE") {
            Ok(raw) => raw,
            Err(std::env::VarError::NotPresent) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let scope: Self = serde_json::from_str(&raw)?;
        anyhow::ensure!(super::features::private_features_disabled(),
            "rehearsal requires global BYOK and Workflows to remain disabled");
        anyhow::ensure!(scope.expires_at <= Utc::now() + chrono::Duration::hours(4),
            "rehearsal scope must expire within four hours");
        Ok(Some(scope))
    }

    pub(super) fn provider_binding_digest(&self, binding: &str) -> String {
        // Neighboring rehearsal containers can overlap during a rollout. Scope
        // their claims before a worker acquires a lease on another tenant's job.
        super::catalog::digest(format!(
            "rehearsal-provider/v1/{}/{}/{binding}", self.account_id, self.project_id,
        ))
    }
}

#[cfg(test)]
mod binding_tests {
    use super::*;

    #[test]
    fn provider_claim_identity_is_stable_within_one_scope_only() {
        let mut scope = Scope {
            account_id: AccountId::generate(),
            project_id: GatewayProjectId::generate(),
            expires_at: Utc::now(),
        };
        let chat = scope.provider_binding_digest("chat-binding");
        let media = scope.provider_binding_digest("media-binding");
        assert_ne!(chat, media);
        scope.expires_at += chrono::Duration::minutes(5);
        assert_eq!(chat, scope.provider_binding_digest("chat-binding"));
        assert_eq!(media, scope.provider_binding_digest("media-binding"));
        scope.project_id = GatewayProjectId::generate();
        assert_ne!(chat, scope.provider_binding_digest("chat-binding"));
        assert_ne!(media, scope.provider_binding_digest("media-binding"));
    }
}

pub(super) fn allow_connection(
    access: &BTreeMap<String, CatalogAccess>, connection: &str, scope: RequestScope<'_>,
) -> bool {
    let synthetic = matches!(connection, CHAT | MEDIA);
    if synthetic {
        return access.get(connection).is_some_and(|entry| {
            &entry.account == scope.account && entry.projects.as_ref()
                .is_some_and(|projects| projects.len() == 1 && projects.contains(scope.project))
        });
    }
    // The dedicated synthetic tenant must have no route to a real provider.
    [CHAT, MEDIA].iter().all(|id| access.get(*id).is_none_or(|entry| &entry.account != scope.account))
}

pub(super) async fn workflow_scope(
    State(scope): State<Arc<Scope>>, request: Request, next: Next,
) -> Result<Response, ApiError> {
    let project = request.uri().path().strip_prefix("/v1/projects/")
        .and_then(|path| path.split_once('/')).map(|(project, _)| project);
    if project != Some(scope.project_id.as_str()) || scope.expires_at <= Utc::now() {
        return Err(ApiError::NotFound("workflows are unavailable".into()));
    }
    // The workflow handlers still authorize the caller against the project and account.
    Ok(next.run(request).await)
}

pub(crate) async fn command(mut args: impl Iterator<Item = std::ffi::OsString>) -> anyhow::Result<()> {
    let operation = args.next().and_then(|name| name.into_string().ok());
    anyhow::ensure!(args.next().is_none(), "usage: api-gateway rehearsal <scope|provision|provision-fanout|audit|retire>");
    if operation.as_deref() == Some("scope") {
        println!("{}", serde_json::to_string(&Scope {
            account_id: AccountId::generate(),
            project_id: GatewayProjectId::generate(),
            expires_at: Utc::now() + chrono::Duration::hours(3),
        })?);
        return Ok(());
    }
    let scope = Scope::from_env()?.ok_or_else(|| anyhow::anyhow!("rehearsal scope is required"))?;
    let pool = db::connect(&std::env::var("DATABASE_URL")?).await?;
    match operation.as_deref() {
        Some("provision") => provision(&pool, &scope, false).await,
        Some("provision-fanout") => provision(&pool, &scope, true).await,
        Some("audit") => audit(&pool, &scope).await,
        Some("retire") => retire(&pool, &scope).await,
        _ => anyhow::bail!("usage: api-gateway rehearsal <scope|provision|provision-fanout|audit|retire>"),
    }
}

async fn provision(pool: &db::PgPool, scope: &Scope, provider_fanout: bool) -> anyhow::Result<()> {
    use db_queries::gateway_projects::{self, NewPrincipal};
    use ids::GatewayPrincipalId;

    anyhow::ensure!(scope.expires_at > Utc::now(), "rehearsal scope has expired");
    let mut tx = pool.begin().await?;
    sqlx::query!(
        "INSERT INTO accounts (id, name, placeholder_business_name, status) VALUES ($1, $2, $2, 'active')",
        scope.account_id.as_str(), TENANT,
    ).execute(&mut *tx).await?;
    gateway_projects::create_project(&mut *tx, &scope.account_id, &scope.project_id, TENANT).await?;
    sqlx::query!(
        "INSERT INTO gateway_submission_limits (account_id, requests_per_minute, credit) VALUES ($1, 6000, 60000000000)",
        scope.account_id.as_str(),
    ).execute(&mut *tx).await?;
    let principal = GatewayPrincipalId::generate();
    gateway_projects::create_principal(&mut *tx, NewPrincipal {
        id: &principal, account: &scope.account_id, project: &scope.project_id, name: TENANT,
        scopes: &["requests:submit".into(), "requests:read".into(), "usage:read".into()], client_ref: None,
    }).await?;
    let key = super::project_keys::issue_until(
        &mut tx, &scope.account_id, &scope.project_id, principal, scope.expires_at,
    ).await.map_err(|error| anyhow::anyhow!("{}", error.code()))?;
    let workflows = super::workflows::provision_rehearsal(&mut tx, scope, provider_fanout).await?;
    let mut credentials = json!({ "scope": scope, "project_key": key.token, "workflow": workflows[0] });
    if provider_fanout {
        credentials["workflows"] = json!(workflows);
    }
    tx.commit().await?;
    println!("{credentials}");
    Ok(())
}

async fn verify_tenant(pool: &db::PgPool, scope: &Scope) -> anyhow::Result<()> {
    let owned: bool = sqlx::query_scalar!(
        "SELECT EXISTS (SELECT 1 FROM accounts a JOIN gateway_projects p ON p.account_id = a.id
          WHERE a.id = $1 AND p.id = $2 AND a.name = $3 AND p.name = $3) AS \"owned!\"",
        scope.account_id.as_str(), scope.project_id.as_str(), TENANT,
    ).fetch_one(pool).await?;
    anyhow::ensure!(owned, "configured scope is not the dedicated synthetic tenant");
    Ok(())
}

async fn audit(pool: &db::PgPool, scope: &Scope) -> anyhow::Result<()> {
    use tokio_stream::StreamExt;

    verify_tenant(pool, scope).await?;
    let mut rows = sqlx::query_scalar!(
        r#"SELECT jsonb_build_object('kind','inference','id',id,'digest',idempotency_digest,
                  'pending',num_nonnulls(succeeded_at,failed_at,canceled_at,uncertain_at) = 0,
                  'uncertain',uncertain_at IS NOT NULL,'succeeded',succeeded_at IS NOT NULL) AS "row!: Value"
            FROM gateway_requests WHERE account_id = $1 AND project_id = $2
           UNION ALL
           SELECT jsonb_build_object('kind','workflow','id',id,'digest',idempotency_digest,
                  'pending',status IN ('queued','running','reconciling','awaiting_review'),
                  'uncertain',false,'succeeded',status = 'succeeded')
            FROM workflow_runs WHERE account_id = $1 AND project_id = $2"#,
        scope.account_id.as_str(), scope.project_id.as_str(),
    ).fetch(pool);
    while let Some(row) = rows.next().await {
        println!("{}", row?);
    }
    Ok(())
}

async fn retire(pool: &db::PgPool, scope: &Scope) -> anyhow::Result<()> {
    verify_tenant(pool, scope).await?;
    let mut tx = pool.begin().await?;
    db_queries::gateway_routing_policies::lock_for_update(&mut *tx, &scope.account_id).await?;
    let pending: bool = sqlx::query_scalar!(
        "SELECT EXISTS (SELECT 1 FROM gateway_requests WHERE account_id = $1 AND project_id = $2
                AND num_nonnulls(succeeded_at,failed_at,canceled_at,uncertain_at) = 0)
            OR EXISTS (SELECT 1 FROM workflow_runs WHERE account_id = $1 AND project_id = $2
                AND status IN ('queued','running','reconciling','awaiting_review')) AS \"pending!\"",
        scope.account_id.as_str(), scope.project_id.as_str(),
    ).fetch_one(&mut *tx).await?;
    anyhow::ensure!(!pending, "rehearsal receipts must drain before retiring the tenant");
    sqlx::query!("UPDATE accounts SET status = 'closed', updated_at = now() WHERE id = $1 AND name = $2",
        scope.account_id.as_str(), TENANT,
    ).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(())
}
