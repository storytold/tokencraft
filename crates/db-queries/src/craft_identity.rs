use chrono::{DateTime, Utc};
use ids::{SessionId, UserId};
use sqlx::PgExecutor;

pub async fn on_writer<'e>(exec: impl PgExecutor<'e>) -> sqlx::Result<bool> {
  sqlx::query_scalar("SELECT NOT pg_is_in_recovery()")
    .fetch_one(exec)
    .await
}

pub async fn has_account<'e>(exec: impl PgExecutor<'e>, user: &UserId) -> sqlx::Result<bool> {
  sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM craft_identity_accounts WHERE user_id = $1)")
    .bind(user.as_str())
    .fetch_one(exec)
    .await
}

pub async fn record_account<'e>(exec: impl PgExecutor<'e>, user: &UserId) -> sqlx::Result<bool> {
  // Cutover may wait for a concurrent approval. Record the time after acquiring the user lock.
  let result = sqlx::query(
    "INSERT INTO craft_identity_accounts (user_id, linked_at) VALUES ($1, statement_timestamp())
     ON CONFLICT (user_id) DO NOTHING",
  )
  .bind(user.as_str())
  .execute(exec)
  .await?;
  Ok(result.rows_affected() == 1)
}

/// Called only under the local user lock following a verified Craft Auth issue response.
pub async fn record_project_subject<'e>(
  exec: impl PgExecutor<'e>,
  user: &UserId,
  subject: &str,
) -> sqlx::Result<()> {
  sqlx::query!(
    "INSERT INTO craft_identity_project_subjects (user_id, linked_subject)
     VALUES ($1, $2) ON CONFLICT DO NOTHING",
    user.as_str(), subject,
  ).execute(exec).await?;
  Ok(())
}

pub async fn attach_session<'e>(
  exec: impl PgExecutor<'e>,
  digest: &[u8],
  id: &SessionId,
  version: i32,
  expires_at: DateTime<Utc>,
) -> sqlx::Result<()> {
  sqlx::query("INSERT INTO craft_identity_sessions (token_digest, session_id, session_version, expires_at) VALUES ($1, $2, $3, $4)")
    .bind(digest)
    .bind(id.as_str())
    .bind(version)
    .bind(expires_at)
    .execute(exec)
    .await?;
  Ok(())
}

pub async fn session_binding<'e>(
  exec: impl PgExecutor<'e>,
  digest: &[u8],
) -> sqlx::Result<Option<(String, i32)>> {
  sqlx::query_as("SELECT session_id, session_version FROM craft_identity_sessions WHERE token_digest = $1 AND expires_at > now()")
    .bind(digest)
    .fetch_optional(exec)
    .await
}

pub async fn revoke_bound_session<'e>(exec: impl PgExecutor<'e>, digest: &[u8]) -> sqlx::Result<()> {
  sqlx::query(
    "UPDATE sessions AS s SET revoked_at = now()
      FROM craft_identity_sessions AS binding
      WHERE binding.token_digest = $1 AND binding.session_id = s.id AND s.revoked_at IS NULL",
  )
  .bind(digest)
  .execute(exec)
  .await?;
  Ok(())
}

pub async fn set_session_version<'e>(
  exec: impl PgExecutor<'e>,
  id: &SessionId,
  version: i32,
) -> sqlx::Result<()> {
  sqlx::query("UPDATE craft_identity_sessions SET session_version = $2 WHERE session_id = $1")
    .bind(id.as_str())
    .bind(version)
    .execute(exec)
    .await?;
  Ok(())
}

#[derive(sqlx::FromRow)]
pub struct LocalProof {
  pub local_user_id: String,
  pub local_session_version: i32,
  pub local_password_version: Option<i32>,
  pub local_authenticated_at: DateTime<Utc>,
  pub local_sso_connection_id: Option<String>,
}

