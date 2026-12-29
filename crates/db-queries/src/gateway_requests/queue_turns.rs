use sqlx::{AssertSqlSafe, PgPool, Postgres, Transaction};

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
    MockSubmit,
}

impl QueueLane {
    pub(super) fn key(self) -> &'static str {
        match self {
            Self::ProviderSubmit => "provider_submit",
            Self::MockSubmit => "mock_submit",
        }
    }

    pub(super) async fn begin(
        self,
        pool: &PgPool,
    ) -> sqlx::Result<Transaction<'static, Postgres>> {
        // Batch BEGIN and the nonblocking lock attempt in one exchange. The
        // claim runs as a later statement with a fresh READ COMMITTED snapshot.
        // Its lane predicate checks the transaction-local result of the lock.
        let lane = self.key();
        pool.begin_with(AssertSqlSafe(format!(
            "BEGIN ISOLATION LEVEL READ COMMITTED;
             SELECT set_config('tokencraft.queue_claim_lane', CASE
                 WHEN pg_try_advisory_xact_lock(hashtext('gateway_queue_claim'), hashtext('{lane}'))
                 THEN '{lane}' ELSE '' END, true)"
        ))).await
    }
}
