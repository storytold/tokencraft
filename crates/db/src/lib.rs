//! Data layer: the connection pool and the embedded migrator. The ONLY SQL in the
//! codebase lives in `queries/` (not yet built out); migrations live in `migrations/`
//! and are applied through administrative commands. The gateway only reads the migration ledger.

use anyhow::Result;
use sqlx::postgres::{PgConnectOptions, PgConnection, PgPoolOptions, PgSslMode};

pub use sqlx::PgPool;

/// Set instance-operator access through the database operator's local CLI.
pub async fn set_instance_staff(pool: &PgPool, user_id: &str, is_staff: bool) -> sqlx::Result<bool> {
    let affected = sqlx::query(
        "UPDATE users SET is_staff = $2, updated_at = now() WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(user_id)
    .bind(is_staff)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(affected == 1)
}

pub mod admission_control;
mod schema;
pub use schema::{initialize_demo, migrations_current, schema_status, SchemaState, SchemaStatus};

/// Migrations embedded at compile time from `crates/db/migrations`.
pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

/// Require TCP and hostname-verified PostgreSQL TLS for hosted processes.
pub fn verify_hosted_url(database_url: &str) -> Result<()> {
    let options: PgConnectOptions = database_url
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid hosted database connection settings"))?;
    anyhow::ensure!(
        options.get_socket().is_none() && matches!(options.get_ssl_mode(), PgSslMode::VerifyFull),
        "the hosted database requires TCP and DATABASE_URL with sslmode=verify-full"
    );
    Ok(())
}

/// Open a connection pool.
pub async fn connect(database_url: &str) -> Result<PgPool> {
    connect_with_limit(database_url, 10).await
}

/// Open a connection pool with the requested budget and standard health checks.
pub async fn connect_with_limit(database_url: &str, max_connections: u32) -> Result<PgPool> {
    let pool = PgPoolOptions::new()
        .max_connections(max_connections)
        .acquire_time_level(log::LevelFilter::Debug)
        .connect(database_url)
        .await?;
    Ok(pool)
}

/// Recheck idle connections while keeping an extra network round trip off warm
/// API and worker checkouts. Transaction errors still use the gateway's normal
/// reconnect and replay handling.
pub async fn connect_gateway(database_url: &str, max_connections: u32) -> Result<PgPool> {
    use sqlx::Connection;
    use std::time::Duration;

    Ok(PgPoolOptions::new()
        .max_connections(max_connections)
        .test_before_acquire(false)
        .acquire_time_level(log::LevelFilter::Debug)
        .before_acquire(|connection, meta| Box::pin(async move {
            if meta.idle_for >= Duration::from_secs(1) {
                connection.ping().await?;
            }
            Ok(true)
        }))
        .connect(database_url)
        .await?)
}

/// Apply all pending migrations (used by `admin-cli migrate`).
pub async fn migrate(pool: &PgPool) -> Result<()> {
    MIGRATOR.run(pool).await?;
    Ok(())
}

/// Liveness check — `SELECT 1`.
pub async fn ping(pool: &PgPool) -> bool {
    sqlx::query_scalar::<_, i32>("SELECT 1")
        .fetch_one(pool)
        .await
        .is_ok()
}

/// Check whether this session can serve work on the PostgreSQL writer.
pub async fn is_writable_primary(connection: &mut PgConnection) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT NOT pg_is_in_recovery() AND current_setting('transaction_read_only') = 'off'",
    )
    .fetch_one(connection)
    .await
}

/// Identify the cluster before an operator tool applies migrations to a local listener.
pub async fn data_directory(pool: &PgPool) -> sqlx::Result<String> {
    sqlx::query_scalar("SHOW data_directory").fetch_one(pool).await
}

/// Count application tables (excludes sqlx bookkeeping) — handy for `admin-cli db-info`.
pub async fn table_count(pool: &PgPool) -> Result<i64> {
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM information_schema.tables \
         WHERE table_schema='public' AND table_type='BASE TABLE' AND table_name <> '_sqlx_migrations'",
    )
    .fetch_one(pool)
    .await?;
    Ok(n)
}

pub mod test_fixtures;
