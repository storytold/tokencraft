use ids::{AccountId, GatewayProjectId, UserId};
use sqlx::PgExecutor;

pub struct PersonalProject {
    pub user: UserId,
    pub account: AccountId,
    pub project: GatewayProjectId,
    pub subject: String,
}

/// Require an active, linked, sole owner and their default project. Never choose
/// among ambiguous accounts or infer a payment identity from project membership.
pub async fn personal_project<'e>(
    exec: impl PgExecutor<'e>,
    subject: Option<&str>,
    project: Option<&GatewayProjectId>,
) -> sqlx::Result<Option<PersonalProject>> {
    if subject.is_none() && project.is_none() {
        return Ok(None);
    }
    let mut rows = sqlx::query_as!(
        PersonalProject,
        r#"SELECT u.id AS "user: UserId", a.id AS "account: AccountId",
                  p.id AS "project: GatewayProjectId", s.provider_user_id AS "subject"
           FROM user_sso_connections s
           JOIN users u ON u.id = s.user_id AND u.deleted_at IS NULL
           JOIN craft_identity_accounts i ON i.user_id = u.id
           JOIN account_members m ON m.user_id = u.id AND m.role = 'owner'
           JOIN accounts a ON a.id = m.account_id AND a.deleted_at IS NULL AND a.status = 'active'
           JOIN gateway_projects p ON p.account_id = a.id AND p.is_default
           WHERE s.provider = 'artcraft' AND ($1::text IS NULL OR s.provider_user_id = $1)
             AND ($2::text IS NULL OR p.id = $2)
             AND NOT EXISTS (SELECT 1 FROM account_members other
                             WHERE other.account_id = a.id AND other.user_id <> u.id)
           LIMIT 2"#,
        subject, project.map(GatewayProjectId::as_str),
    ).fetch_all(exec).await?;
    Ok(if rows.len() == 1 { rows.pop() } else { None })
}

/// Only the direct owner may authorize the newly issued credential. Another
/// token for the same service principal does not inherit this grant.
pub async fn authorize_wallet_key(
    conn: &mut sqlx::PgConnection,
    id: &ids::GatewayProjectKeyId,
    owner: &PersonalProject,
) -> sqlx::Result<bool> {
    let result = sqlx::query!(
        r#"INSERT INTO gateway_wallet_key_grants(key_id, user_id, linked_subject)
           SELECT id, $2, $3 FROM gateway_project_keys
           WHERE id = $1 AND project_id = $4 AND account_id = $5
             AND budget_limit_usd_nanos > 0 AND revoked_at IS NULL AND expires_at > now()"#,
        id.as_str(), owner.user.as_str(), owner.subject, owner.project.as_str(), owner.account.as_str()
    ).execute(conn).await?;
    Ok(result.rows_affected() == 1)
}

/// A lost link or a cleared budget suspends further spending.
pub async fn wallet_key_current(
    conn: &mut sqlx::PgConnection,
    id: &ids::GatewayProjectKeyId,
    owner: &PersonalProject,
) -> sqlx::Result<bool> {
    sqlx::query_scalar!(
        r#"SELECT EXISTS (
           SELECT 1 FROM gateway_wallet_key_grants g
           JOIN gateway_project_keys k ON k.id = g.key_id
           WHERE g.key_id = $1 AND g.user_id = $2 AND g.linked_subject = $3
             AND k.project_id = $4 AND k.account_id = $5 AND k.budget_limit_usd_nanos > 0
             AND k.revoked_at IS NULL AND k.expires_at > clock_timestamp()
        ) AS "current!""#,
        id.as_str(), owner.user.as_str(), owner.subject, owner.project.as_str(), owner.account.as_str()
    ).fetch_one(conn).await
}