pub async fn password_proof<'e>(
  exec: impl PgExecutor<'e>,
  user: &UserId,
  hash: &str,
) -> sqlx::Result<Option<LocalProof>> {
  sqlx::query_as(
    "SELECT id AS local_user_id, session_version AS local_session_version,
    password_version AS local_password_version, statement_timestamp() AS local_authenticated_at,
    NULL::text AS local_sso_connection_id
    FROM users WHERE id = $1 AND password_hash = $2 AND deleted_at IS NULL",
  )
  .bind(user.as_str())
  .bind(hash)
  .fetch_optional(exec)
  .await
}

pub async fn provider_proof<'e>(
  exec: impl PgExecutor<'e>,
  provider: &str,
  subject: &str,
  authenticated_at: Option<DateTime<Utc>>,
) -> sqlx::Result<Option<LocalProof>> {
  sqlx::query_as("SELECT u.id AS local_user_id, u.session_version AS local_session_version,
    NULL::int AS local_password_version, COALESCE($3::timestamptz, statement_timestamp()) AS local_authenticated_at,
    s.id AS local_sso_connection_id FROM users u JOIN user_sso_connections s ON s.user_id = u.id
    WHERE s.provider = $1 AND s.provider_user_id = $2 AND u.deleted_at IS NULL")
    .bind(provider)
    .bind(subject)
    .bind(authenticated_at)
    .fetch_optional(exec)
    .await
}

pub async fn lock_current_proof(
  tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
  proof: &LocalProof,
) -> sqlx::Result<bool> {
  let matched = sqlx::query_scalar::<_, bool>("SELECT true FROM users
    WHERE id = $1 AND session_version = $2 AND ($3::int IS NULL OR password_version = $3)
      AND deleted_at IS NULL FOR NO KEY UPDATE")
    .bind(&proof.local_user_id)
    .bind(proof.local_session_version)
    .bind(proof.local_password_version)
    .fetch_optional(&mut **tx)
    .await?;
  if matched != Some(true) || proof.local_authenticated_at <= Utc::now() - chrono::Duration::minutes(5) {
    return Ok(false);
  }
  let Some(connection) = &proof.local_sso_connection_id else { return Ok(true) };
  let current = sqlx::query_scalar::<_, bool>("SELECT true FROM user_sso_connections
    WHERE id = $1 AND user_id = $2 FOR SHARE")
    .bind(connection)
    .bind(&proof.local_user_id)
    .fetch_optional(&mut **tx)
    .await?;
  Ok(current == Some(true))
}

pub async fn save_provider_flow<'e>(
  exec: impl PgExecutor<'e>,
  provider: &str,
  state: &[u8],
  binding: &[u8],
  verifier: &str,
  nonce: Option<&str>,
  organization: Option<&str>,
  return_to: Option<&str>,
) -> sqlx::Result<()> {
  sqlx::query("INSERT INTO craft_identity_provider_proofs (state_digest, binding_digest, provider, verifier, nonce, organization, return_to, expires_at)
    VALUES ($1, $2, $3, $4, $5, $6, $7, now() + interval '5 minutes')")
    .bind(state)
    .bind(binding)
    .bind(provider)
    .bind(verifier)
    .bind(nonce)
    .bind(organization)
    .bind(return_to)
    .execute(exec)
    .await?;
  Ok(())
}

#[derive(sqlx::FromRow)]
pub struct ProviderFlow {
  pub verifier: String,
  pub nonce: Option<String>,
  pub organization: Option<String>,
  pub return_to: Option<String>,
}

pub async fn consume_provider_flow<'e>(
  exec: impl PgExecutor<'e>,
  provider: &str,
  state: &[u8],
  binding: &[u8],
) -> sqlx::Result<Option<ProviderFlow>> {
  // The delete can wait on a row lock past the deadline.
  sqlx::query_as("WITH consumed AS (
    DELETE FROM craft_identity_provider_proofs
    WHERE state_digest = $1 AND binding_digest = $2 AND provider = $3 AND expires_at > statement_timestamp()
    RETURNING verifier, nonce, organization, return_to, expires_at
  )
  SELECT verifier, nonce, organization, return_to FROM consumed WHERE expires_at > clock_timestamp()")
    .bind(state)
    .bind(binding)
    .bind(provider)
    .fetch_optional(exec)
    .await
}

pub async fn save_browser_flow<'e>(
  exec: impl PgExecutor<'e>,
  state: &[u8],
  binding: &[u8],
  proof: Option<&LocalProof>,
  invitation_code: Option<&str>,
  return_to: Option<&str>,
  lifetime_seconds: i64,
) -> sqlx::Result<()> {
  sqlx::query("INSERT INTO craft_identity_browser_flows
    (state_digest, binding_digest, local_user_id, local_session_version, local_password_version, local_authenticated_at,
     local_sso_connection_id, invitation_code, return_to, expires_at)
    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, now() + $10::bigint * interval '1 second')")
    .bind(state)
    .bind(binding)
    .bind(proof.map(|proof| proof.local_user_id.as_str()))
    .bind(proof.map(|proof| proof.local_session_version))
    .bind(proof.and_then(|proof| proof.local_password_version))
    .bind(proof.map(|proof| proof.local_authenticated_at))
    .bind(proof.and_then(|proof| proof.local_sso_connection_id.as_deref()))
    .bind(invitation_code)
    .bind(return_to)
    .bind(lifetime_seconds)
    .execute(exec)
    .await?;
  Ok(())
}

pub struct BrowserFlow {
  pub proof: Option<LocalProof>,
  pub invitation_code: Option<String>,
  pub return_to: Option<String>,
}

pub async fn consume_browser_flow<'e>(
  exec: impl PgExecutor<'e>,
  state: &[u8],
  binding: &[u8],
) -> sqlx::Result<Option<BrowserFlow>> {
  let row = sqlx::query_as::<_, (Option<String>, Option<i32>, Option<i32>, Option<DateTime<Utc>>, Option<String>, Option<String>, Option<String>)>(
    "WITH consumed AS (
       DELETE FROM craft_identity_browser_flows
       WHERE state_digest = $1 AND binding_digest = $2 AND expires_at > statement_timestamp()
       RETURNING local_user_id, local_session_version, local_password_version, local_authenticated_at,
         local_sso_connection_id, invitation_code, return_to, expires_at
     )
     SELECT local_user_id, local_session_version, local_password_version, local_authenticated_at,
       local_sso_connection_id, invitation_code, return_to FROM consumed WHERE expires_at > clock_timestamp()",
  )
    .bind(state)
    .bind(binding)
    .fetch_optional(exec)
    .await?;
  Ok(row.map(|(user, version, password, at, local_sso_connection_id, invitation_code, return_to)| {
    let proof = user.zip(version).zip(at).map(
      |((local_user_id, local_session_version), local_authenticated_at)| {
        LocalProof {
          local_user_id,
          local_session_version,
          local_password_version: password,
          local_authenticated_at,
          local_sso_connection_id,
        }
      },
    );
    BrowserFlow { proof, invitation_code, return_to }
  }))
}

