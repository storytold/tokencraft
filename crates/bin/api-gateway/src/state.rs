//! Shared application state handed to every handler (cloned cheaply — the pool is an `Arc`
//! internally, the JWT keys are wrapped in one).

use std::sync::Arc;

use db::PgPool;
use email_client::ResendApiKey;

use crate::auth::token::JwtKeys;

pub(crate) const GATEWAY_READ_CONNECTIONS: u32 = 8;

/// Bind each queue to exactly one read-only pool, including across state clones.
#[derive(Clone)]
pub struct GatewayReadPool {
  pool: PgPool,
  pub(crate) projects: Arc<crate::gateway_demo::ProjectReads>,
}

impl std::ops::Deref for GatewayReadPool {
  type Target = PgPool;
  fn deref(&self) -> &PgPool { &self.pool }
}

#[derive(Clone)]
pub struct AppState {
  pub pool: PgPool,
  pub gateway_read_pool: Option<GatewayReadPool>,
  pub jwt: Arc<JwtKeys>,
  pub artcraft: Option<Arc<crate::auth::artcraft::ArtcraftAuth>>,
  pub craft_identity: Option<Arc<crate::auth::craft_identity::CraftIdentity>>,
  /// Cookie `Domain` attribute.
  pub cookie_domain: String,
  /// Whether to set the `Secure` cookie attribute.
  pub cookie_secure: bool,
  /// Public base URL of the frontend, used to build emailed links.
  pub app_base_url: String,
  /// Sender in display form for outbound email, e.g. `"Foundation <noreply@…>"`.
  pub email_from: String,
  /// Resend API key. `None` when email is unconfigured — flows that would send just log + no-op
  /// (the request still succeeds), which keeps local dev testable without a key.
  pub resend_api_key: Option<Arc<ResendApiKey>>,
  /// Object storage (R2). `None` when unconfigured — avatar uploads are disabled (they error
  /// clearly) and un-mirrored avatars simply have no links yet.
  pub bucket: Option<bucket_client::BucketClient>,
  /// Public CDN host in front of the bucket (R2 public/dev URL locally). APIs derive asset URLs
  /// from this — the gateway never serves bytes.
  pub cdn_base_url: String,
  /// Which environment we're in — picks the thumbnail-template shape (prod has an image
  /// resizer; dev serves full images).
  pub environment: config::Environment,
  /// Operator-set status/downtime message for `GET /v1/api_status` (frontend banners).
  /// `None` = all quiet.
  pub status_message: Option<String>,
  /// Google ID-token verifier. `None` when GOOGLE_CLIENT_ID is unset — the SSO endpoint
  /// reports Google sign-in as unavailable rather than failing boot.
  pub google: Option<Arc<crate::auth::google::GoogleAuth>>,
  /// GitHub code exchanger. `None` when GITHUB_CLIENT_ID/SECRET are unset — same graceful-off.
  pub github: Option<Arc<crate::auth::github::GithubAuth>>,
}

impl AppState {
  pub(crate) fn gateway_read_pool(main: &PgPool) -> GatewayReadPool {
    let pool = sqlx::postgres::PgPoolOptions::new()
      .max_connections(GATEWAY_READ_CONNECTIONS)
      .test_before_acquire(false)
      // Match the writer pool. Validate idle sockets after a writer change
      // without adding a round trip to every active project lookup.
      .before_acquire(|connection, meta| Box::pin(async move {
        if meta.idle_for >= std::time::Duration::from_secs(1) {
          sqlx::Connection::ping(connection).await?;
        }
        Ok(true)
      }))
      .after_connect(|connection, _| Box::pin(async move {
        sqlx::query(
          "SELECT set_config('default_transaction_read_only', 'on', false),
                  set_config('statement_timeout',
                    least(2500, coalesce(nullif(setting::int, 0), 2500))::text, false)
           FROM pg_settings WHERE name = 'statement_timeout'",
        )
        .execute(connection)
        .await?;
        Ok(())
      }))
      .connect_lazy_with((*main.connect_options()).clone());
    GatewayReadPool { pool, projects: Arc::default() }
  }

  pub(crate) fn requires_craft_sign_in(&self) -> bool {
    self.environment.is_hosted() && self.craft_identity.is_some()
  }
}

#[cfg(test)]
mod idle_read_tests {
  use super::*;
  use std::time::Duration;

  async fn expire_after_return(pool: &PgPool) -> i32 {
    let mut c = pool.acquire().await.unwrap();
    let pid = sqlx::query_scalar::<_, i32>("SELECT pg_backend_pid()")
      .fetch_one(&mut *c).await.unwrap();
    sqlx::query("SET idle_session_timeout = '300ms'").execute(&mut *c).await.unwrap();
    drop(c);
    tokio::time::timeout(Duration::from_secs(5), async {
      while pool.num_idle() == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
      }
    }).await.unwrap();
    pid
  }

  #[tokio::test]
  async fn replaces_expired_reader_before_project_lookup() {
    let main = db::test_fixtures::create_test_pool().await;
    let unchecked = sqlx::postgres::PgPoolOptions::new()
      .max_connections(1)
      .test_before_acquire(false)
      .connect_lazy_with((*main.connect_options()).clone());
    let reads = AppState::gateway_read_pool(&main);
    expire_after_return(&unchecked).await;
    let old_pid = expire_after_return(&reads).await;
    tokio::time::sleep(Duration::from_millis(1250)).await;

    let mut stale = unchecked.acquire().await.unwrap();
    assert!(sqlx::query("SELECT 1").execute(&mut *stale).await.is_err());
    let mut current = reads.acquire().await.unwrap();
    let (pid, read_only, timeout) = sqlx::query_as::<_, (i32, bool, i32)>(
      "SELECT pg_backend_pid(), current_setting('transaction_read_only')::bool, setting::int
         FROM pg_settings WHERE name = 'statement_timeout'",
    ).fetch_one(&mut *current).await.unwrap();
    assert_ne!(pid, old_pid);
    assert!(read_only);
    assert!((1..=2500).contains(&timeout));
  }
}
