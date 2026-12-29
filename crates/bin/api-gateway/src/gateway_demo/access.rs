use std::str::FromStr;

use axum::{
    async_trait,
    extract::FromRequestParts,
    http::{request::Parts, HeaderMap},
};
use db_queries::{
    api_keys, gateway_routing_policies, ApiKey,
    gateway_projects::{self, CredentialScope, ProjectAccess, ProjectFilter},
    gateway_requests::RequestScope,
};
use enums::MemberRole;
use ids::{AccountId, ApiKeyId, GatewayPrincipalId, GatewayProjectId, GatewayProjectKeyId, UserId};
use serde::{Deserialize, Serialize};

use super::{
    read_capacity::{key_statement, scope_read, CredentialRead},
    requests::validate_client_ref,
    write_capacity::WriteKind,
};
use crate::{
    auth::service::sha256_hex,
    authz::lock_account_role,
    error::{ApiError, ApiResult},
    middleware::{api_caller::{presented_key, PresentedKey}, key_network, AuthContext, Caller},
    state::AppState,
};

mod mutation;
use mutation::Authority;
pub(super) use mutation::{
    lock_browser_account_admin, lock_browser_account_write, lock_browser_project, lock_browser_session, lock_browser_subject,
    lock_staff, recheck_browser_account_admin, recheck_staff,
};

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum Permission {
    #[serde(rename = "requests:read")]
    ReadRequests,
    #[serde(rename = "requests:submit")]
    SubmitRequests,
    #[serde(rename = "requests:cancel")]
    CancelRequests,
    #[serde(rename = "usage:read")]
    ReadUsage,
    #[serde(rename = "exports:read")]
    ReadExports,
}

impl Permission {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadRequests => "requests:read",
            Self::SubmitRequests => "requests:submit",
            Self::CancelRequests => "requests:cancel",
            Self::ReadUsage => "usage:read",
            Self::ReadExports => "exports:read",
        }
    }
}

pub enum GatewayCaller {
    Account(Caller),
    Project(CredentialScope),
}

impl GatewayCaller {
    pub(super) async fn authenticate(headers: &HeaderMap, state: &AppState) -> ApiResult<Self> {
        let key = presented_key(headers)?;
        if let Some(PresentedKey::Project(token)) = key {
            let hash = sha256_hex(token);
            if let Some(pool) = state.gateway_read_pool.as_ref() {
                let key = pool.project_scope(hash, key_network::source()).await?
                    .ok_or_else(|| ApiError::Unauthorized("invalid project credential".into()))?;
                key_network::require_allowed(key.source_allowed)?;
                return Ok(Self::Project(key));
            }
            return key_statement(None, &state.pool, CredentialRead::ProjectKey, async |connection| {
                Ok(Self::Project(project_credential_on(connection, &hash).await?))
            }).await;
        }
        Ok(Self::Account(Caller::from_key(key, headers, state).await?))
    }
}

pub(super) async fn project_credential_on(
    connection: &mut sqlx::PgConnection, hash: &str,
) -> ApiResult<CredentialScope> {
    let key = gateway_projects::find_credential_for_source(connection, hash, key_network::source())
        .await?
        .ok_or_else(|| ApiError::Unauthorized("invalid project credential".into()))?;
    key_network::require_allowed(key.source_allowed)?;
    Ok(key)
}

#[async_trait]
impl FromRequestParts<AppState> for GatewayCaller {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> ApiResult<Self> {
        Self::authenticate(&parts.headers, state).await
    }
}

#[derive(Default, Deserialize, utoipa::IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub struct ScopeQuery {
    /// Account ID for session callers. A bearer key already carries its account.
    pub account_id: Option<String>,
    /// Project ID. Sessions without this value use their account's default project.
    pub project_id: Option<String>,
}

pub struct Access {
    account: AccountId,
    project: GatewayProjectId,
    pub actor_id: String,
    pub(super) admitting_key_id: Option<String>,
    client_ref: Option<String>,
    authority: Authority,
    pub(super) can_read_requests: bool,
    pub(super) can_restore_content: bool,
}