#[derive(sqlx::FromRow)]
pub struct ProvisionAttempt {
  pub principal_id: String,
  pub verified_email: Option<String>,
  pub invitation_code: Option<String>,
  pub return_to: Option<String>,
}

pub async fn save_provision_attempt<'e>(
  exec: impl PgExecutor<'e>,
  digest: &[u8],
  principal: &str,
  verified_email: Option<&str>,
  invitation_code: Option<&str>,
  return_to: Option<&str>,
) -> sqlx::Result<()> {
  sqlx::query("INSERT INTO craft_identity_provision_attempts (sign_in_digest, principal_id, verified_email, invitation_code, return_to)
    VALUES ($1, $2::text::uuid, $3, $4, $5)")
    .bind(digest).bind(principal).bind(verified_email).bind(invitation_code).bind(return_to).execute(exec).await?;
  Ok(())
}

pub async fn provision_attempt<'e>(
  exec: impl PgExecutor<'e>,
  digest: &[u8],
) -> sqlx::Result<Option<ProvisionAttempt>> {
  sqlx::query_as("SELECT principal_id::text AS principal_id, verified_email, invitation_code, return_to
    FROM craft_identity_provision_attempts WHERE sign_in_digest = $1 AND expires_at > statement_timestamp()")
    .bind(digest).fetch_optional(exec).await
}

pub async fn lock_provisioning<'e>(exec: impl PgExecutor<'e>, principal: &str) -> sqlx::Result<()> {
  sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 642020))")
    .bind(principal).execute(exec).await?;
  Ok(())
}

