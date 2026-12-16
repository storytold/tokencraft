//! The session-auth extractor (auth.md §1, §5). Any handler that takes an [`AuthContext`]
//! argument is authenticated: the middleware verifies the JWT signature, then ONLINE-CHECKS
//! the `sessions` row and the user's `session_version`, so revocation is immediate.

use axum::async_trait;
use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::HeaderMap;
use chrono::Utc;

use db_queries::{sessions, users, User};
use enums::SessionCreationType;
use ids::{SessionId, UserId};

use crate::auth::cookie::{session_cookie, SessionCookie};
use crate::auth::token::{SessionClaims, SessionSource};
use crate::error::ApiError;
use crate::gateway_demo::{credential_read, CredentialRead};
use crate::state::AppState;

/// The resolved caller — present only when a valid, live session cookie was supplied.
#[derive(Debug, Clone)]
pub struct AuthContext {
  pub user: User,
  pub session_id: SessionId,
  pub(crate) source: SessionSource,
  impersonating: bool,
}

impl AuthContext {
  /// True when this is a staff impersonation session (auth.md §6).
  pub fn is_impersonation(&self) -> bool {
    self.impersonating
  }

  /// Recheck a session inside a security-sensitive write transaction. Lock the user
  /// before the session, matching the order used by password recovery and global sign-out.
  pub(crate) async fn lock_live_identity(
    &self,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
  ) -> Result<users::LockedUserIdentity, ApiError> {
    let invalid = || ApiError::Unauthorized("invalid session".into());
    let identity = users::lock_user_identity(tx, &self.user.id).await?.ok_or_else(invalid)?;
    if identity.session_version != self.user.session_version
      || !sessions::lock_live_session(tx, &self.user.id, &self.session_id).await?
    {
      return Err(invalid());
    }
    Ok(identity)
  }

  pub(crate) async fn authenticate(headers: &HeaderMap, state: &AppState) -> Result<Self, ApiError> {
    let claims = session_claims(headers, state)?;
    let auth = credential_read(&state.pool, CredentialRead::Session, async |connection| {
      Self::load_session(connection, claims).await
    }).await?;
    auth.check_issuer(state).await?;
    Ok(auth)
  }

  pub(crate) async fn authenticate_on<'e>(
    exec: impl sqlx::PgExecutor<'e>,
    headers: &HeaderMap,
    state: &AppState,
  ) -> Result<Self, ApiError> {
    let auth = Self::load_session(exec, session_claims(headers, state)?).await?;
    auth.check_issuer(state).await?;
    Ok(auth)
  }

  async fn load_session<'e>(
    exec: impl sqlx::PgExecutor<'e>,
    claims: SessionClaims,
  ) -> Result<Self, ApiError> {
    // Read ownership, revocation, and the current user version from the same snapshot.
    let session_id = SessionId::from_trusted(claims.sid);
    let user_id = UserId::from_trusted(claims.uid);
    let session = sessions::find_authenticated_session(
      exec, &session_id, &user_id, claims.sv, claims.source.connection_id(),
    )
      .await?
      .ok_or_else(|| ApiError::Unauthorized("invalid session".into()))?;
    if session.expires_at <= Utc::now() {
      return Err(ApiError::Unauthorized("session expired".into()));
    }

    if matches!(claims.source, SessionSource::Legacy)
      && matches!(session.created_via, SessionCreationType::SsoLogin | SessionCreationType::SsoSignup)
    {
      return Err(ApiError::Unauthorized("sign in again to renew this session".into()));
    }

    Ok(AuthContext {
      user: session.user, session_id, impersonating: session.impersonating, source: claims.source,
    })
  }

  async fn check_issuer(&self, state: &AppState) -> Result<(), ApiError> {
    let SessionSource::Sso { artcraft: Some(session), .. } = &self.source else {
      return Ok(());
    };
    let issuer = state.artcraft.as_ref()
      .ok_or_else(|| ApiError::ServiceUnavailable("ArtCraft session verification is unavailable".into()))?;
    let active = issuer.session_active(session).await
      .map_err(|_| ApiError::ServiceUnavailable("ArtCraft session verification is unavailable".into()))?;
    if !active {
      return Err(ApiError::Unauthorized("ArtCraft session ended".into()));
    }
    Ok(())
  }
}

fn session_claims(headers: &HeaderMap, state: &AppState) -> Result<SessionClaims, ApiError> {
  let token = match session_cookie(headers) {
    SessionCookie::Token(token) => token,
    SessionCookie::Missing => return Err(ApiError::Unauthorized("authentication required".into())),
    SessionCookie::Invalid => return Err(ApiError::Unauthorized("invalid session".into())),
  };
  state.jwt.verify(token).ok_or_else(|| ApiError::Unauthorized("invalid session".into()))
}

#[async_trait]
impl FromRequestParts<AppState> for AuthContext {
  type Rejection = ApiError;

  async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
    Self::authenticate(&parts.headers, state).await
  }
}