impl Access {
    pub(super) fn is_session(&self) -> bool {
        matches!(self.authority, Authority::Session { .. })
    }

    pub(super) fn can_fund_shared_wallet(&self) -> bool {
        matches!(self.authority, Authority::Session { impersonating: false, .. })
    }

    pub(super) fn budget_credential(&self) -> Option<gateway_projects::credential_budget::Credential<'_>> {
        use gateway_projects::credential_budget::Credential;
        match &self.authority {
            Authority::ProjectKey { key, .. } => Some(Credential::Project(&self.project, key)),
            Authority::AccountKey(key) => Some(Credential::Account(key)),
            _ => None,
        }
    }

    pub(super) fn workflow(scope: RequestScope<'_>, actor_id: String) -> Self {
        Self {
            account: scope.account.clone(),
            project: scope.project.clone(),
            actor_id,
            admitting_key_id: None,
            client_ref: scope.client_ref.map(str::to_owned),
            authority: Authority::Workflow,
            can_read_requests: true,
            can_restore_content: false,
        }
    }

    pub(super) fn represents_workflow(&self, run: &ids::WorkflowRunId) -> bool {
        matches!(self.authority, Authority::Workflow) && self.actor_id == run.as_str()
            && self.admitting_key_id.is_none()
    }

    pub fn scope(&self) -> RequestScope<'_> {
        RequestScope {
            account: &self.account,
            project: &self.project,
            client_ref: self.client_ref.as_deref(),
        }
    }

    pub fn for_client<'a>(&'a self, client_ref: Option<&'a str>) -> ApiResult<RequestScope<'a>> {
        validate_client_ref(client_ref)?;
        let mut scope = self.scope();
        if let (Some(bound), Some(requested)) = (scope.client_ref, client_ref) {
            if bound != requested {
                return Err(ApiError::NotFound("client not found".into()));
            }
        }
        scope.client_ref = scope.client_ref.or(client_ref);
        Ok(scope)
    }

    pub(super) fn confirm_read_scope(&self, expected: RequestScope<'_>) -> ApiResult<()> {
        let visible = self.for_client(expected.client_ref)?;
        if visible.account != expected.account
            || visible.project != expected.project
            || visible.client_ref != expected.client_ref
        {
            return Err(ApiError::NotFound("request scope is unavailable".into()));
        }
        Ok(())
    }
}

pub(super) fn validate_key_filters(api_key_ref: Option<&str>, credential_id: Option<&str>) -> ApiResult<()> {
    if api_key_ref.is_some_and(|id| id.parse::<GatewayPrincipalId>().is_err() && id.parse::<ApiKeyId>().is_err()) {
        return Err(ApiError::BadRequest("invalid api_key_ref".into()));
    }
    if credential_id.is_some_and(|id| id.parse::<GatewayProjectKeyId>().is_err() && id.parse::<ApiKeyId>().is_err()) {
        return Err(ApiError::BadRequest("invalid credential_id".into()));
    }
    Ok(())
}

pub(super) struct ReadRecheck<'a> {
    pub state: &'a AppState,
    pub headers: HeaderMap,
}