pub async fn provision_receipt<'e>(
  exec: impl PgExecutor<'e>,
  principal: &str,
) -> sqlx::Result<Option<(String, String, Option<String>)>> {
  sqlx::query_as("SELECT operation_id::text, user_id, redeemed_invitation_code
    FROM craft_identity_provisioned WHERE principal_id = $1::text::uuid")
    .bind(principal).fetch_optional(exec).await
}

pub async fn save_provision_receipt<'e>(
  exec: impl PgExecutor<'e>,
  principal: &str,
  operation: &str,
  user: &UserId,
  invitation_code: Option<&str>,
) -> sqlx::Result<()> {
  sqlx::query("INSERT INTO craft_identity_provisioned (principal_id, operation_id, user_id, redeemed_invitation_code)
    VALUES ($1::text::uuid, $2::text::uuid, $3, $4)")
    .bind(principal).bind(operation).bind(user.as_str()).bind(invitation_code).execute(exec).await?;
  Ok(())
}

pub async fn pending_provision_cancellation<'e>(
  exec: impl PgExecutor<'e>,
  principal: &str,
) -> sqlx::Result<Option<String>> {
  sqlx::query_scalar("SELECT operation_id::text FROM craft_identity_provision_cancellations WHERE principal_id = $1::text::uuid")
    .bind(principal).fetch_optional(exec).await
}

pub async fn record_provision_cancellation<'e>(
  exec: impl PgExecutor<'e>,
  principal: &str,
  operation: &str,
) -> sqlx::Result<()> {
  sqlx::query("INSERT INTO craft_identity_provision_cancellations (principal_id, operation_id) VALUES ($1::text::uuid, $2::text::uuid)")
    .bind(principal).bind(operation).execute(exec).await?;
  Ok(())
}

pub async fn finish_provision_cancellation<'e>(
  exec: impl PgExecutor<'e>,
  principal: &str,
  operation: &str,
) -> sqlx::Result<()> {
  sqlx::query("DELETE FROM craft_identity_provision_cancellations WHERE principal_id = $1::text::uuid AND operation_id = $2::text::uuid")
    .bind(principal).bind(operation).execute(exec).await?;
  Ok(())
}

pub async fn save_confirmation<'e>(
  exec: impl PgExecutor<'e>,
  digest: &[u8],
  proof: &LocalProof,
) -> sqlx::Result<()> {
  sqlx::query("INSERT INTO craft_identity_confirms
    (sign_in_digest, local_user_id, local_session_version, local_password_version, local_authenticated_at, local_sso_connection_id, expires_at)
    VALUES ($1, $2, $3, $4, $5, $6, now() + interval '5 minutes')")
    .bind(digest)
    .bind(&proof.local_user_id)
    .bind(proof.local_session_version)
    .bind(proof.local_password_version)
    .bind(proof.local_authenticated_at)
    .bind(proof.local_sso_connection_id.as_deref())
    .execute(exec)
    .await?;
  Ok(())
}

pub async fn confirmation<'e>(
  exec: impl PgExecutor<'e>,
  digest: &[u8],
) -> sqlx::Result<Option<LocalProof>> {
  sqlx::query_as("SELECT local_user_id, local_session_version, local_password_version, local_authenticated_at, local_sso_connection_id FROM craft_identity_confirms
    WHERE sign_in_digest = $1 AND expires_at > now()")
    .bind(digest)
    .fetch_optional(exec)
    .await
}

pub async fn consume_confirmation<'e>(
  exec: impl PgExecutor<'e>,
  digest: &[u8],
) -> sqlx::Result<()> {
  sqlx::query("DELETE FROM craft_identity_confirms WHERE sign_in_digest = $1")
    .bind(digest)
    .execute(exec)
    .await?;
  Ok(())
}
