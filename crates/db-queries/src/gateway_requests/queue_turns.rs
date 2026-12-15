use sqlx::{PgPool, Postgres, Transaction};

pub(super) async fn begin_claim(pool: &PgPool) -> sqlx::Result<Transaction<'static, Postgres>> {
    let mut tx = pool.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await?;
    // Row locks skipped by candidate selection can still be acquired by writes
    // that record the queue turn or lease. Bound those waits and preserve tighter operator limits.
    sqlx::query(
        "SELECT set_config(name, least(limit_ms, coalesce(nullif(setting::int, 0), limit_ms))::text, true)
         FROM pg_settings
         JOIN (VALUES ('lock_timeout', 500), ('statement_timeout', 3000)) AS limits(name, limit_ms) USING (name)",
    )
    .execute(&mut *tx)
    .await?;
    Ok(tx)
}

/// A control change commits between submission claims. Polling has its own lane.
pub(crate) async fn lock_submission_lanes(tx: &mut Transaction<'_, Postgres>) -> sqlx::Result<()> {
    for lane in [QueueLane::MockSubmit, QueueLane::ProviderSubmit] {
        sqlx::query!(
            "SELECT pg_advisory_xact_lock(hashtext('gateway_queue_claim'), hashtext($1))",
            lane.key(),
        )
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) enum QueueLane {
    ProviderSubmit,
    ProviderPoll,
    MockSubmit,
}

impl QueueLane {
    pub(super) fn key(self) -> &'static str {
        match self {
            Self::ProviderSubmit => "provider_submit",
            Self::ProviderPoll => "provider_poll",
            Self::MockSubmit => "mock_submit",
        }
    }

    pub(super) async fn begin(
        self,
        pool: &PgPool,
    ) -> sqlx::Result<Option<Transaction<'static, Postgres>>> {
        let mut tx = begin_claim(pool).await?;
        // The claim's fresh snapshot must start after obtaining the lane lock.
        let acquired = sqlx::query_scalar!(
            r#"SELECT pg_try_advisory_xact_lock(hashtext('gateway_queue_claim'), hashtext($1)) AS "acquired!""#,
            self.key(),
        )
        .fetch_one(&mut *tx)
        .await?;
        if acquired {
            Ok(Some(tx))
        } else {
            tx.rollback().await?;
            Ok(None)
        }
    }
}