impl ReadRecheck<'_> {
    pub async fn authorize(self, initial: RequestScope<'_>, permission: Permission) -> ApiResult<Access> {
        let caller = GatewayCaller::authenticate(&self.headers, self.state).await?;
        // Pin the original account and project while evaluating current permissions.
        let scope = ScopeQuery {
            account_id: Some(initial.account.as_str().to_owned()),
            project_id: Some(initial.project.as_str().to_owned()),
        };
        resolve(self.state, caller, scope, permission).await
    }

    pub(super) async fn confirm(self, scope: RequestScope<'_>, permission: Permission) -> ApiResult<()> {
        self.authorize(scope, permission).await?.confirm_read_scope(scope)
    }

    /// Reuse a bounded read snapshot for the credential and project checks so
    /// delivery can continue while an event publisher holds the project row.
    pub(super) async fn confirm_export(
        self,
        connection: &mut sqlx::PgConnection,
        scope: RequestScope<'_>,
    ) -> ApiResult<()> {
        let permission = Permission::ReadExports;
        let missing = || ApiError::NotFound("export scope is unavailable".into());
        let denied = || ApiError::Forbidden(format!("requires {}", permission.as_str()));
        let client_ref = match presented_key(&self.headers)? {
            Some(PresentedKey::Project(token)) => {
                let key = gateway_projects::find_credential_for_source(
                    &mut *connection, &sha256_hex(token), key_network::source(),
                ).await?.ok_or_else(|| ApiError::Unauthorized("invalid project credential".into()))?;
                if &key.account_id != scope.account || &key.project_id != scope.project {
                    return Err(missing());
                }
                if !key.scopes.iter().any(|value| value == permission.as_str()) {
                    return Err(denied());
                }
                key_network::require_allowed(key.source_allowed)?;
                key.client_ref
            }
            Some(PresentedKey::Account(_)) => return Err(denied()),
            None => {
                let auth = AuthContext::authenticate_on(&mut *connection, &self.headers, self.state).await?;
                let project = member_projects_on(
                    connection, &auth.user.id, scope.account, Some(scope.project), false,
                ).await.map_err(|error| match error {
                    ApiError::NotFound(_) => missing(),
                    other => other,
                })?
                .pop()
                .ok_or_else(missing)?;
                if !role_allows(&project.role, permission) {
                    return Err(denied());
                }
                project.client_ref
            }
        };
        if client_ref.is_some() && client_ref.as_deref() != scope.client_ref {
            return Err(missing());
        }
        Ok(())
    }

    pub(super) async fn confirm_quote(self, scope: RequestScope<'_>, require_request_read: bool) -> ApiResult<()> {
        let current = self.authorize(scope, Permission::SubmitRequests).await?;
        current.confirm_read_scope(scope)?;
        if require_request_read && !current.can_read_requests {
            return Err(ApiError::Forbidden("quote evidence requires requests:read".into()));
        }
        Ok(())
    }
}

pub async fn resolve(
    state: &AppState,
    caller: GatewayCaller,
    query: ScopeQuery,
    permission: Permission,
) -> ApiResult<Access> {
    let account = query
        .account_id
        .as_deref()
        .map(|id| parse_id(id, "account_id"))
        .transpose()?;
    let project = query
        .project_id
        .as_deref()
        .map(|id| parse_id(id, "project_id"))
        .transpose()?;
    let missing = || ApiError::NotFound("project not found".into());
    let denied = || ApiError::Forbidden(format!("requires {}", permission.as_str()));

    match caller {
        GatewayCaller::Project(key) => {
            if account.as_ref().is_some_and(|id| id != &key.account_id)
                || project.as_ref().is_some_and(|id| id != &key.project_id)
            {
                return Err(missing());
            }
            if !key.scopes.iter().any(|value| value == permission.as_str()) {
                return Err(denied());
            }
            let can_read_requests = key.scopes.iter().any(|scope| scope == Permission::ReadRequests.as_str());
            Ok(Access {
                can_read_requests,
                can_restore_content: false,
                account: key.account_id,
                project: key.project_id,
                actor_id: key.principal_id.as_str().to_owned(),
                admitting_key_id: Some(key.key_id.as_str().to_owned()),
                client_ref: key.client_ref,
                authority: Authority::ProjectKey { key: key.key_id, principal: key.principal_id },
            })
        }
        GatewayCaller::Account(Caller::Session(auth)) => {
            let account =
                account.ok_or_else(|| ApiError::BadRequest("account_id is required".into()))?;
            let mut entries = session_projects(
                &state.pool,
                &auth,
                &account,
                project.as_ref(),
                project.is_none(),
            )
            .await?;
            let entry = entries.pop().ok_or_else(missing)?;
            if !role_allows(&entry.role, permission) {
                return Err(denied());
            }
            Ok(Access {
                account,
                project: entry.id,
                actor_id: auth.user.id.as_str().to_owned(),
                admitting_key_id: None,
                client_ref: entry.client_ref,
                authority: Authority::Session {
                    impersonating: auth.is_impersonation(),
                    user: auth.user.id,
                    session: auth.session_id,
                    version: auth.user.session_version,
                },
                can_read_requests: role_allows(&entry.role, Permission::ReadRequests),
                can_restore_content: entry.role == "admin",
            })
        }
        GatewayCaller::Account(Caller::ApiKey(key)) => {
            if permission == Permission::ReadExports {
                return Err(denied());
            }
            if account.as_ref().is_some_and(|id| id != &key.account_id) {
                return Err(missing());
            }
            let entry = default_project(&state.pool, &key)
                .await?
                .filter(|entry| project.as_ref().is_none_or(|id| id == &entry.id))
                .ok_or_else(missing)?;
            Ok(Access {
                account: key.account_id,
                project: entry.id,
                actor_id: key.id.as_str().to_owned(),
                admitting_key_id: Some(key.id.as_str().to_owned()),
                client_ref: None,
                authority: Authority::AccountKey(key.id),
                can_read_requests: true,
                can_restore_content: false,
            })
        }
    }
}

