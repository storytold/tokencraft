use sqlx::{PgConnection, PgPool};

pub async fn reserve(pool: &PgPool, key: &str, target: &str) -> sqlx::Result<()> {
    sqlx::query("INSERT INTO gateway_managed_files (object_key, target) VALUES ($1, $2)")
        .bind(key)
        .bind(target)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn publish(connection: &mut PgConnection, key: &str) -> sqlx::Result<()> {
    let result = sqlx::query(
        "UPDATE gateway_managed_files SET cleanup_at = NULL
         WHERE object_key = $1 AND NOT deleting AND cleanup_at > statement_timestamp()",
    )
    .bind(key)
    .execute(connection)
    .await?;
    if result.rows_affected() != 1 {
        return Err(sqlx::Error::RowNotFound);
    }
    Ok(())
}

pub async fn claim_deletions(pool: &PgPool, target: &str) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(
        "WITH due AS (
            SELECT object_key FROM gateway_managed_files
            WHERE target = $1 AND cleanup_at <= statement_timestamp()
            ORDER BY cleanup_at, object_key LIMIT 4 FOR UPDATE SKIP LOCKED
         )
         UPDATE gateway_managed_files files
         SET deleting = true, cleanup_at = statement_timestamp() + interval '2 minutes'
         FROM due WHERE files.object_key = due.object_key
         RETURNING files.object_key",
    )
    .bind(target)
    .fetch_all(pool)
    .await
}

pub async fn deleted(pool: &PgPool, key: &str) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM gateway_managed_files WHERE object_key = $1 AND deleting")
        .bind(key)
        .execute(pool)
        .await?;
    Ok(())
}