async fn default_project(pool: &db::PgPool, key: &ApiKey) -> ApiResult<Option<ProjectAccess>> {
    let account = &key.account_id;
    let defaults = || ProjectFilter { default_only: true, ..Default::default() };
    let mut entries = scope_read(pool, async |connection| {
        Ok(gateway_projects::list_projects(connection, account, defaults()).await?)
    }).await?;
    if let Some(entry) = entries.pop() {
        return Ok(Some(entry));
    }
    let kind = WriteKind::DefaultProject;
    async {
        let invalid = || ApiError::Unauthorized("invalid API key".into());
        let mut write = kind.begin(pool, account).await?;
        let tx = write.transaction();
        if !gateway_routing_policies::lock_active_for_admission(&mut **tx, account).await? {
            return Err(invalid());
        }
        gateway_projects::ensure_default(&mut **tx, account).await?;
        let entry = gateway_projects::list_projects(&mut **tx, account, defaults()).await?
            .pop().ok_or_else(|| ApiError::NotFound("default project not found".into()))?;
        let scope = RequestScope { account, project: &entry.id, client_ref: None };
        if !api_keys::lock_gateway_key(tx, scope, &key.id).await? {
            return Err(invalid());
        }
        key_network::require(&mut **tx, account).await?;
        write.commit().await?;
        Ok(Some(entry))
    }.await.map_err(|error| kind.backpressure(error))
}

pub async fn session_projects(
    pool: &db::PgPool,
    auth: &AuthContext,
    account: &AccountId,
    project: Option<&GatewayProjectId>,
    default_only: bool,
) -> ApiResult<Vec<ProjectAccess>> {
    let entries = member_projects(pool, &auth.user.id, account, project, default_only).await?;
    if project.is_some() || entries.iter().any(|entry| entry.is_default) {
        return Ok(entries);
    }
    provision_session_default(pool, auth, account).await?;
    member_projects(pool, &auth.user.id, account, project, default_only).await
}

pub(super) async fn provision_session_default(
    pool: &db::PgPool,
    auth: &AuthContext,
    account: &AccountId,
) -> ApiResult<()> {
    let kind = WriteKind::DefaultProject;
    async {
        let mut write = kind.begin(pool, account).await?;
        let tx = write.transaction();
        lock_browser_subject(tx, auth, account).await?;
        gateway_projects::ensure_default(&mut **tx, account).await?;
        lock_account_role(tx, &auth.user.id, account, MemberRole::ALL).await?;
        lock_browser_session(tx, auth).await?;
        write.commit().await
    }.await.map_err(|error| kind.backpressure(error))
}

pub(super) fn role_allows(role: &str, permission: Permission) -> bool {
    match role {
        "admin" => true,
        "developer" => permission != Permission::ReadExports,
        "billing_viewer" => permission == Permission::ReadUsage,
        "client_viewer" => matches!(permission, Permission::ReadRequests | Permission::ReadUsage),
        _ => false,
    }
}

pub(super) async fn delegated(
    pool: &db::PgPool,
    grant: &db_queries::gateway_mcp::Grant,
    permission: Permission,
) -> ApiResult<Access> {
    if !grant.scopes.iter().any(|scope| scope == permission.as_str()) {
        return Err(ApiError::Forbidden(format!("requires {}", permission.as_str())));
    }
    let mut entries = member_projects(
        pool, &grant.user_id, &grant.account_id, Some(&grant.project_id), false,
    ).await?;
    let entry = entries.pop().ok_or_else(|| ApiError::NotFound("project not found".into()))?;
    if !role_allows(&entry.role, permission) {
        return Err(ApiError::Forbidden("current project role does not allow this action".into()));
    }
    if let (Some(granted), Some(current)) = (&grant.client_ref, &entry.client_ref) {
        if granted != current {
            return Err(ApiError::Forbidden("client scope changed; reconnect TokenCraft".into()));
        }
    }
    Ok(Access {
        account: grant.account_id.clone(),
        project: grant.project_id.clone(),
        actor_id: format!("mcp:{}:{}", grant.oauth_client_id, grant.user_id),
        admitting_key_id: None,
        client_ref: grant.client_ref.clone().or(entry.client_ref),
        authority: Authority::Delegated {
            user: grant.user_id.clone(), grant: grant.id.clone(), access_hash: grant.access_hash.clone(),
        },
        can_restore_content: false,
        can_read_requests: role_allows(&entry.role, Permission::ReadRequests)
            && grant.scopes.iter().any(|scope| scope == Permission::ReadRequests.as_str()),
    })
}

async fn member_projects(
    pool: &db::PgPool,
    user: &UserId,
    account: &AccountId,
    project: Option<&GatewayProjectId>,
    default_only: bool,
) -> ApiResult<Vec<ProjectAccess>> {
    scope_read(pool, async |connection| {
        member_projects_on(connection, user, account, project, default_only).await
    }).await
}

async fn member_projects_on(
    connection: &mut sqlx::PgConnection,
    user: &UserId,
    account: &AccountId,
    project: Option<&GatewayProjectId>,
    default_only: bool,
) -> ApiResult<Vec<ProjectAccess>> {
    gateway_projects::list_member_projects(connection, account, user, project, default_only)
        .await?
        .ok_or_else(|| ApiError::NotFound("account not found".into()))
}

pub fn parse_id<T: FromStr>(value: &str, name: &'static str) -> ApiResult<T> {
    value
        .parse()
        .map_err(|_| ApiError::BadRequest(format!("invalid {name}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_authority_must_cover_the_full_scope_of_a_history_page() {
        let account = AccountId::generate();
        let project = GatewayProjectId::generate();
        let other_project = GatewayProjectId::generate();
        let other_account = AccountId::generate();
        let whole = RequestScope { account: &account, project: &project, client_ref: None };
        let specific = RequestScope { client_ref: Some("client-a"), ..whole };
        let restricted = Access::workflow(specific, "fixture".into());
        let broad = Access::workflow(whole, "fixture".into());

        assert!(restricted.confirm_read_scope(specific).is_ok());
        assert!(broad.confirm_read_scope(specific).is_ok());
        assert!(broad.confirm_read_scope(whole).is_ok());
        for outside in [
            whole,
            RequestScope { client_ref: Some("client-b"), ..specific },
            RequestScope { project: &other_project, ..specific },
            RequestScope { account: &other_account, ..specific },
        ] {
            assert!(matches!(restricted.confirm_read_scope(outside), Err(ApiError::NotFound(_))));
        }
    }
}

#[tokio::test]
#[ignore = "requires the disposable FOUNDATION_TEST_DATABASE_URL fixture"]
async fn private_receipt_batch_rechecks_scope_after_the_wait() {
    use db_queries::gateway_requests::{lock_admission_key, AdmissionKey};
    use super::catalog::digest;
    use super::requests::recover_receipt_batch;
    use std::time::Duration;

    let pool = db::test_fixtures::create_test_pool().await;
    let account = AccountId::generate();
    let project = GatewayProjectId::generate();
    let principal = GatewayPrincipalId::generate();
    let key = GatewayProjectKeyId::generate();
    let hash = digest(key.as_str());
    sqlx::query("INSERT INTO accounts (id, placeholder_business_name, status) VALUES ($1, 'checks', 'active')")
        .bind(account.as_str()).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO gateway_projects (id, account_id, name) VALUES ($1, $2, 'checks')")
        .bind(project.as_str()).bind(account.as_str()).execute(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO gateway_service_principals (id, account_id, project_id, name, scopes, client_ref)
         VALUES ($1, $2, $3, 'checks', ARRAY['requests:read', 'requests:submit'], 'alpha')",
    ).bind(principal.as_str()).bind(account.as_str()).bind(project.as_str()).execute(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO gateway_project_keys (id, account_id, project_id, principal_id, key_prefix, key_hash, expires_at)
         VALUES ($1, $2, $3, $4, 'fixture', $5, now() + interval '1 hour')",
    ).bind(key.as_str()).bind(account.as_str()).bind(project.as_str()).bind(principal.as_str()).bind(&hash)
        .execute(&pool).await.unwrap();
    let credential = project_credential_on(&mut *pool.acquire().await.unwrap(), &hash).await.unwrap();
    let access = Access {
        account: credential.account_id,
        project: credential.project_id,
        actor_id: credential.principal_id.as_str().to_owned(),
        admitting_key_id: Some(credential.key_id.as_str().to_owned()),
        client_ref: credential.client_ref,
        authority: Authority::ProjectKey { key: credential.key_id, principal: credential.principal_id },
        can_read_requests: true,
        can_restore_content: false,
    };
    let keys = (0..super::requests::RECEIPT_KEY_LIMIT).map(|i| format!("check-key-{i}")).collect::<Vec<_>>();
    let joined = keys.join(",");
    let id = ids::GatewayRequestId::generate();
    let accepted = digest(keys.last().unwrap());
    sqlx::query(
        "INSERT INTO gateway_requests (id, account_id, project_id, actor_id, client_ref,
            idempotency_digest, intent_digest, model, offer_id, provider, quote, adapter, estimated_usd_nanos)
         VALUES ($1, $2, $3, $4, 'alpha', $5, $5, 'fixture', 'fixture', 'openai', '{}', 'openai_compatible_chat', 0)",
    ).bind(id.as_str()).bind(account.as_str()).bind(project.as_str()).bind(principal.as_str()).bind(&accepted)
        .execute(&pool).await.unwrap();
    sqlx::query("SELECT 1 /* before_individual_checks */").execute(&pool).await.unwrap();
    for (i, original) in keys.iter().enumerate() {
        let (single, _) = super::requests::recover_receipt(&pool, &access, original).await.unwrap();
        assert_eq!(single.map(|r| r.id), (i + 1 == keys.len()).then(|| id.clone()));
    }
    sqlx::query("SELECT 1 /* before_grouped_check */").execute(&pool).await.unwrap();
    let (result, _) = recover_receipt_batch(&pool, &access, &joined).await.unwrap();
    sqlx::query("SELECT 1 /* after_grouped_check */").execute(&pool).await.unwrap();
    let items = serde_json::to_value(result).unwrap();
    assert_eq!(items.as_array().unwrap().len(), keys.len());
    for (i, original) in keys.iter().enumerate() {
        assert_eq!(items[i]["key_sha256"], digest(original));
        assert!(!items.to_string().contains(original));
        if i + 1 == keys.len() {
            assert_eq!(items[i]["id"], id.as_str());
            assert_eq!(items[i]["status_url"], format!("/v1/requests/{id}"));
        } else {
            assert!(items[i]["id"].is_null() && items[i]["status_url"].is_null());
        }
    }
    let mut writer = pool.begin().await.unwrap();
    lock_admission_key(&mut writer, AdmissionKey {
        scope: access.scope(), actor_id: &access.actor_id, idempotency_digest: &accepted,
    }).await.unwrap();
    let (result, ()) = tokio::join!(recover_receipt_batch(&pool, &access, &joined), async {
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let waited: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory' AND NOT granted
                     AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
                ).fetch_one(&mut *writer).await.unwrap();
                if waited {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        sqlx::query("UPDATE gateway_project_keys SET revoked_at = now() WHERE id = $1")
            .bind(key.as_str()).execute(&mut *writer).await.unwrap();
        writer.commit().await.unwrap();
    });
    assert!(matches!(result, Err(ApiError::Unauthorized(_))));
}
